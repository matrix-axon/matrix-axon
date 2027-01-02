import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/preact'
import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import { spaceReadHandlers } from '../test/room-details'
import { options } from 'preact'
import { LocationProvider } from 'preact-iso'
import {
  afterAll,
  afterEach,
  beforeAll,
  describe,
  expect,
  it,
  onTestFinished,
  vi,
} from 'vitest'
import { NOTIFICATION_SETTINGS_CHANGED, type LiveFrame } from '../api/frames'
import { SINGLE_PANE_QUERY } from '../layout'
import { ServicesContext } from '../services'
import { roomKey } from '../stores/room-list'
import { LEAVE_PENDING_MESSAGE } from '../stores/rooms'
import { TEST_BASE_URL, testServices } from '../test/services'
import { RoomList } from './RoomList'
import { SpaceList } from './SpaceList'
import { fakeBackButton } from '../test/back-button'

const ACCOUNT = '6b53f7f0-0000-4000-8000-000000000001'
const OTHER_ACCOUNT = '6b53f7f0-0000-4000-8000-000000000002'

function makeRoom(overrides: Record<string, unknown>): Record<string, unknown> {
  return {
    account_id: ACCOUNT,
    account_user_id: '@me:example.org',
    last_activity_ts: Date.now(),
    notification_count: 0,
    highlight_count: 0,
    ...overrides,
  }
}

const OPS = makeRoom({
  room_id: '!ops:hs',
  name: 'Ops',
  last_activity_ts: Date.now() - 60_000,
})
const LOUNGE = makeRoom({
  room_id: '!lounge:hs',
  canonical_alias: '#lounge:hs',
  last_activity_ts: Date.now() - 3_600_000,
})
const DM = makeRoom({
  room_id: '!dm:hs',
  is_direct: true,
  // The server's calculated name (ADR 0118), which titles the unnamed row.
  display_name: 'Bob',
})
const OTHER = makeRoom({
  account_id: OTHER_ACCOUNT,
  account_user_id: '@work:example.org',
  room_id: '!work:hs',
  name: 'Work',
})

function makeAccount(
  accountId: string,
  userId: string,
): Record<string, unknown> {
  return {
    account_id: accountId,
    user_id: userId,
    homeserver_url: 'https://matrix.example.org',
    state: 'active',
    device_id: 'AXONWEB',
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
}

function activeAccountsForRooms(rooms: unknown[]): Record<string, unknown>[] {
  const byId = new Map<string, string>()
  for (const room of rooms) {
    if (
      typeof room === 'object' &&
      room !== null &&
      typeof (room as { account_id?: unknown }).account_id === 'string' &&
      typeof (room as { account_user_id?: unknown }).account_user_id ===
        'string'
    ) {
      byId.set(
        (room as { account_id: string }).account_id,
        (room as { account_user_id: string }).account_user_id,
      )
    }
  }
  return [...byId.entries()].map(([accountId, userId]) =>
    makeAccount(accountId, userId),
  )
}

const server = setupServer(...spaceReadHandlers(TEST_BASE_URL, 404))
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  cleanup()
  server.resetHandlers()
  vi.unstubAllGlobals()
})
afterAll(() => server.close())

function changeSelect(element: HTMLElement, value: string) {
  // The compat test helper maps change to input. Native selects use change.
  const select = element as HTMLSelectElement
  select.value = value
  fireEvent(element, new Event('change', { bubbles: true }))
}

function renderPage(
  rooms: unknown[] = [OPS, LOUNGE, DM, OTHER],
  configure?: (services: ReturnType<typeof testServices>) => void,
  options: {
    activeAccounts?: unknown[]
    readMarkers?: Record<string, unknown>
    spaceChildren?: Record<string, unknown[]>
    /** Room ids whose `space/children` read fails, as it does when offline. */
    spaceChildrenFail?: string[]
    withSpaces?: boolean
    members?: unknown[]
    /**
     * What `POST /v1/rooms/previews` answers: these previews (none by
     * default), or a 405 as a server without the route does.
     */
    previews?: unknown[] | 'unsupported'
  } = {},
) {
  const activeAccounts = options.activeAccounts ?? activeAccountsForRooms(rooms)
  const readMarkers = options.readMarkers ?? {}
  server.use(
    http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
      HttpResponse.json({ data: activeAccounts }),
    ),
    http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
      HttpResponse.json({ data: rooms }),
    ),
    http.get(`${TEST_BASE_URL}/v1/invites`, () =>
      HttpResponse.json({ data: [] }),
    ),
    http.get(`${TEST_BASE_URL}/v1/accounts/:accountId/verify`, () =>
      HttpResponse.json({ data: [] }),
    ),
    http.post(
      `${TEST_BASE_URL}/v1/accounts/:accountId/verify/:flowId/cancel`,
      () => new HttpResponse(null, { status: 204 }),
    ),
    http.get(
      `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/space/children`,
      ({ params }) =>
        options.spaceChildrenFail?.includes(String(params.roomId)) === true
          ? HttpResponse.json(
              { error: { code: 'forbidden', message: 'not in room' } },
              { status: 403 },
            )
          : HttpResponse.json({
              data: options.spaceChildren?.[String(params.roomId)] ?? [],
            }),
    ),
    http.get(
      `${TEST_BASE_URL}/v1/devices/:deviceId/state/:namespace`,
      ({ params }) =>
        HttpResponse.json({
          data: {
            namespace: params.namespace,
            entries: params.namespace === 'read_markers' ? readMarkers : {},
          },
        }),
    ),
    http.put(`${TEST_BASE_URL}/v1/devices/:deviceId/state/:namespace`, () =>
      HttpResponse.json({ data: { updated_at: '2026-07-20T12:00:00Z' } }),
    ),
    http.put(
      `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/tags/:tag`,
      () => HttpResponse.json({ data: {} }),
    ),
    http.delete(
      `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/tags/:tag`,
      () => HttpResponse.json({ data: {} }),
    ),
    http.post(`${TEST_BASE_URL}/v1/rooms/previews`, () =>
      options.previews === 'unsupported'
        ? new HttpResponse(null, { status: 405 })
        : HttpResponse.json({ data: options.previews ?? [] }),
    ),
    // DM title resolution for the unnamed room.
    http.get(
      `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`,
      () =>
        HttpResponse.json({
          data: options.members ?? [
            { user_id: '@me:example.org', membership: 'join' },
            {
              user_id: '@bob:example.org',
              membership: 'join',
              display_name: 'Bob',
            },
          ],
        }),
    ),
  )
  const services = testServices()
  configure?.(services)
  const utils = render(
    <ServicesContext.Provider value={services}>
      {/* RoomList reads useLocation for Ctrl-K / Ctrl-arrow navigation. */}
      <LocationProvider>
        {options.withSpaces === true && <SpaceList />}
        <RoomList />
      </LocationProvider>
    </ServicesContext.Provider>,
  )
  return { services, ...utils }
}

it('filters the room list to selected space children without overriding its sort', async () => {
  const space = makeRoom({
    room_id: '!whatsapp:hs',
    name: 'WhatsApp',
    room_type: 'm.space',
  })
  const first = makeRoom({
    room_id: '!family:hs',
    name: 'Family',
    last_activity_ts: 100,
  })
  const second = makeRoom({
    room_id: '!friends:hs',
    name: 'Friends',
    last_activity_ts: 200,
  })
  const { findByRole, getByRole, queryByRole } = renderPage(
    [
      OPS,
      space,
      first,
      second,
      makeRoom({ room_id: '!removed:hs', name: 'Removed' }),
    ],
    undefined,
    {
      withSpaces: true,
      spaceChildren: {
        '!whatsapp:hs': [
          { room_id: '!family:hs', via: ['hs'], suggested: false },
          { room_id: '!friends:hs', via: ['hs'], suggested: false },
          { room_id: '!removed:hs', via: [], suggested: false },
        ],
      },
    },
  )
  await findByRole('button', { name: 'WhatsApp' })
  fireEvent.click(getByRole('button', { name: 'WhatsApp' }))
  await waitFor(() => expect(queryByRole('link', { name: /Ops/ })).toBeNull())
  expect(await findByRole('link', { name: /Friends/ })).toBeTruthy()
  expect(queryByRole('link', { name: /Removed/ })).toBeNull()
  const links = [...document.querySelectorAll('.room-link')]
  expect(links.map((link) => link.textContent)).toEqual([
    expect.stringContaining('Friends'),
    expect.stringContaining('Family'),
  ])
})

it('badges a space with the unread total of its rooms, capped at 99+', async () => {
  const space = makeRoom({
    room_id: '!whatsapp:hs',
    name: 'WhatsApp',
    room_type: 'm.space',
  })
  const { findByRole } = renderPage(
    [
      space,
      makeRoom({ room_id: '!a:hs', name: 'Alpha', notification_count: 60 }),
      makeRoom({ room_id: '!b:hs', name: 'Beta', notification_count: 50 }),
    ],
    undefined,
    {
      withSpaces: true,
      spaceChildren: {
        '!whatsapp:hs': [
          { room_id: '!a:hs', via: ['hs'], suggested: false },
          { room_id: '!b:hs', via: ['hs'], suggested: false },
        ],
      },
    },
  )
  const button = await findByRole('button', {
    name: 'WhatsApp, 110 unread',
  })
  expect(button.querySelector('.space-unread')?.textContent).toBe('99+')
})

it('dots a space whose rooms have new messages that do not notify (issue #1310)', async () => {
  const space = makeRoom({
    room_id: '!whatsapp:hs',
    name: 'WhatsApp',
    room_type: 'm.space',
  })
  const { findByRole } = renderPage(
    [
      space,
      makeRoom({ room_id: '!a:hs', name: 'Alpha', unread_message_count: 3 }),
    ],
    undefined,
    {
      withSpaces: true,
      spaceChildren: {
        '!whatsapp:hs': [{ room_id: '!a:hs', via: ['hs'], suggested: false }],
      },
    },
  )
  const button = await findByRole('button', {
    name: 'WhatsApp, new messages',
  })
  expect(button.querySelector('.space-activity-dot')).not.toBeNull()
  expect(button.querySelector('.space-unread')).toBeNull()
})

it('keeps joined spaces in the picker rather than the all-rooms list', async () => {
  const space = makeRoom({
    room_id: '!whatsapp:hs',
    name: 'WhatsApp',
    room_type: 'm.space',
  })
  const { findByRole, queryByRole } = renderPage([OPS, space], undefined, {
    withSpaces: true,
    spaceChildren: {
      '!whatsapp:hs': [{ room_id: OPS.room_id, via: ['hs'], suggested: false }],
    },
  })

  expect(await findByRole('button', { name: 'WhatsApp' })).toBeTruthy()
  expect(queryByRole('link', { name: /WhatsApp/ })).toBeNull()
  expect(await findByRole('link', { name: /Ops/ })).toBeTruthy()
})

it('leaves image pack rooms out of the list, including in a space (ADR 0156)', async () => {
  const space = makeRoom({
    room_id: '!whatsapp:hs',
    name: 'WhatsApp',
    room_type: 'm.space',
  })
  const packs = makeRoom({
    room_id: '!packs:hs',
    name: 'Team stickers',
    room_type: 'com.beeper.image_pack',
    notification_count: 3,
  })
  const child = (room_id: string) => ({
    room_id,
    via: ['hs'],
    suggested: false,
  })
  const { findByRole, queryByRole, services } = renderPage(
    [OPS, LOUNGE, space, packs],
    undefined,
    {
      withSpaces: true,
      spaceChildren: { '!whatsapp:hs': [child('!ops:hs'), child('!packs:hs')] },
    },
  )
  expect(await findByRole('link', { name: /Ops/ })).toBeTruthy()
  expect(queryByRole('link', { name: /Team stickers/ })).toBeNull()

  // The space carries no badge for it, so its name is the whole label.
  fireEvent.click(await findByRole('button', { name: 'WhatsApp' }))
  await waitFor(() =>
    expect(queryByRole('link', { name: /lounge/ })).toBeNull(),
  )
  expect(await findByRole('link', { name: /Ops/ })).toBeTruthy()
  expect(queryByRole('link', { name: /Team stickers/ })).toBeNull()

  services.settings.roomFilter.value = 'unread'
  await waitFor(() => expect(queryByRole('link', { name: /Ops/ })).toBeNull())
  expect(queryByRole('link', { name: /Team stickers/ })).toBeNull()
})

it('does not fall back to every room when a space fails to load', async () => {
  const space = makeRoom({
    room_id: '!whatsapp:hs',
    name: 'WhatsApp',
    room_type: 'm.space',
  })
  const { findByRole, getByRole, queryByRole, findByText } = renderPage(
    [OPS, space, makeRoom({ room_id: '!family:hs', name: 'Family' })],
    undefined,
    { withSpaces: true, spaceChildrenFail: ['!whatsapp:hs'] },
  )
  await findByRole('button', { name: 'WhatsApp' })
  fireEvent.click(getByRole('button', { name: 'WhatsApp' }))

  // The scope is unknown, so the list must not quietly widen to the account.
  await waitFor(() => expect(queryByRole('link', { name: /Ops/ })).toBeNull())
  expect(queryByRole('link', { name: /Family/ })).toBeNull()
  expect(await findByText(/Could not load space: not in room/)).toBeTruthy()
  expect(getByRole('button', { name: 'Retry' })).toBeTruthy()
})

it('keeps a selected space room reachable from the room list', async () => {
  const space = makeRoom({
    room_id: '!whatsapp:hs',
    name: 'WhatsApp',
    room_type: 'm.space',
  })
  const { findByRole, getByRole } = renderPage([OPS, space], undefined, {
    withSpaces: true,
    spaceChildren: {
      '!whatsapp:hs': [{ room_id: OPS.room_id, via: ['hs'], suggested: false }],
    },
  })
  await findByRole('button', { name: 'WhatsApp' })
  fireEvent.click(getByRole('button', { name: 'WhatsApp' }))

  // Spaces are filtered out of the list itself, so this is the only route to
  // the space's own timeline.
  const open = await findByRole('button', { name: 'Open space room' })
  expect(open).toBeTruthy()
})

it('reveals space move controls only once reordering is turned on', async () => {
  const one = makeRoom({
    room_id: '!one:hs',
    name: 'Space One',
    room_type: 'm.space',
  })
  const two = makeRoom({
    room_id: '!two:hs',
    name: 'Space Two',
    room_type: 'm.space',
  })
  const { services, findByRole, getByRole, queryByRole } = renderPage(
    [OPS, one, two],
    undefined,
    {
      withSpaces: true,
      spaceChildren: {
        '!one:hs': [{ room_id: OPS.room_id, via: ['hs'], suggested: false }],
        '!two:hs': [{ room_id: OPS.room_id, via: ['hs'], suggested: false }],
      },
    },
  )
  await findByRole('button', { name: 'Space One' })
  expect(queryByRole('button', { name: 'Move Space One down' })).toBeNull()

  // jsdom reports no media-query match, i.e. the wide vertical rail.
  fireEvent.click(getByRole('button', { name: 'Reorder spaces' }))
  fireEvent.click(getByRole('button', { name: 'Move Space One down' }))
  expect(services.settings.spaceOrder.value).toEqual([
    `${ACCOUNT}/!two:hs`,
    `${ACCOUNT}/!one:hs`,
  ])
})

it('moves a focused space with Alt-arrow keys without any visible chrome', async () => {
  const one = makeRoom({
    room_id: '!one:hs',
    name: 'Space One',
    room_type: 'm.space',
  })
  const two = makeRoom({
    room_id: '!two:hs',
    name: 'Space Two',
    room_type: 'm.space',
  })
  const { services, findByRole } = renderPage([OPS, one, two], undefined, {
    withSpaces: true,
    spaceChildren: {
      '!one:hs': [{ room_id: OPS.room_id, via: ['hs'], suggested: false }],
      '!two:hs': [{ room_id: OPS.room_id, via: ['hs'], suggested: false }],
    },
  })
  const first = await findByRole('button', { name: 'Space One' })
  fireEvent.keyDown(first, { key: 'ArrowDown', altKey: true })
  expect(services.settings.spaceOrder.value).toEqual([
    `${ACCOUNT}/!two:hs`,
    `${ACCOUNT}/!one:hs`,
  ])
})

function roomActionsDetails(container: ParentNode): HTMLDetailsElement {
  const details = container.querySelector('.room-actions-menu')
  if (!(details instanceof HTMLDetailsElement)) {
    throw new Error('expected room actions details menu')
  }
  return details
}

function roomActionsSummary(container: ParentNode): HTMLElement {
  const summary = roomActionsDetails(container).querySelector('summary')
  if (!(summary instanceof HTMLElement)) {
    throw new Error('expected room actions summary')
  }
  return summary
}

function roomPointerEvent(
  type: string,
  init: {
    pointerId: number
    pointerType: string
    clientX: number
    clientY: number
    isPrimary?: boolean
  },
): Event {
  const event = new MouseEvent(type, {
    bubbles: true,
    cancelable: true,
    clientX: init.clientX,
    clientY: init.clientY,
  })
  for (const [key, value] of Object.entries({
    pointerId: init.pointerId,
    pointerType: init.pointerType,
    clientX: init.clientX,
    clientY: init.clientY,
    isPrimary: init.isPrimary ?? true,
  })) {
    Object.defineProperty(event, key, { configurable: true, value })
  }
  return event
}

describe('RoomList', () => {
  it('renders a verification row above Invites and Decline drops it', async () => {
    const { findByRole, queryByRole, services } = renderPage()
    await findByRole('searchbox', { name: 'Filter by name' })
    services.verification.noteFrame(ACCOUNT, 'requested', {
      flowId: '$f',
      userId: '@me:example.org',
      deviceId: 'PHONE',
      emoji: null,
      decimals: null,
      reason: null,
    })
    expect(await findByRole('button', { name: /Verify PHONE/ })).toBeTruthy()
    fireEvent.click(await findByRole('button', { name: 'Decline' }))
    await waitFor(() =>
      expect(queryByRole('button', { name: /Verify PHONE/ })).toBeNull(),
    )
  })

  it('lists rooms with calculated DM titles and deep-link hrefs', async () => {
    const { findByText, container } = renderPage()

    expect(await findByText('Ops')).toBeTruthy()
    expect(await findByText('Bob')).toBeTruthy() // the DM's `display_name`

    const links = [...container.querySelectorAll('a.room-link')].map((a) =>
      a.getAttribute('href'),
    )
    expect(links).toContain(
      `/${ACCOUNT}/rooms/${encodeURIComponent('!ops:hs')}`,
    )
  })

  it('asks for the peer avatar of a rendered DM row, named or not (issue #992)', async () => {
    const namedDm = makeRoom({
      room_id: '!bridged-dm:hs',
      name: 'Bob (WhatsApp)',
      is_direct: true,
    })
    const asked: string[] = []
    // Through `configure`, after `renderPage`'s own handlers: msw takes the
    // latest `use` first.
    const answerMembers = () =>
      server.use(
        http.get(
          `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`,
          ({ params }) => {
            asked.push(String(params.roomId))
            return HttpResponse.json({
              data: [
                { user_id: '@me:example.org', membership: 'join' },
                {
                  user_id: '@bob:example.org',
                  membership: 'join',
                  avatar_url: 'mxc://hs/bob',
                },
              ],
            })
          },
        ),
      )
    const { services, findByText } = renderPage([OPS, namedDm], answerMembers)
    expect(await findByText('Bob (WhatsApp)')).toBeTruthy()

    await waitFor(() =>
      expect(services.rooms.dmAvatar(roomKey(namedDm as never))).toBe(
        'mxc://hs/bob',
      ),
    )
    // The DM's row asked; the room that is not direct did not.
    expect(asked).toEqual(['!bridged-dm:hs'])
  })

  it("drops a DM row's queued avatar read when the row unmounts (issue #992)", async () => {
    const asked: string[] = []
    let hold = () => {}
    const configure = (services: ReturnType<typeof testServices>) => {
      // Reads wait out a hold, so the row's read is still queued at unmount.
      hold = services.rooms.holdPreviews()
      server.use(
        http.get(
          `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`,
          ({ params }) => {
            asked.push(String(params.roomId))
            return HttpResponse.json({ data: [] })
          },
        ),
      )
    }
    const { findByText, unmount } = renderPage([OPS, DM], configure)
    expect(await findByText('Bob')).toBeTruthy()

    unmount()
    hold()
    await new Promise((resolve) => setTimeout(resolve, 50))
    expect(asked).toEqual([])
  })

  it('offers room actions from the control menu', async () => {
    const { container, findByText, getByRole } = renderPage()

    expect(await findByText('Ops')).toBeTruthy()
    const summary = roomActionsSummary(container)
    expect(summary.getAttribute('aria-label')).toBe('Rooms')
    expect(summary.getAttribute('title')).toBe(
      'Room actions (+; /join, /dm, /create, /find)',
    )
    expect(summary.getAttribute('aria-keyshortcuts')).toBe('+')
    expect(summary.getAttribute('role')).toBeNull()
    expect(summary.textContent).toContain('Rooms')
    const actions = ['Join', 'DM', 'Create', 'Find'].map((name) =>
      getByRole('link', { name }),
    )
    expect(actions.map((action) => action.textContent)).toEqual([
      'Join',
      'DM',
      'Create',
      'Find',
    ])
    expect(actions.map((action) => action.getAttribute('href'))).toEqual([
      '/rooms/discover#join',
      '/rooms/dm#dm',
      '/rooms/create#create',
      '/rooms/discover#find',
    ])
  })

  it('opens the room actions menu with +', async () => {
    const { container, findByText, getByRole } = renderPage()

    expect(await findByText('Ops')).toBeTruthy()
    const details = roomActionsDetails(container)
    expect(details.open).toBe(false)

    fireEvent.keyDown(document.body, { key: '+' })

    await waitFor(() => expect(details.open).toBe(true))
    await waitFor(() =>
      expect(document.activeElement).toBe(getByRole('link', { name: 'Join' })),
    )
  })

  it('closes the room actions menu after navigation', async () => {
    const { container, findByText, getByRole } = renderPage()

    expect(await findByText('Ops')).toBeTruthy()
    const details = roomActionsDetails(container)
    details.open = true

    fireEvent.click(getByRole('link', { name: 'Join' }))

    await waitFor(() => expect(details.open).toBe(false))
  })

  it('closes the room actions menu after hash-only navigation', async () => {
    history.replaceState(null, '', '/rooms/discover#join')
    const { container, findByText, getByRole } = renderPage()

    expect(await findByText('Ops')).toBeTruthy()
    const details = roomActionsDetails(container)
    details.open = true

    fireEvent.click(getByRole('link', { name: 'Find' }))

    await waitFor(() => expect(details.open).toBe(false))
  })

  it('closes the room actions menu with Escape', async () => {
    const { container, findByText, getByRole } = renderPage()

    expect(await findByText('Ops')).toBeTruthy()
    const details = roomActionsDetails(container)
    details.open = true

    fireEvent.keyDown(getByRole('link', { name: 'Join' }), {
      key: 'Escape',
    })

    expect(details.open).toBe(false)
  })

  it('closes the room actions menu with Android’s Back button', async () => {
    const back = fakeBackButton()
    const { container, findByText } = renderPage()

    expect(await findByText('Ops')).toBeTruthy()
    const details = roomActionsDetails(container)
    expect(back.listening()).toBe(false)
    details.open = true
    await waitFor(() => expect(back.listening()).toBe(true))

    back.press()

    expect(details.open).toBe(false)
    await waitFor(() => expect(back.listening()).toBe(false))
  })

  it('closes the room actions menu after clicking outside', async () => {
    const { container, findByText, getByRole } = renderPage()

    expect(await findByText('Ops')).toBeTruthy()
    const details = roomActionsDetails(container)
    details.open = true

    fireEvent.pointerDown(getByRole('link', { name: 'Join' }))
    expect(details.open).toBe(true)

    fireEvent.pointerDown(document.body)

    await waitFor(() => expect(details.open).toBe(false))
  })

  it('opens a room on a mobile tap', async () => {
    history.replaceState(null, '', '/')
    const { findByText, services } = renderPage()
    const ops = await findByText('Ops')
    const link = ops.closest('a.room-link')!
    const before = services.composerFocus.value

    fireEvent(
      link,
      roomPointerEvent('pointerdown', {
        pointerId: 1,
        pointerType: 'touch',
        clientX: 20,
        clientY: 20,
      }),
    )
    fireEvent(
      link,
      roomPointerEvent('pointerup', {
        pointerId: 1,
        pointerType: 'touch',
        clientX: 20,
        clientY: 20,
      }),
    )
    // Not yet: the list must still be there when the tap's click arrives, or
    // Android's WebView delivers that click to whatever the room put under the
    // finger, such as a link preview card.
    expect(location.pathname).toBe('/')

    // A tap's click carries `detail` 1, as Chromium and WebKit send it.
    const click = new MouseEvent('click', {
      bubbles: true,
      cancelable: true,
      detail: 1,
    })
    link.dispatchEvent(click)

    expect(click.defaultPrevented).toBe(true)
    expect(location.pathname).toBe(
      `/${ACCOUNT}/rooms/${encodeURIComponent('!ops:hs')}`,
    )
    // A tap leaves focus alone, even where the list stays beside the room, so
    // the soft keyboard does not open over a room the user only meant to read.
    await new Promise((resolve) => setTimeout(resolve, 0))
    expect(services.composerFocus.value).toBe(before)
  })

  it('does not let a tap whose click never came claim a later non-pointer click', async () => {
    history.replaceState(null, '', '/')
    const { findByText, services } = renderPage()
    const ops = await findByText('Ops')
    const link = ops.closest('a.room-link')!
    const before = services.composerFocus.value

    fireEvent(
      link,
      roomPointerEvent('pointerdown', {
        pointerId: 1,
        pointerType: 'touch',
        clientX: 20,
        clientY: 20,
      }),
    )
    fireEvent(
      link,
      roomPointerEvent('pointerup', {
        pointerId: 1,
        pointerType: 'touch',
        clientX: 20,
        clientY: 20,
      }),
    )
    // No click follows the tap. A click with no `detail`, as a screen reader
    // sends, is not the tap's: it opens the room as a click does, and hands
    // the composer the keyboard where the list stays beside the room.
    link.dispatchEvent(
      new MouseEvent('click', { bubbles: true, cancelable: true }),
    )

    expect(location.pathname).toBe(
      `/${ACCOUNT}/rooms/${encodeURIComponent('!ops:hs')}`,
    )
    await waitFor(() => expect(services.composerFocus.value).toBe(before + 1))
  })

  it.each<[string, (link: Element) => void]>([
    ['a click', (link) => fireEvent.click(link)],
    ['a modified click', (link) => fireEvent.click(link, { ctrlKey: true })],
    [
      'the keyboard',
      () =>
        fireEvent.keyDown(document.body, { key: 'ArrowDown', ctrlKey: true }),
    ],
  ])(
    'keeps the badge of a room opened by %s while it has an unread thread (#1671)',
    async (_, open) => {
      history.replaceState(null, '', '/')
      const { findByText, services } = renderPage([
        { ...OPS, notification_count: 2 },
      ])
      const link = (await findByText('Ops')).closest('a.room-link')!
      const key = `${ACCOUNT}/!ops:hs`
      services.threadUnread.recordLiveEvent(
        {
          account_id: ACCOUNT,
          room_id: '!ops:hs',
          event_id: '$reply',
          sender: '@bob:hs',
          origin_ts: 300,
          relates_to: { rel_type: 'm.thread', event_id: '$root' },
        } as unknown as Parameters<
          typeof services.threadUnread.recordLiveEvent
        >[0],
        { roomTitle: 'Ops' },
      )

      open(link)
      expect(services.rooms.unreadCount(key)).toBe(2)

      services.threadUnread.markThreadRead(ACCOUNT, '!ops:hs', '$root')
      open(link)
      expect(services.rooms.unreadCount(key)).toBe(0)
    },
  )

  it('opens a room click with one history entry', async () => {
    history.replaceState(null, '', '/')
    const { findByText } = renderPage()
    const ops = await findByText('Ops')
    const link = ops.closest('a.room-link')!
    const pushState = vi.spyOn(history, 'pushState')

    const click = new MouseEvent('click', { bubbles: true, cancelable: true })
    link.dispatchEvent(click)

    await waitFor(() =>
      expect(location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent('!ops:hs')}`,
      ),
    )
    expect(click.defaultPrevented).toBe(true)
    expect(pushState).toHaveBeenCalledTimes(1)
    pushState.mockRestore()

    history.back()
    await waitFor(() => expect(location.pathname).toBe('/'))
  })

  it('does not open a room when a mobile touch scrolls the list', async () => {
    history.replaceState(null, '', '/')
    const { findByText } = renderPage()
    const ops = await findByText('Ops')
    const link = ops.closest('a.room-link')!

    fireEvent(
      link,
      roomPointerEvent('pointerdown', {
        pointerId: 1,
        pointerType: 'touch',
        clientX: 20,
        clientY: 20,
      }),
    )
    fireEvent(
      link,
      roomPointerEvent('pointermove', {
        pointerId: 1,
        pointerType: 'touch',
        clientX: 20,
        clientY: 60,
      }),
    )
    fireEvent(
      link,
      roomPointerEvent('pointerup', {
        pointerId: 1,
        pointerType: 'touch',
        clientX: 20,
        clientY: 60,
      }),
    )
    expect(location.pathname).toBe('/')
    fireEvent.click(link)

    expect(location.pathname).toBe('/')
  })

  it('renders room avatars through the media proxy', async () => {
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/media/${ACCOUNT}/hs/avatar`,
        () =>
          new HttpResponse('avatar-bytes', {
            headers: { 'content-type': 'image/png' },
          }),
      ),
    )
    const { findByText, container } = renderPage([
      { ...OPS, avatar_url: 'mxc://hs/avatar' },
    ])

    await findByText('Ops')
    await waitFor(() => {
      const avatar = container.querySelector<HTMLImageElement>(
        '.room-row .room-avatar img',
      )
      expect(avatar?.src).toMatch(/^blob:/)
    })
    const link = container.querySelector('.room-link')!
    expect(link.querySelector('.room-avatar')).toBeTruthy()
    expect(link.querySelector('.room-copy .room-name')?.textContent).toBe('Ops')
  })

  it('renders colored fallback initials when a room has no avatar', async () => {
    const { findByText, container } = renderPage([OPS])

    await findByText('Ops')
    const avatar = container.querySelector<HTMLElement>('.room-avatar')!
    expect(avatar.textContent).toBe('O')
    expect(avatar.className).toMatch(/\broom-avatar-color-\d\b/)
    expect(avatar.querySelector('img')).toBeNull()
  })

  it('uses the other user’s avatar for a DM with no room avatar', async () => {
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/media/${ACCOUNT}/hs/bob`,
        () =>
          new HttpResponse('bob-avatar', {
            headers: { 'content-type': 'image/png' },
          }),
      ),
    )
    const { findByText, container } = renderPage([DM], undefined, {
      members: [
        { user_id: '@me:example.org', membership: 'join' },
        {
          user_id: '@bob:example.org',
          membership: 'join',
          display_name: 'Bob',
          avatar_url: 'mxc://hs/bob',
        },
      ],
    })

    await findByText('Bob')
    await waitFor(() => {
      const avatar = container.querySelector<HTMLImageElement>(
        '.room-row .room-avatar img',
      )
      expect(avatar?.src).toMatch(/^blob:/)
    })
  })

  it('filters: DMs, groups, and name query', async () => {
    const { findByText, getByRole, getByLabelText, queryByText } = renderPage()
    await findByText('Ops')

    fireEvent.click(getByRole('button', { name: 'DMs' }))
    expect(queryByText('Ops')).toBeNull()
    expect(await findByText('Bob')).toBeTruthy()

    fireEvent.click(getByRole('button', { name: 'Groups' }))
    expect(await findByText('Ops')).toBeTruthy()
    expect(queryByText('Bob')).toBeNull()

    // Name query overrides the category and matches the rendered title.
    fireEvent.input(getByLabelText('Filter by name'), {
      target: { value: 'bob' },
    })
    expect(await findByText('Bob')).toBeTruthy()
    expect(queryByText('#lounge:hs')).toBeNull()
  })

  it('toggles favorite promotion independently of category, sort, and name filters', async () => {
    const favoriteOps = { ...OPS, tags: [{ name: 'm.favourite', order: 0.8 }] }
    const favoriteWork = {
      ...OTHER,
      tags: [{ name: 'm.favourite', order: 0.2 }],
    }
    const { services, container, findByText, getByRole, getByLabelText } =
      renderPage([favoriteOps, LOUNGE, DM, favoriteWork])
    await findByText('Ops')
    const titles = () =>
      [...container.querySelectorAll('.room-name')].map((el) => el.textContent)
    changeSelect(getByRole('combobox', { name: 'Sort', exact: true }), 'az')
    await waitFor(() =>
      expect(titles()).toEqual(['Work', 'Ops', '#lounge:hs', 'Bob']),
    )

    const favs = getByRole('button', { name: 'Favs', exact: true })
    expect(favs.getAttribute('aria-pressed')).toBe('true')
    fireEvent.click(getByRole('button', { name: 'Groups', exact: true }))
    await waitFor(() => expect(titles()).toEqual(['Work', 'Ops', '#lounge:hs']))
    fireEvent.click(favs)
    await waitFor(() => expect(titles()).toEqual(['#lounge:hs', 'Ops', 'Work']))
    expect(favs.getAttribute('aria-pressed')).toBe('false')
    expect(container.querySelector('[role="separator"]')).toBeNull()
    expect(
      container.querySelector('.room-link')?.getAttribute('draggable'),
    ).toBeNull()
    expect(
      (
        getByRole('button', {
          name: 'Reorder favorites',
          exact: true,
        }) as HTMLButtonElement
      ).disabled,
    ).toBe(true)
    const move = vi.spyOn(services.favourites, 'move')
    const link = container.querySelector('.room-link')!
    fireEvent.keyDown(link, { key: 'ArrowDown', altKey: true })
    // The row ignores a drop that no drag preceded, whatever the guard does.
    fireEvent.dragStart(link)
    fireEvent.drop(link)
    expect(move).not.toHaveBeenCalled()

    fireEvent.input(getByLabelText('Filter by name'), {
      target: { value: 'ops' },
    })
    fireEvent.click(favs)
    await waitFor(() => expect(titles()).toEqual(['Ops']))
    expect((getByLabelText('Filter by name') as HTMLInputElement).value).toBe(
      'ops',
    )
  })

  it('sorts favorites by recent activity when the setting is on, without reordering', async () => {
    const quiet = {
      ...OPS,
      last_activity_ts: 10,
      tags: [{ name: 'm.favourite', order: 0.2 }],
    }
    const busy = {
      ...OTHER,
      last_activity_ts: 20,
      tags: [{ name: 'm.favourite', order: 0.8 }],
    }
    const plain = { ...LOUNGE, last_activity_ts: 30 }
    const { services, container, findByText, getByRole } = renderPage([
      quiet,
      plain,
      busy,
    ])
    await findByText('Ops')
    const titles = () =>
      [...container.querySelectorAll('.room-name')].map((el) => el.textContent)
    const reorder = getByRole('button', {
      name: 'Reorder favorites',
      exact: true,
    }) as HTMLButtonElement
    expect(titles()).toEqual(['Ops', 'Work', '#lounge:hs'])
    expect(reorder.disabled).toBe(false)

    services.settings.favoritesByActivity.value = true
    await waitFor(() => expect(titles()).toEqual(['Work', 'Ops', '#lounge:hs']))
    expect(
      getByRole('separator', { name: 'unpinned rooms', exact: true }),
    ).toBeTruthy()
    expect(reorder.disabled).toBe(true)
    expect(reorder.title).toContain('sorted by recent activity')
    const move = vi.spyOn(services.favourites, 'move')
    const link = container.querySelector('.room-link')!
    fireEvent.keyDown(link, { key: 'ArrowDown', altKey: true })
    // The row ignores a drop that no drag preceded, whatever the guard does.
    fireEvent.dragStart(link)
    fireEvent.drop(link)
    expect(move).not.toHaveBeenCalled()

    // A message in the quiet favorite moves it up, though a room below the
    // favorites is still the newest in the list.
    services.rooms.noteActivity(ACCOUNT, '!ops:hs', 25)
    await waitFor(() => expect(titles()).toEqual(['Ops', 'Work', '#lounge:hs']))
    services.rooms.noteActivity(OTHER_ACCOUNT, '!work:hs', 27)
    await waitFor(() => expect(titles()).toEqual(['Work', 'Ops', '#lounge:hs']))

    // The saved order comes back with the setting off.
    services.settings.favoritesByActivity.value = false
    await waitFor(() => expect(titles()).toEqual(['Ops', 'Work', '#lounge:hs']))
    expect(reorder.disabled).toBe(false)
  })

  it('preserves account narrowing while temporarily showing all available accounts', async () => {
    const { services, findByText, queryByText } = renderPage(
      undefined,
      (services) => {
        services.settings.roomAccountFilter.value = OTHER_ACCOUNT
      },
    )
    // An initial empty, still-loading account list must not erase the saved choice.
    await findByText('Work')
    await waitFor(() => expect(services.accounts.loading.value).toBe(false))
    expect(services.spaces.accountFilter).toBe(
      services.settings.roomAccountFilter,
    )
    expect(services.settings.roomAccountFilter.value).toBe(OTHER_ACCOUNT)
    expect(queryByText('Ops')).toBeNull()

    server.use(
      http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
        HttpResponse.json({ data: [makeAccount(ACCOUNT, '@me:example.org')] }),
      ),
    )
    await services.accounts.refresh()
    await findByText('Ops')
    expect(services.settings.roomAccountFilter.value).toBe(OTHER_ACCOUNT)
    server.use(
      http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
        HttpResponse.json({
          data: [
            makeAccount(ACCOUNT, '@me:example.org'),
            makeAccount(OTHER_ACCOUNT, '@work:example.org'),
          ],
        }),
      ),
    )
    await services.accounts.refresh()
    await findByText('Work')
    expect(queryByText('Ops')).toBeNull()
  })

  it('shows cached rooms without hidden account narrowing when the accounts request fails', async () => {
    const { services, findByText, queryByRole } = renderPage(
      undefined,
      (services) => {
        services.settings.roomAccountFilter.value = OTHER_ACCOUNT
        server.use(
          http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
            HttpResponse.json(
              { error: { code: 'unavailable', message: 'offline' } },
              { status: 503 },
            ),
          ),
        )
      },
    )
    await findByText('Ops')
    await findByText('Work')
    await waitFor(() => expect(services.accounts.error.value).not.toBeNull())
    expect(queryByRole('combobox', { name: 'Account' })).toBeNull()
    expect(services.settings.roomAccountFilter.value).toBe(OTHER_ACCOUNT)
  })

  it('clears reorder mode when Favs is disabled and preserves native link dragging', async () => {
    const { services, findByText, getByRole, container } = renderPage()
    await findByText('Ops')
    fireEvent.click(
      getByRole('button', { name: 'Reorder favorites', exact: true }),
    )
    expect(services.favourites.reordering.value).toBe(true)
    fireEvent.click(getByRole('button', { name: 'Favs', exact: true }))
    expect(services.favourites.reordering.value).toBe(false)
    const link = container.querySelector('.room-link')!
    const drag = new Event('dragstart', { bubbles: true, cancelable: true })
    fireEvent(link, drag)
    expect(drag.defaultPrevented).toBe(false)
    fireEvent.click(getByRole('button', { name: 'Favs', exact: true }))
    expect(services.favourites.reordering.value).toBe(false)
  })

  it('drops the dragged room even when the drop carries the link instead of its key', async () => {
    const favoriteOps = { ...OPS, tags: [{ name: 'm.favourite', order: 0.2 }] }
    const favoriteWork = {
      ...OTHER,
      tags: [{ name: 'm.favourite', order: 0.8 }],
    }
    const { services, container, findByText, getByRole } = renderPage([
      favoriteOps,
      LOUNGE,
      favoriteWork,
    ])
    await findByText('Work')
    fireEvent.click(
      getByRole('button', { name: 'Reorder favorites', exact: true }),
    )
    const link = (key: string) =>
      [...container.querySelectorAll<HTMLAnchorElement>('.room-link')].find(
        (node) => node.dataset.roomKey === key,
      )!
    const opsKey = `${ACCOUNT}/!ops:hs`
    const workKey = `${OTHER.account_id}/${OTHER.room_id}`
    await waitFor(() => expect(link(workKey).draggable).toBe(true))
    const move = vi.spyOn(services.favourites, 'move')
    fireEvent.dragStart(link(workKey), {
      dataTransfer: { setData: () => {}, effectAllowed: 'all' },
    })
    // Android's WebView hands the drop the dragged link's text and URL, not
    // the key that `dragstart` set.
    const linkText = `Work\n${link(workKey).href}`
    fireEvent.drop(link(opsKey).closest('li')!, {
      dataTransfer: { getData: () => linkText },
    })
    expect(move).toHaveBeenCalledTimes(1)
    expect(move.mock.calls[0]![0]).toBe(workKey)
  })

  it('keeps the native drag ref stable when an unpromoted room row updates', async () => {
    const { services, findByText, getByRole, container } = renderPage()
    await findByText('Ops')
    fireEvent.click(getByRole('button', { name: 'Favs', exact: true }))
    const link = [
      ...container.querySelectorAll<HTMLAnchorElement>('.room-link'),
    ].find((node) => node.dataset.roomKey === `${ACCOUNT}/!ops:hs`)!
    await waitFor(() => expect(link.getAttribute('draggable')).toBeNull())
    const remove = vi.spyOn(link, 'removeAttribute')
    services.rooms.noteUnreadCounts(ACCOUNT, '!ops:hs', 4, 0)
    await findByText('4')
    expect(remove).not.toHaveBeenCalledWith('draggable')
  })

  it('unread filter uses server-derived notification counts', async () => {
    const unreadOps = { ...OPS, notification_count: 1 }
    const { findByText, getByRole, queryByText } = renderPage([unreadOps, DM])
    await findByText('Ops')

    fireEvent.click(getByRole('button', { name: 'Unread' }))
    expect(await findByText('Ops')).toBeTruthy()
    expect(await findByText('1')).toBeTruthy() // badge
    expect(queryByText('Bob')).toBeNull()
  })

  describe('marking the shown rooms as read (ADR 0153)', () => {
    const NAME = 'Mark shown rooms as read'
    const unread = (room: Record<string, unknown>) => ({
      ...room,
      notification_count: 2,
    })
    const ref = (room: Record<string, unknown>) => ({
      account_id: room.account_id,
      room_id: room.room_id,
    })

    /** Record the rooms asked for, failing those in `failing`. */
    function captureMarked(failing: unknown[] = []) {
      const sent: unknown[] = []
      server.use(
        http.post(`${TEST_BASE_URL}/v1/rooms/read`, async ({ request }) => {
          const { rooms } = (await request.json()) as {
            rooms: { account_id: string; room_id: string }[]
          }
          sent.push(...rooms)
          return HttpResponse.json({
            data: rooms.map((room) =>
              failing.includes(room.room_id)
                ? { ...room, error: { code: 'bad_gateway', message: 'no' } }
                : { ...room, event_id: '$newest' },
            ),
          })
        }),
      )
      return sent
    }

    it('clears every room the Unread filter shows, once confirmed', async () => {
      const page = renderPage([unread(OPS), LOUNGE, DM, unread(OTHER)])
      const sent = captureMarked()
      await page.findByText('Ops')
      // The All filter shows unread rooms among read ones: no button there.
      expect(page.queryByRole('button', { name: NAME })).toBeNull()

      fireEvent.click(page.getByRole('button', { name: 'Unread' }))
      fireEvent.click(await page.findByRole('button', { name: NAME }))
      const dialog = await page.findByRole('dialog', {
        name: 'Mark 2 rooms as read?',
      })
      fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
      expect(page.queryByRole('dialog')).toBeNull()
      expect(sent).toEqual([])

      fireEvent.click(page.getByRole('button', { name: NAME }))
      fireEvent.click(page.getByRole('button', { name: 'Mark as read' }))
      expect(await page.findByText('Marked 2 rooms as read')).toBeTruthy()
      expect(sent).toHaveLength(2)
      expect(sent).toEqual(expect.arrayContaining([ref(OPS), ref(OTHER)]))
      expect(page.queryByRole('button', { name: NAME })).toBeNull()
      expect(page.queryByText('Ops')).toBeNull()
      // The button that opened the dialog is gone; the focus is not lost.
      expect(document.activeElement?.getAttribute('aria-label')).toBe('Rooms')
    })

    it('stops asking once told not to, but not when that is canceled', async () => {
      let settings!: ReturnType<typeof testServices>['settings']
      const page = renderPage([unread(OPS), unread(OTHER)], (services) => {
        settings = services.settings
      })
      const sent = captureMarked()
      await page.findByText('Ops')
      fireEvent.click(page.getByRole('button', { name: 'Unread' }))
      const dontAsk = () =>
        page.getByRole('checkbox', {
          name: "Don't ask again",
        }) as HTMLInputElement

      fireEvent.click(await page.findByRole('button', { name: NAME }))
      expect(document.activeElement?.textContent).toBe('Cancel')
      fireEvent.click(dontAsk())
      fireEvent.click(page.getByRole('button', { name: 'Cancel' }))
      expect(settings.confirmMarkShownRead.value).toBe(true)

      fireEvent.click(page.getByRole('button', { name: NAME }))
      expect(dontAsk().checked).toBe(false)
      fireEvent.click(dontAsk())
      expect(settings.confirmMarkShownRead.value).toBe(true)
      fireEvent.click(page.getByRole('button', { name: 'Mark as read' }))
      expect(settings.confirmMarkShownRead.value).toBe(false)
      await waitFor(() => expect(sent).toHaveLength(2))
    })

    it('clears at once, keeping the focus, when set not to ask', async () => {
      const page = renderPage([unread(OPS), LOUNGE], ({ settings }) => {
        settings.confirmMarkShownRead.value = false
      })
      const sent = captureMarked()
      await page.findByText('Ops')
      fireEvent.click(page.getByRole('button', { name: 'Unread' }))
      fireEvent.click(await page.findByRole('button', { name: NAME }))

      expect(page.queryByRole('dialog')).toBeNull()
      expect(await page.findByText('Marked 1 room as read')).toBeTruthy()
      expect(sent).toEqual([ref(OPS)])
      expect(page.queryByRole('button', { name: NAME })).toBeNull()
      expect(document.activeElement?.getAttribute('aria-label')).toBe('Rooms')
    })

    it('leaves the other accounts alone when one is selected', async () => {
      const page = renderPage([unread(OPS), unread(OTHER)])
      const sent = captureMarked()
      await page.findByText('Ops')
      fireEvent.click(page.getByRole('button', { name: 'Unread' }))
      changeSelect(page.getByRole('combobox', { name: 'Account' }), ACCOUNT)
      await waitFor(() => expect(page.queryByText('Work')).toBeNull())

      fireEvent.click(await page.findByRole('button', { name: NAME }))
      fireEvent.click(page.getByRole('button', { name: 'Mark as read' }))
      await waitFor(() => expect(sent).toEqual([ref(OPS)]))
    })

    it('clears the unread matches of a name search, which replaces the filter', async () => {
      const quiet = makeRoom({ room_id: '!ops2:hs', name: 'Ops archive' })
      const page = renderPage([unread(OPS), quiet, unread(OTHER)])
      const sent = captureMarked()
      await page.findByText('Ops')
      const search = page.getByRole('searchbox', { name: 'Filter by name' })
      const type = (value: string) =>
        fireEvent.input(search, { target: { value } })

      // Blank text matches every room, and is no search.
      type(' ')
      expect(page.queryByRole('button', { name: NAME })).toBeNull()
      type('archive')
      await waitFor(() => expect(page.queryByText('Work')).toBeNull())
      expect(page.queryByRole('button', { name: NAME })).toBeNull()

      type('ops')
      fireEvent.click(await page.findByRole('button', { name: NAME }))
      fireEvent.click(page.getByRole('button', { name: 'Mark as read' }))
      await waitFor(() => expect(sent).toEqual([ref(OPS)]))
      // Both matches stay listed; only the button goes.
      expect(page.getByText('Ops archive')).toBeTruthy()
      expect(page.queryByRole('button', { name: NAME })).toBeNull()
    })

    it('brings back a room that failed, and says so', async () => {
      const page = renderPage([unread(OPS), unread(LOUNGE)])
      captureMarked([OPS.room_id])
      await page.findByText('Ops')
      fireEvent.click(page.getByRole('button', { name: 'Unread' }))
      fireEvent.click(await page.findByRole('button', { name: NAME }))
      fireEvent.click(page.getByRole('button', { name: 'Mark as read' }))

      expect((await page.findByRole('alert')).textContent).toContain(
        'Marked 1 room as read, but 1 failed. Try again.',
      )
      expect(page.getByText('Ops')).toBeTruthy()
      expect(page.queryByText('#lounge:hs')).toBeNull()
      expect(page.getByRole('button', { name: NAME })).toBeTruthy()
    })
  })

  it('does not treat recent rooms with zero server counts as unread', async () => {
    const freshOps = {
      ...OPS,
      last_activity_ts: 200,
      last_event_id: '$ops-new',
    }
    const { findByText, getByRole, queryByText } = renderPage([freshOps])
    await findByText('Ops')

    fireEvent.click(getByRole('button', { name: 'Unread' }))

    expect(queryByText('Ops')).toBeNull()
    expect(await findByText('No rooms match the current filter.')).toBeTruthy()
  })

  it('unread filter includes rooms with nonzero server counts', async () => {
    const freshOps = {
      ...OPS,
      last_activity_ts: 200,
      last_event_id: '$ops-new',
      notification_count: 3,
    }
    const { findByText, getByRole } = renderPage([freshOps])
    await findByText('Ops')

    fireEvent.click(getByRole('button', { name: 'Unread' }))

    expect(await findByText('Ops')).toBeTruthy()
    expect(await findByText('3')).toBeTruthy()
  })

  it('marks a muted room with new messages: bold name, neutral dot, no badge (issue #1310)', async () => {
    const mutedOps = { ...OPS, notification_count: 0, unread_message_count: 4 }
    const { findByText, findByRole, queryByLabelText } = renderPage([
      mutedOps,
      DM,
    ])
    const name = await findByText('Ops')
    const row = name.closest('a')!
    expect(row.classList.contains('room-unread')).toBe(true)
    expect(await findByRole('img', { name: 'new messages' })).toBeTruthy()
    expect(queryByLabelText(/unread$/)).toBeNull()
    // A read room is neither bold nor dotted.
    const bob = (await findByText('Bob')).closest('a')!
    expect(bob.classList.contains('room-unread')).toBe(false)
    expect(bob.querySelector('.room-activity-dot')).toBeNull()
  })

  it('marks muted and mentions-only rooms by their own setting (ADR 0145 § 5)', async () => {
    const rooms = [
      {
        ...OPS,
        notification_mode: 'mute',
        effective_notification_mode: 'mute',
      },
      {
        ...LOUNGE,
        notification_mode: 'mentions_and_keywords',
        effective_notification_mode: 'mentions_and_keywords',
      },
      // Mentions-only by the account default, not by a setting of its own.
      {
        ...DM,
        notification_mode: 'default',
        effective_notification_mode: 'mentions_and_keywords',
      },
      // A server before v0.3.12 sends no mode.
      OTHER,
    ]
    const { findByText } = renderPage(rooms)
    const row = async (name: string) => (await findByText(name)).closest('a')!
    const glyph = async (name: string) =>
      (await row(name)).querySelector('.room-notification-glyph')

    expect((await glyph('Ops'))?.getAttribute('aria-label')).toBe('Muted')
    expect((await glyph('#lounge:hs'))?.getAttribute('aria-label')).toBe(
      'Mentions and keywords only',
    )
    expect(await glyph('Bob')).toBeNull()
    expect(await glyph('Work')).toBeNull()
  })

  it('updates the glyph when notification_settings.changed arrives', async () => {
    const rooms = [{ ...OPS, notification_mode: 'default' }]
    const { services, findByText, findByRole } = renderPage(rooms)
    const name = await findByText('Ops')
    expect(name.closest('a')!.querySelector('.room-notification-glyph')).toBe(
      null,
    )

    // Muted in another client: the server stores the mode, then says so.
    rooms[0] = { ...OPS, notification_mode: 'mute' }
    services.live.start()
    services.sockets[0].emitOpen()
    services.sockets[0].emitMessage(
      JSON.stringify({
        type: 'notification_settings.changed',
        account_id: ACCOUNT,
        payload: {},
      }),
    )
    expect(await findByRole('img', { name: 'Muted' })).toBeTruthy()
  })

  it('badges a notifying room without the activity dot, and bolds it too', async () => {
    const unreadOps = { ...OPS, notification_count: 2, unread_message_count: 2 }
    const { findByText, container } = renderPage([unreadOps])
    const row = (await findByText('Ops')).closest('a')!
    expect(row.classList.contains('room-unread')).toBe(true)
    expect(row.querySelector('.badge.unread-count')?.textContent).toBe('2')
    expect(container.querySelector('.room-activity-dot')).toBeNull()
  })

  it('clears the activity mark live when the room is read elsewhere', async () => {
    const mutedOps = { ...OPS, notification_count: 0, unread_message_count: 1 }
    const { services, findByText, container } = renderPage([mutedOps])
    await findByText('Ops')
    expect(container.querySelector('.room-activity-dot')).not.toBeNull()
    services.rooms.noteUnreadCounts(ACCOUNT, '!ops:hs', 0, 0, 0)
    await vi.waitFor(() =>
      expect(container.querySelector('.room-activity-dot')).toBeNull(),
    )
  })

  it('unread filter includes a room with activity but no notifications (issue #1310)', async () => {
    const mutedOps = { ...OPS, notification_count: 0, unread_message_count: 3 }
    const { findByText, getByRole, queryByText } = renderPage([mutedOps, DM])
    await findByText('Ops')

    fireEvent.click(getByRole('button', { name: 'Unread' }))
    expect(await findByText('Ops')).toBeTruthy()
    expect(queryByText('Bob')).toBeNull()
  })

  describe('a room whose only unread is a thread (#1766)', () => {
    type Services = ReturnType<typeof testServices>
    const replyInOps = ({ threadUnread }: Services) =>
      threadUnread.recordLiveEvent(
        {
          account_id: ACCOUNT,
          room_id: OPS.room_id,
          event_id: '$reply',
          sender: '@bob:hs',
          origin_ts: 300,
          relates_to: { rel_type: 'm.thread', event_id: '$root' },
        } as unknown as Parameters<typeof threadUnread.recordLiveEvent>[0],
        { roomTitle: 'Ops' },
      )
    const readOps = { ...OPS, notification_count: 0, unread_message_count: 0 }

    /** Record the rooms that the page asks to mark read. */
    function captureMarked() {
      const sent: unknown[] = []
      server.use(
        http.post(`${TEST_BASE_URL}/v1/rooms/read`, async ({ request }) => {
          const { rooms } = (await request.json()) as { rooms: object[] }
          sent.push(...rooms)
          return HttpResponse.json({
            data: rooms.map((room) => ({ ...room, event_id: '$newest' })),
          })
        }),
      )
      return sent
    }

    it('has the dot and a bold name until the thread is read', async () => {
      const { services, findByText, findByRole, queryByLabelText } = renderPage(
        [readOps, DM],
      )
      const row = (await findByText('Ops')).closest('a')!
      expect(row.querySelector('.room-activity-dot')).toBeNull()

      replyInOps(services)
      expect(await findByRole('img', { name: 'unread thread' })).toBeTruthy()
      expect(row.classList.contains('room-unread')).toBe(true)
      expect(queryByLabelText(/unread$/)).toBeNull()
      const bob = (await findByText('Bob')).closest('a')!
      expect(bob.querySelector('.room-activity-dot')).toBeNull()

      services.threadUnread.markThreadRead(ACCOUNT, '!ops:hs', '$root')
      await waitFor(() =>
        expect(row.querySelector('.room-activity-dot')).toBeNull(),
      )
      expect(row.classList.contains('room-unread')).toBe(false)
    })

    it('keeps the badge, without a dot, while the room has a count', async () => {
      const { services, findByText } = renderPage([
        { ...OPS, notification_count: 2, unread_message_count: 2 },
      ])
      const row = (await findByText('Ops')).closest('a')!
      replyInOps(services)
      await waitFor(() => expect(services.threadUnread.count.value).toBe(1))
      expect(row.querySelector('.badge.unread-count')?.textContent).toBe('2')
      expect(row.querySelector('.room-activity-dot')).toBeNull()
    })

    it('is in the Unread filter, and its button marks the room read', async () => {
      const sent = captureMarked()
      const page = renderPage([readOps, DM])
      await page.findByText('Ops')
      replyInOps(page.services)

      fireEvent.click(page.getByRole('button', { name: 'Unread' }))
      await waitFor(() => expect(page.queryByText('Bob')).toBeNull())
      expect(page.getByText('Ops')).toBeTruthy()

      fireEvent.click(
        await page.findByRole('button', { name: 'Mark shown rooms as read' }),
      )
      fireEvent.click(page.getByRole('button', { name: 'Mark as read' }))
      await waitFor(() => expect(page.queryByText('Ops')).toBeNull())
      expect(sent).toEqual([{ account_id: ACCOUNT, room_id: OPS.room_id }])
      expect(page.services.threadUnread.count.value).toBe(0)
    })

    it('is marked read by the button on a name search too', async () => {
      const sent = captureMarked()
      const quiet = makeRoom({ room_id: '!ops2:hs', name: 'Ops archive' })
      const page = renderPage([readOps, quiet, DM])
      await page.findByText('Ops')
      replyInOps(page.services)

      fireEvent.input(page.getByRole('searchbox', { name: 'Filter by name' }), {
        target: { value: 'ops' },
      })
      fireEvent.click(
        await page.findByRole('button', { name: 'Mark shown rooms as read' }),
      )
      fireEvent.click(page.getByRole('button', { name: 'Mark as read' }))
      await waitFor(() =>
        expect(sent).toEqual([{ account_id: ACCOUNT, room_id: OPS.room_id }]),
      )
      expect(page.getByText('Ops archive')).toBeTruthy()
    })
  })

  it('sinks a low-priority room below a separator of its own', async () => {
    const lowOps = { ...OPS, tags: [{ name: 'm.lowpriority' }] }
    const { findByText, container } = renderPage([lowOps, LOUNGE, DM, OTHER])
    await findByText('Ops')

    const titles = () =>
      [...container.querySelectorAll('.room-title')].map(
        (el) => el.childNodes[0]?.textContent,
      )
    // Ops is the second most recent, but low priority puts it last.
    await waitFor(() => expect(titles().at(-1)).toBe('Ops'))
    const separators = container.querySelectorAll('.room-separator')
    expect(separators).toHaveLength(1)
    expect(separators[0]!.getAttribute('aria-label')).toBe('low priority rooms')
    // Above the last row, not at the top of the list.
    expect(
      Number.parseFloat((separators[0] as HTMLElement).style.top),
    ).toBeGreaterThan(0)
    const label = separators[0]!.querySelector('.room-separator-label')
    expect(label?.textContent).toBe('Low priority')
    expect(label?.getAttribute('aria-hidden')).toBe('true')
  })

  it('labels the favourites line when every other room is low priority', async () => {
    const low = [{ name: 'm.lowpriority' }]
    const { findByText, container } = renderPage([
      { ...OPS, tags: low },
      { ...LOUNGE, tags: [{ name: 'm.favourite', order: 0.5 }] },
      { ...DM, tags: low },
    ])
    await findByText('Ops')

    await waitFor(() =>
      expect(container.querySelectorAll('.room-separator')).toHaveLength(1),
    )
    const separator = container.querySelector('.room-separator')!
    expect(separator.getAttribute('aria-label')).toBe('unpinned rooms')
    expect(separator.querySelector('.room-separator-label')?.textContent).toBe(
      'Low priority',
    )
  })

  it('pinning floats a room to the top with a separator, persisted', async () => {
    const { services, findByText, container } = renderPage()
    await findByText('Ops')

    const titles = () =>
      [...container.querySelectorAll('.room-title')].map(
        (el) => el.childNodes[0]?.textContent,
      )
    // Recent-activity default: DM & Work (now) before Ops before lounge.
    expect(titles().at(-1)).toBe('#lounge:hs')

    // Pin the oldest room; it floats to the top and a separator appears.
    const lounge = [...container.querySelectorAll('.room-row')].find((row) =>
      row.textContent!.includes('#lounge:hs'),
    )!
    fireEvent.click(lounge.querySelector('button.pin')!)

    await waitFor(() => expect(titles()[0]).toBe('#lounge:hs'))
    expect(container.querySelector('.room-separator')).toBeTruthy()
    const top = container.querySelector('.room-row')
    expect(top?.querySelector('button.pin')?.getAttribute('aria-pressed')).toBe(
      'true',
    )
    expect(services.settings.pinnedRooms.value).toEqual([])
    expect(
      services.rooms.rooms.value.find(
        (room) => roomKey(room) === roomKey(LOUNGE as never),
      )?.tags,
    ).toEqual([{ name: 'm.favourite', order: 0.5 }])
  })

  it('sort modes reorder the unpinned tail', async () => {
    const { findByText, getByLabelText, container } = renderPage([
      OPS,
      LOUNGE,
      OTHER,
    ])
    await findByText('Ops')

    changeSelect(getByLabelText('Sort'), 'az')
    const titles = [...container.querySelectorAll('.room-title')].map(
      (el) => el.childNodes[0]?.textContent,
    )
    expect(titles).toEqual(['#lounge:hs', 'Ops', 'Work'])
  })

  it('account dropdown narrows to one account', async () => {
    const { findByText, getByLabelText, queryByText } = renderPage()
    await findByText('Work')

    await waitFor(() => expect(getByLabelText('Account')).toBeTruthy())
    changeSelect(getByLabelText('Account'), OTHER_ACCOUNT)
    expect(await findByText('Work')).toBeTruthy()
    expect(queryByText('Ops')).toBeNull()
  })
})

describe('RoomList room menu (ADR 0145 § 5)', () => {
  const MODE_ROUTE = `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/notification-mode`
  const DIRECT_ROUTE = `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/direct`

  /** Record the modes written, answering each as the server would. */
  function recordModes(): string[] {
    const modes: string[] = []
    server.use(
      http.put(MODE_ROUTE, async ({ request }) => {
        const { mode } = (await request.json()) as { mode: string }
        modes.push(mode)
        return HttpResponse.json({
          data: { mode, effective_mode: mode === 'default' ? 'all' : mode },
        })
      }),
    )
    return modes
  }

  function recordTags(): string[] {
    const writes: string[] = []
    const record =
      (method: string) =>
      ({ params }: { params: Record<string, unknown> }) => {
        writes.push(`${method} ${String(params.roomId)} ${String(params.tag)}`)
        return HttpResponse.json({ data: {} })
      }
    const route = `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/tags/:tag`
    server.use(
      http.put(route, record('PUT')),
      http.delete(route, record('DELETE')),
    )
    return writes
  }

  const rowOf = async (view: ReturnType<typeof renderPage>, name: string) =>
    (await view.findByText(name)).closest<HTMLAnchorElement>('a.room-link')!

  async function openMenu(view: ReturnType<typeof renderPage>, name: string) {
    const row = await rowOf(view, name)
    row.focus()
    fireEvent.contextMenu(row, { clientX: 30, clientY: 40 })
    return view.findByRole('menu', { name: `Actions for ${name}` })
  }

  const item = (menu: HTMLElement, name: string) =>
    [...menu.querySelectorAll<HTMLButtonElement>('[role^=menuitem]')].find(
      (button) =>
        button.querySelector('.room-menu-label')?.textContent === name,
    )!

  const checks = (menu: HTMLElement) =>
    Object.fromEntries(
      [
        ...menu.querySelectorAll<HTMLButtonElement>('[role=menuitemcheckbox]'),
      ].map((button) => [
        button.querySelector('.room-menu-label')?.textContent,
        button.getAttribute('aria-checked'),
      ]),
    )

  it('closes with Android’s Back button (#1590)', async () => {
    const back = fakeBackButton()
    const view = renderPage([OPS])
    await openMenu(view, 'Ops')
    await waitFor(() => expect(back.listening()).toBe(true))

    back.press()

    await waitFor(() => expect(view.queryByRole('menu')).toBeNull())
    await waitFor(() => expect(back.listening()).toBe(false))
  })

  it('opens on right-click with the room’s current settings', async () => {
    const view = renderPage([
      {
        ...OPS,
        notification_mode: 'mute',
        tags: [{ name: 'm.lowpriority' }],
      },
      {
        ...DM,
        notification_mode: 'mentions_and_keywords',
        tags: [{ name: 'm.favourite', order: 0.5 }],
      },
    ])
    expect(checks(await openMenu(view, 'Ops'))).toEqual({
      Mute: 'true',
      Favorite: 'false',
      'Low priority': 'true',
      'Direct message': 'false',
    })
    // A second right-click moves the one menu to the other row.
    expect(checks(await openMenu(view, 'Bob'))).toEqual({
      Mute: 'false',
      Favorite: 'true',
      'Low priority': 'false',
      'Direct message': 'true',
    })
    expect(view.getAllByRole('menu')).toHaveLength(1)
  })

  it('mutes a room, and unmutes it to the account default', async () => {
    const modes = recordModes()
    const view = renderPage([
      { ...OPS, notification_mode: 'all' },
      { ...DM, notification_mode: 'mute' },
    ])
    fireEvent.click(item(await openMenu(view, 'Ops'), 'Mute'))
    await waitFor(() => expect(modes).toEqual(['mute']))
    expect(view.queryByRole('menu')).toBeNull()

    fireEvent.click(item(await openMenu(view, 'Bob'), 'Mute'))
    await waitFor(() => expect(modes).toEqual(['mute', 'default']))
  })

  it('asks for the mode when the list does not carry it, and waits for it', async () => {
    const modes = recordModes()
    let answer = () => {}
    const answered = new Promise<void>((resolve) => (answer = resolve))
    server.use(
      http.get(MODE_ROUTE, async () => {
        await answered
        return HttpResponse.json({
          data: { mode: 'mute', effective_mode: 'mute' },
        })
      }),
    )
    const view = renderPage([OPS])
    const menu = await openMenu(view, 'Ops')
    const mute = item(menu, 'Mute')
    expect(checks(menu).Mute).toBe('mixed')
    expect(mute.getAttribute('aria-disabled')).toBe('true')
    expect(document.activeElement).toBe(mute)
    // Too early to know which way to toggle.
    fireEvent.click(mute)
    expect(view.getByRole('menu')).toBe(menu)

    answer()
    await waitFor(() => expect(checks(menu).Mute).toBe('true'))
    expect(mute.hasAttribute('aria-disabled')).toBe(false)
    fireEvent.click(mute)
    await waitFor(() => expect(modes).toEqual(['default']))
  })

  it('asks again when the mode changes elsewhere while the menu is open', async () => {
    const modes = recordModes()
    let current = 'mute'
    let reads = 0
    server.use(
      http.get(MODE_ROUTE, () => {
        reads += 1
        return HttpResponse.json({
          data: { mode: current, effective_mode: 'mute' },
        })
      }),
    )
    const listeners = new Set<(frame: LiveFrame) => void>()
    const view = renderPage([OPS], (services) => {
      services.live.subscribe = (listener) => {
        listeners.add(listener)
        return () => listeners.delete(listener)
      }
    })
    const menu = await openMenu(view, 'Ops')
    await waitFor(() => expect(checks(menu).Mute).toBe('true'))

    current = 'all'
    const changed = (accountId: string) =>
      act(() => {
        for (const listener of [...listeners])
          listener({
            type: NOTIFICATION_SETTINGS_CHANGED,
            accountId,
            payload: {},
          })
      })
    changed('another-account')
    expect(checks(menu).Mute).toBe('true')
    changed(String(OPS.account_id))
    // The old answer is not trusted while the new one is on its way.
    expect(checks(menu).Mute).toBe('mixed')
    await waitFor(() => expect(checks(menu).Mute).toBe('false'))
    expect(reads).toBe(2)
    fireEvent.click(item(menu, 'Mute'))
    await waitFor(() => expect(modes).toEqual(['mute']))
  })

  it('says why it cannot mute when the mode could not be read', async () => {
    const modes = recordModes()
    server.use(
      http.get(MODE_ROUTE, () =>
        HttpResponse.json(
          { error: { code: 'upstream', message: 'homeserver said no' } },
          { status: 502 },
        ),
      ),
    )
    const view = renderPage([OPS])
    const mute = item(await openMenu(view, 'Ops'), 'Mute')
    await waitFor(() => expect(mute.hasAttribute('aria-disabled')).toBe(false))
    // Only a user who asked for it hears about it.
    expect(view.queryByRole('alert')).toBeNull()
    fireEvent.click(mute)
    expect((await view.findByRole('alert')).textContent).toContain(
      'Ops: homeserver said no',
    )
    expect(view.queryByRole('menu')).toBeNull()
    expect(modes).toEqual([])
  })

  it('names the room when a write is refused', async () => {
    server.use(
      http.put(MODE_ROUTE, () =>
        HttpResponse.json(
          { error: { code: 'upstream', message: 'homeserver said no' } },
          { status: 502 },
        ),
      ),
    )
    const view = renderPage([{ ...OPS, notification_mode: 'default' }])
    fireEvent.click(item(await openMenu(view, 'Ops'), 'Mute'))
    const alert = await view.findByRole('alert')
    expect(alert.textContent).toContain(
      'Ops: Could not change notifications: homeserver said no',
    )
  })

  it('writes the favorite and low-priority tags', async () => {
    const view = renderPage([{ ...OPS, notification_mode: 'default' }, DM])
    // After `renderPage`, whose own tag handlers would otherwise come first.
    const writes = recordTags()
    fireEvent.click(item(await openMenu(view, 'Ops'), 'Favorite'))
    await waitFor(() => expect(writes).toEqual(['PUT !ops:hs m.favourite']))
    expect(checks(await openMenu(view, 'Ops')).Favorite).toBe('true')

    fireEvent.click(item(view.getByRole('menu'), 'Low priority'))
    await waitFor(() =>
      expect(writes.slice(1).sort()).toEqual([
        'DELETE !ops:hs m.favourite',
        'PUT !ops:hs m.lowpriority',
      ]),
    )
    expect(checks(await openMenu(view, 'Ops'))).toMatchObject({
      Favorite: 'false',
      'Low priority': 'true',
    })
  })

  it('marks a room as a direct message', async () => {
    const writes: string[] = []
    server.use(
      http.put(DIRECT_ROUTE, ({ params }) => {
        writes.push(String(params.roomId))
        return HttpResponse.json({ data: {} })
      }),
    )
    const view = renderPage([{ ...OPS, notification_mode: 'default' }])
    fireEvent.click(item(await openMenu(view, 'Ops'), 'Direct message'))
    await waitFor(() => expect(writes).toEqual(['!ops:hs']))
    const row = await rowOf(view, 'Ops')
    await waitFor(() => expect(row.querySelector('.badge.dm')).toBeTruthy())
  })

  it('marks a room read from the item above Copy link', async () => {
    const marked: unknown[] = []
    const view = renderPage([
      {
        ...OPS,
        notification_mode: 'default',
        notification_count: 2,
        unread_message_count: 2,
      },
    ])
    server.use(
      http.post(`${TEST_BASE_URL}/v1/rooms/read`, async ({ request }) => {
        const { rooms } = (await request.json()) as {
          rooms: { account_id: string; room_id: string }[]
        }
        marked.push(...rooms)
        return HttpResponse.json({
          data: rooms.map((ref) => ({ ...ref, event_id: '$newest' })),
        })
      }),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/threads`,
        () => HttpResponse.json({ data: [] }),
      ),
    )
    const row = await rowOf(view, 'Ops')
    expect(row.querySelector('.unread-count')).toBeTruthy()
    const menu = await openMenu(view, 'Ops')
    const labels = [...menu.querySelectorAll('.room-menu-label')].map(
      (label) => label.textContent,
    )
    expect(labels.indexOf('Mark read')).toBe(labels.indexOf('Copy link') - 1)
    await waitFor(() =>
      expect(item(menu, 'Mark read').hasAttribute('aria-disabled')).toBe(false),
    )

    fireEvent.click(item(menu, 'Mark read'))

    expect(view.queryByRole('menu')).toBeNull()
    await waitFor(() =>
      expect(marked).toEqual([
        { account_id: OPS.account_id, room_id: OPS.room_id },
      ]),
    )
    await waitFor(() =>
      expect(
        view
          .getAllByRole('status')
          .some((region) => region.textContent === 'Marked Ops as read'),
      ).toBe(true),
    )
    expect(row.querySelector('.unread-count')).toBeNull()
  })

  it('names the room that could not be marked read', async () => {
    const view = renderPage([{ ...OPS, notification_mode: 'default' }])
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/rooms/read`,
        () => new HttpResponse(null, { status: 503 }),
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/threads`,
        () => HttpResponse.json({ data: [] }),
      ),
    )
    const menu = await openMenu(view, 'Ops')
    await waitFor(() =>
      expect(item(menu, 'Mark read').hasAttribute('aria-disabled')).toBe(false),
    )
    fireEvent.click(item(menu, 'Mark read'))
    expect((await view.findByRole('alert')).textContent).toContain(
      'Ops: could not mark as read',
    )
  })

  it('copies a matrix.to link, by alias where the room has one', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    const view = renderPage([
      { ...OPS, notification_mode: 'default' },
      { ...LOUNGE, notification_mode: 'default' },
      { ...DM, room_id: '!v12room', notification_mode: 'default' },
    ])
    const menu = await openMenu(view, 'Ops')
    fireEvent.click(item(menu, 'Copy link'))
    await waitFor(() => expect(item(menu, 'Link copied')).toBeTruthy())
    const announced = () =>
      view
        .getAllByRole('status')
        .filter((region) => region.textContent === 'Link copied')
    expect(announced()).toHaveLength(1)
    expect(menu.contains(announced()[0])).toBe(false)
    await waitFor(() => expect(view.queryByRole('menu')).toBeNull(), {
      timeout: 2000,
    })
    expect(announced()).toHaveLength(1)
    const lounge = await openMenu(view, '#lounge:hs')
    // Emptied, so that the next copy is announced as well.
    expect(announced()).toHaveLength(0)
    fireEvent.click(item(lounge, 'Copy link'))
    // A room id with no server of its own joins through the account's.
    fireEvent.click(item(await openMenu(view, 'Bob'), 'Copy link'))
    expect(writeText.mock.calls.flat()).toEqual([
      'https://matrix.to/#/!ops%3Ahs?via=hs',
      'https://matrix.to/#/%23lounge%3Ahs',
      'https://matrix.to/#/!v12room?via=example.org',
    ])
  })

  it('keeps the menu open to say a copy failed', async () => {
    vi.stubGlobal('navigator', {
      clipboard: { writeText: vi.fn().mockRejectedValue(new Error('denied')) },
    })
    const view = renderPage([{ ...OPS, notification_mode: 'default' }])
    const menu = await openMenu(view, 'Ops')
    fireEvent.click(item(menu, 'Copy link'))
    await waitFor(() => expect(item(menu, 'Could not copy link')).toBeTruthy())
    expect(view.getByRole('menu')).toBeTruthy()
  })

  it('works from the keyboard and gives the row its focus back', async () => {
    const view = renderPage([
      { ...OPS, notification_mode: 'default' },
      { ...DM, notification_mode: 'default' },
    ])
    const row = await rowOf(view, 'Ops')
    row.focus()
    fireEvent.keyDown(row, { key: 'F10', shiftKey: true })
    const menu = await view.findByRole('menu')
    expect(document.activeElement).toBe(item(menu, 'Mute'))
    fireEvent.keyDown(document.activeElement!, { key: 'ArrowUp' })
    expect(document.activeElement).toBe(item(menu, 'Leave room'))
    fireEvent.keyDown(document.activeElement!, { key: 'ArrowDown' })
    fireEvent.keyDown(document.activeElement!, { key: 'ArrowDown' })
    expect(document.activeElement).toBe(item(menu, 'Favorite'))
    fireEvent.keyDown(document.activeElement!, { key: 'Escape' })
    await waitFor(() => expect(view.queryByRole('menu')).toBeNull())
    expect(document.activeElement).toBe(row)

    // An action moves the row, and the focus goes with it.
    fireEvent.keyDown(row, { key: 'ContextMenu' })
    fireEvent.click(item(await view.findByRole('menu'), 'Low priority'))
    await waitFor(() => expect(view.queryByRole('menu')).toBeNull())
    expect(row.dataset.index).toBe('1')
    expect(document.activeElement).toBe(row)
  })

  describe('Leave room', () => {
    /** Count the leaves sent, answering each with `answer`. */
    function serveLeave(
      answer: () => Response = () => HttpResponse.json({ data: {} }),
    ): string[] {
      const left: string[] = []
      server.use(
        http.post(
          `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/leave`,
          ({ params }) => {
            left.push(String(params.roomId))
            return answer()
          },
        ),
      )
      return left
    }

    const ROOMS = [
      { ...OPS, notification_mode: 'default' as const },
      { ...DM, notification_mode: 'default' as const },
    ]

    const ready = (button: HTMLElement) =>
      button.getAttribute('aria-disabled') !== 'true'

    async function choose(view: ReturnType<typeof renderPage>) {
      fireEvent.click(item(await openMenu(view, 'Ops'), 'Leave room'))
      const dialog = await view.findByRole('dialog', { name: 'Leave Ops' })
      const confirm = within(dialog).getByRole('button', {
        name: 'Leave room',
      })
      return { dialog, confirm }
    }

    it('asks first, and Cancel leaves nothing', async () => {
      const left = serveLeave()
      const view = renderPage(ROOMS)
      const { dialog, confirm } = await choose(view)
      expect(view.queryByRole('menu')).toBeNull()
      // Not before it is known whether anyone else is in the room.
      expect(ready(confirm)).toBe(false)
      fireEvent.click(confirm)
      await waitFor(() => expect(ready(confirm)).toBe(true))
      expect(
        within(dialog).getByText(/stop receiving messages from this room/),
      ).toBeTruthy()

      fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
      await waitFor(() => expect(view.queryByRole('dialog')).toBeNull())
      expect(document.activeElement).toBe(await rowOf(view, 'Ops'))
      expect(left).toEqual([])
    })

    it('leaves a room this account is the last member of', async () => {
      const left = serveLeave()
      const view = renderPage(ROOMS, undefined, {
        members: [{ user_id: '@me:example.org', membership: 'join' }],
      })
      const { dialog, confirm } = await choose(view)
      await waitFor(() => expect(ready(confirm)).toBe(true))
      expect(within(dialog).getByText(/only joined member/)).toBeTruthy()

      server.use(
        http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
          HttpResponse.json({ data: ROOMS.slice(1) }),
        ),
      )
      fireEvent.click(confirm)
      await waitFor(() => expect(view.queryByRole('dialog')).toBeNull())
      expect(left).toEqual([OPS.room_id])
      expect(view.queryByText('Ops')).toBeNull()
      // The next row takes the focus the departed one had.
      expect(document.activeElement?.closest('.room-row')).not.toBeNull()
    })

    it('says a leave axon timed out on is still running', async () => {
      serveLeave(() =>
        HttpResponse.json(
          { error: { code: 'gateway_timeout', message: 'timed out' } },
          { status: 504 },
        ),
      )
      const view = renderPage(ROOMS)
      const { dialog, confirm } = await choose(view)
      await waitFor(() => expect(ready(confirm)).toBe(true))
      confirm.focus()
      fireEvent.click(confirm)

      expect(
        await within(dialog).findByText(LEAVE_PENDING_MESSAGE),
      ).toBeTruthy()
      expect(
        within(dialog).queryByRole('button', { name: 'Leave room' }),
      ).toBeNull()
      // The button that had the focus is gone.
      const close = within(dialog).getByRole('button', { name: 'Close' })
      await waitFor(() => expect(document.activeElement).toBe(close))
      fireEvent.click(close)
      await waitFor(() => expect(view.queryByRole('dialog')).toBeNull())
    })

    it('keeps the question open when the leave fails', async () => {
      serveLeave(() =>
        HttpResponse.json(
          { error: { code: 'upstream', message: 'homeserver said no' } },
          { status: 502 },
        ),
      )
      const view = renderPage(ROOMS)
      const { dialog, confirm } = await choose(view)
      await waitFor(() => expect(ready(confirm)).toBe(true))
      fireEvent.click(confirm)

      expect((await within(dialog).findByRole('alert')).textContent).toBe(
        'Could not leave room: homeserver said no',
      )
      // Said once: not in the list's banner behind the dialog as well.
      expect(view.getAllByText(/homeserver said no/)).toHaveLength(1)
      expect(ready(confirm)).toBe(true)
    })

    it('returns to the room list when the room left is the open one', async () => {
      serveLeave()
      const view = renderPage(ROOMS)
      const path = `/${OPS.account_id}/rooms/${encodeURIComponent(String(OPS.room_id))}`
      window.history.replaceState(null, '', path)
      // `RoomPage`, not mounted here, is what marks the open room.
      view.services.activeRoom.value = roomKey(OPS as never)
      const { confirm } = await choose(view)
      await waitFor(() => expect(ready(confirm)).toBe(true))
      expect(window.location.pathname).toBe(path)
      fireEvent.click(confirm)
      await waitFor(() => expect(window.location.pathname).toBe('/'))
    })

    it('offers another try when the member list cannot be read', async () => {
      const left = serveLeave()
      const view = renderPage(ROOMS)
      await rowOf(view, 'Ops')
      let down = true
      server.use(
        http.get(
          `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`,
          () =>
            down
              ? HttpResponse.json(
                  { error: { code: 'internal', message: 'db down' } },
                  { status: 500 },
                )
              : HttpResponse.json({
                  data: [{ user_id: '@me:example.org', membership: 'join' }],
                }),
        ),
      )
      const { dialog, confirm } = await choose(view)
      expect((await within(dialog).findByRole('alert')).textContent).toBe(
        'Could not check who else is in this room: db down',
      )
      expect(within(dialog).queryByText(/Checking/)).toBeNull()
      expect(ready(confirm)).toBe(false)
      fireEvent.click(confirm)
      expect(left).toEqual([])

      down = false
      const again = within(dialog).getByRole('button', { name: 'Try again' })
      again.focus()
      fireEvent.click(again)
      expect(await within(dialog).findByText(/only joined member/)).toBeTruthy()
      expect(within(dialog).queryByRole('alert')).toBeNull()
      expect(ready(confirm)).toBe(true)
      expect(document.activeElement).toBe(
        within(dialog).getByRole('button', { name: 'Cancel' }),
      )
    })
  })

  it('opens from the row’s button, and a second press closes it', async () => {
    const view = renderPage([{ ...OPS, notification_mode: 'default' }])
    const button = await view.findByRole('button', { name: 'Actions for Ops' })
    const press = () => {
      fireEvent(
        button,
        roomPointerEvent('pointerdown', {
          pointerId: 1,
          pointerType: 'mouse',
          clientX: 0,
          clientY: 0,
        }),
      )
      fireEvent.click(button, { detail: 1 })
    }
    press()
    expect(await view.findByRole('menu')).toBeTruthy()
    expect(button.getAttribute('aria-expanded')).toBe('true')
    press()
    await waitFor(() => expect(view.queryByRole('menu')).toBeNull())
    press()
    fireEvent.keyDown(await view.findByRole('menu'), { key: 'Escape' })
    await waitFor(() => expect(view.queryByRole('menu')).toBeNull())
    expect(document.activeElement).toBe(button)

    press()
    fireEvent.click(item(await view.findByRole('menu'), 'Low priority'))
    await waitFor(() => expect(view.queryByRole('menu')).toBeNull())
    expect(document.activeElement).toBe(button)
  })

  it('closes on an Escape that comes before the first paint', async () => {
    const view = renderPage([{ ...OPS, notification_mode: 'default' }])
    const row = await rowOf(view, 'Ops')
    row.focus()
    // Once the menu has mounted and taken the focus, but before its effects.
    const escaped = new Promise<boolean>((resolve) => {
      const onFocus = ({ target }: FocusEvent) => {
        if (
          !(target instanceof Element) ||
          target.closest('[role=menu]') === null
        )
          return
        document.removeEventListener('focusin', onFocus)
        queueMicrotask(() => {
          fireEvent.keyDown(target, { key: 'Escape' })
          resolve(true)
        })
      }
      document.addEventListener('focusin', onFocus)
    })
    // Not `fireEvent`, whose `act` would run the effects too soon.
    row.dispatchEvent(
      new MouseEvent('contextmenu', { bubbles: true, cancelable: true }),
    )
    expect(await escaped).toBe(true)
    await waitFor(() => expect(view.queryByRole('menu')).toBeNull())
    expect(document.activeElement).toBe(row)
  })

  it('closes when the window is resized', async () => {
    const view = renderPage([{ ...OPS, notification_mode: 'default' }])
    await openMenu(view, 'Ops')
    fireEvent(window, new Event('resize'))
    await waitFor(() => expect(view.queryByRole('menu')).toBeNull())
  })

  describe('touch', () => {
    const touch = (type: string, at: { x: number; y: number }) =>
      roomPointerEvent(type, {
        pointerId: 1,
        pointerType: 'touch',
        clientX: at.x,
        clientY: at.y,
      })
    const realClick = () =>
      new MouseEvent('click', { bubbles: true, cancelable: true, detail: 1 })
    const at = { x: 20, y: 20 }
    const holdFor = (ms: number) => vi.advanceTimersByTime(ms)
    const startTimers = () => {
      vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
      onTestFinished(() => {
        vi.useRealTimers()
      })
    }

    it('a hold opens the menu, and its release neither opens the room nor picks an item', async () => {
      history.replaceState(null, '', '/')
      const modes = recordModes()
      const view = renderPage([{ ...OPS, notification_mode: 'default' }])
      const row = await rowOf(view, 'Ops')
      startTimers()
      row.dispatchEvent(touch('pointerdown', at))
      holdFor(600)
      vi.useRealTimers()
      const menu = await view.findByRole('menu')
      // Opening under a finger takes no focus, so no soft keyboard moves.
      expect(menu.contains(document.activeElement)).toBe(false)

      row.dispatchEvent(touch('pointerup', at))
      // Chromium and WebKit send the release's click to the row; Android's
      // WebView can send it to whatever is under the finger by then.
      row.dispatchEvent(realClick())
      item(menu, 'Mute').dispatchEvent(realClick())
      document
        .querySelector('.context-menu-backdrop')!
        .dispatchEvent(realClick())
      await new Promise((resolve) => setTimeout(resolve, 0))
      expect(location.pathname).toBe('/')
      expect(view.getByRole('menu')).toBeTruthy()

      // A tap that begins on an item is a choice.
      item(menu, 'Mute').dispatchEvent(touch('pointerdown', at))
      item(menu, 'Mute').dispatchEvent(realClick())
      await waitFor(() => expect(modes).toEqual(['mute']))
      expect(view.queryByRole('menu')).toBeNull()
    })

    it('a held menu outlasts a change of height, but not of width', async () => {
      const view = renderPage([{ ...OPS, notification_mode: 'default' }])
      const row = await rowOf(view, 'Ops')
      row.getBoundingClientRect = () => new DOMRect(0, 450, 200, 50)
      startTimers()
      row.dispatchEvent(touch('pointerdown', at))
      // `act`, so that the menu is listening for a resize by the end of it.
      act(() => void holdFor(600))
      vi.useRealTimers()
      const menu = await view.findByRole('menu')
      const { innerWidth, innerHeight } = window
      onTestFinished(() => {
        Object.assign(window, { innerWidth, innerHeight })
      })
      expect(menu.style.top).toBe('500px')
      window.innerHeight = 300
      act(() => void window.dispatchEvent(new Event('resize')))
      expect(view.getByRole('menu')).toBe(menu)
      // Placed again for the height there is now.
      expect(menu.style.top).toBe('296px')

      window.innerWidth = innerWidth - 100
      act(() => void window.dispatchEvent(new Event('resize')))
      await waitFor(() => expect(view.queryByRole('menu')).toBeNull())
    })

    it('a scroll cancels the hold', async () => {
      const view = renderPage([{ ...OPS, notification_mode: 'default' }])
      const row = await rowOf(view, 'Ops')
      startTimers()
      row.dispatchEvent(touch('pointerdown', at))
      row.dispatchEvent(touch('pointermove', { x: 20, y: 45 }))
      holdFor(600)
      row.dispatchEvent(touch('pointercancel', { x: 20, y: 45 }))
      vi.useRealTimers()
      await new Promise((resolve) => setTimeout(resolve, 0))
      expect(view.queryByRole('menu')).toBeNull()
    })

    it('a reorder that begins during the hold cancels it', async () => {
      const view = renderPage([
        {
          ...OPS,
          notification_mode: 'default',
          tags: [{ name: 'm.favourite', order: 0.5 }],
        },
      ])
      const row = await rowOf(view, 'Ops')
      const reorder = await view.findByRole('button', {
        name: 'Reorder favorites',
      })
      startTimers()
      row.dispatchEvent(touch('pointerdown', at))
      holdFor(300)
      fireEvent.click(reorder)
      holdFor(300)
      vi.useRealTimers()
      await view.findByRole('button', { name: 'Done reordering favorites' })
      expect(view.queryByRole('menu')).toBeNull()
    })

    it('leaves the hold to dragging in reorder mode', async () => {
      const view = renderPage([
        {
          ...OPS,
          notification_mode: 'default',
          tags: [{ name: 'm.favourite', order: 0.5 }],
        },
      ])
      const row = await rowOf(view, 'Ops')
      const drag = () => {
        const event = new Event('dragstart', {
          bubbles: true,
          cancelable: true,
        })
        Object.defineProperty(event, 'dataTransfer', { value: null })
        row.dispatchEvent(event)
        return event.defaultPrevented
      }
      // The finger's drag is refused even where a mouse is the primary pointer,
      // as here, and the row itself stays draggable for it.
      expect(row.getAttribute('draggable')).toBe('true')
      row.dispatchEvent(touch('pointerdown', at))
      row.dispatchEvent(touch('pointerup', at))
      expect(drag()).toBe(true)

      fireEvent.click(
        await view.findByRole('button', { name: 'Reorder favorites' }),
      )
      await view.findByRole('button', { name: 'Done reordering favorites' })
      startTimers()
      row.dispatchEvent(touch('pointerdown', at))
      holdFor(600)
      vi.useRealTimers()
      await new Promise((resolve) => setTimeout(resolve, 0))
      expect(view.queryByRole('menu')).toBeNull()
      expect(drag()).toBe(false)
    })
  })
})

describe('RoomList keyboard shortcuts (ADR 0078)', () => {
  const ctrl = { ctrlKey: true }

  it('Ctrl-K focuses the name filter and un-collapses the sidebar', async () => {
    const { services, findByText, getByLabelText } = renderPage()
    await findByText('Ops')
    services.settings.sidebarCollapsed.value = true

    fireEvent.keyDown(document.body, { key: 'k', ...ctrl })

    await waitFor(() =>
      expect(document.activeElement).toBe(getByLabelText('Filter by name')),
    )
    expect(services.settings.sidebarCollapsed.value).toBe(false)
  })

  it('Ctrl-K reaches the filter even from inside the composer', async () => {
    const { findByText, getByLabelText } = renderPage()
    await findByText('Ops')
    // A modifier chord fires while typing; a bare one must not.
    const textarea = document.createElement('textarea')
    document.body.append(textarea)
    textarea.focus()

    fireEvent.keyDown(textarea, { key: 'k', ...ctrl })

    await waitFor(() =>
      expect(document.activeElement).toBe(getByLabelText('Filter by name')),
    )
    textarea.remove()
  })

  it('Ctrl-Shift-Y cycles categories independently of Favs and drops the name query', async () => {
    const { services, findByText, getByLabelText } = renderPage()
    await findByText('Ops')
    fireEvent.input(getByLabelText('Filter by name'), {
      target: { value: 'ops' },
    })

    const cycle = ['dms', 'groups', 'unread', 'all']
    for (const expected of cycle) {
      fireEvent.keyDown(document.body, {
        key: 'Y',
        ctrlKey: true,
        shiftKey: true,
      })
      expect(services.settings.roomFilter.value).toBe(expected)
    }
    // Cycling a category clears the name filter, as in the TUI (ADR 0042).
    expect((getByLabelText('Filter by name') as HTMLInputElement).value).toBe(
      '',
    )
  })

  it('Ctrl-Alt-F toggles Favs without touching the category or name query', async () => {
    const { services, findByText, getByRole, getByLabelText } = renderPage()
    await findByText('Ops')
    services.settings.roomFilter.value = 'groups'
    const input = getByLabelText('Filter by name') as HTMLInputElement
    fireEvent.input(input, { target: { value: 'ops' } })
    const favs = getByRole('button', { name: 'Favs', exact: true })
    expect(favs.getAttribute('aria-keyshortcuts')).toBe('Control+Alt+F')
    expect(favs.getAttribute('title')).toBe('Keep favs at top (Ctrl-Alt-F)')

    // From the name filter, where the user may well be typing; twice, so a
    // handler closed over stale state would fail the second press.
    for (const expected of [false, true]) {
      expect(
        fireEvent.keyDown(input, { key: 'f', ctrlKey: true, altKey: true }),
      ).toBe(false)
      expect(services.settings.favoritesFirst.value).toBe(expected)
      await waitFor(() =>
        expect(favs.getAttribute('aria-pressed')).toBe(String(expected)),
      )
    }
    expect(services.settings.roomFilter.value).toBe('groups')
    expect(services.settings.roomNameFilter.value).toBe('ops')
    expect(input.value).toBe('ops')
  })

  it('Ctrl-Alt-F leaves AltGr and IME composition to the text field', async () => {
    const { services, findByText, getByLabelText } = renderPage()
    await findByText('Ops')
    const input = getByLabelText('Filter by name')
    const chord = { key: 'f', ctrlKey: true, altKey: true }
    const altGraph = new KeyboardEvent('keydown', {
      ...chord,
      bubbles: true,
      cancelable: true,
    })
    Object.defineProperty(altGraph, 'getModifierState', {
      value: (modifier: string) => modifier === 'AltGraph',
    })

    expect(fireEvent(input, altGraph)).toBe(true)
    expect(fireEvent.keyDown(input, { ...chord, isComposing: true })).toBe(true)
    expect(services.settings.favoritesFirst.value).toBe(true)
  })

  it('Ctrl-Shift-S cycles the sort in the TUI’s order', async () => {
    const { services, findByText } = renderPage()
    await findByText('Ops')

    for (const expected of ['oldest', 'az', 'za', 'recent']) {
      fireEvent.keyDown(document.body, {
        key: 'S',
        ctrlKey: true,
        shiftKey: true,
      })
      expect(services.settings.roomSort.value).toBe(expected)
    }
  })

  it('Ctrl-Up and Ctrl-Down step rooms on Windows and Linux', async () => {
    history.replaceState(null, '', '/')
    const { findByText } = renderPage([OPS, LOUNGE])
    await findByText('Ops')

    fireEvent.keyDown(document.body, { key: 'ArrowDown', ctrlKey: true })

    await waitFor(() =>
      expect(location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent('!ops:hs')}`,
      ),
    )
  })

  it('uses Cmd-Option-Up and Cmd-Option-Down for room stepping on macOS', async () => {
    vi.stubGlobal('navigator', {
      ...navigator,
      userAgent: 'MacIntel',
      maxTouchPoints: 0,
    })
    history.replaceState(null, '', '/')
    const { findByText } = renderPage([OPS, LOUNGE])
    await findByText('Ops')

    fireEvent.keyDown(document.body, { key: 'ArrowDown', metaKey: true })
    expect(location.pathname).toBe('/')

    fireEvent.keyDown(document.body, {
      key: 'ArrowDown',
      metaKey: true,
      altKey: true,
    })

    await waitFor(() =>
      expect(location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent('!ops:hs')}`,
      ),
    )
  })

  it('arrows rove focus across the room links and back to the filter', async () => {
    const { findByText, getByLabelText, container } = renderPage()
    await findByText('Ops')
    const filter = getByLabelText('Filter by name')
    const links = [
      ...container.querySelectorAll<HTMLAnchorElement>('a.room-link'),
    ]
    filter.focus()

    fireEvent.keyDown(filter, { key: 'ArrowDown' })
    expect(document.activeElement).toBe(links[0])

    fireEvent.keyDown(links[0], { key: 'ArrowDown' })
    expect(document.activeElement).toBe(links[1])

    fireEvent.keyDown(links[1], { key: 'ArrowUp' })
    expect(document.activeElement).toBe(links[0])

    // Up off the top returns to where the sequence began.
    fireEvent.keyDown(links[0], { key: 'ArrowUp' })
    expect(document.activeElement).toBe(filter)
  })

  it('arrows from the filter land on Invites before the first room', async () => {
    const { findByText, findByRole, getByLabelText, container, services } =
      renderPage()
    await findByText('Ops')
    services.invites.noteAdded({
      account_id: ACCOUNT,
      account_user_id: '@me:hs',
      room_id: '!inv:hs',
      name: 'Pending',
      inviter_user_id: '@alice:hs',
      is_direct: false,
      encrypted: false,
      invited_at: '2026-08-14T12:00:00+00:00',
    })
    const invites = await findByRole('link', { name: /Invites/ })
    const filter = getByLabelText('Filter by name')
    const firstRoom = container.querySelector<HTMLAnchorElement>(
      'a.room-link[data-index="0"]',
    )
    expect(firstRoom).not.toBeNull()
    filter.focus()

    fireEvent.keyDown(filter, { key: 'ArrowDown' })
    expect(document.activeElement).toBe(invites)

    fireEvent.keyDown(invites, { key: 'ArrowDown' })
    expect(document.activeElement).toBe(firstRoom)

    fireEvent.keyDown(firstRoom!, { key: 'ArrowUp' })
    expect(document.activeElement).toBe(invites)

    fireEvent.keyDown(invites, { key: 'ArrowUp' })
    expect(document.activeElement).toBe(filter)

    filter.focus()
    fireEvent.keyDown(filter, { key: 'ArrowUp' })
    expect(document.activeElement).toBe(invites)
  })

  it('clears the room filter with the clear button and keeps focus in the filter', async () => {
    const { findByText, getByLabelText, getByRole, queryByRole } = renderPage()
    await findByText('Ops')
    const filter = getByLabelText('Filter by name') as HTMLInputElement

    fireEvent.input(filter, { target: { value: 'ops' } })
    expect(getByRole('button', { name: 'Clear room filter' })).toBeTruthy()

    fireEvent.click(getByRole('button', { name: 'Clear room filter' }))

    expect(filter.value).toBe('')
    expect(queryByRole('button', { name: 'Clear room filter' })).toBeNull()
    expect(document.activeElement).toBe(filter)
  })

  it('does not let the clear button take focus from the filter on press', async () => {
    const { findByText, getByLabelText, getByRole } = renderPage()
    await findByText('Ops')
    const filter = getByLabelText('Filter by name') as HTMLInputElement
    fireEvent.input(filter, { target: { value: 'ops' } })

    // A default-prevented mousedown is what stops the focus shift (and the
    // iOS keyboard collapse) that makes the tap miss. fireEvent returns
    // false when the event was cancelled.
    const notCancelled = fireEvent.mouseDown(
      getByRole('button', { name: 'Clear room filter' }),
    )

    expect(notCancelled).toBe(false)
  })

  it('Escape clears a non-empty room filter before asking for the composer', async () => {
    const { services, findByText, getByLabelText } = renderPage()
    await findByText('Ops')
    const filter = getByLabelText('Filter by name') as HTMLInputElement
    fireEvent.input(filter, { target: { value: 'ops' } })
    const before = services.composerFocus.value

    fireEvent.keyDown(filter, { key: 'Escape' })

    expect(filter.value).toBe('')
    expect(services.composerFocus.value).toBe(before)

    fireEvent.keyDown(filter, { key: 'Escape' })

    expect(services.composerFocus.value).toBe(before + 1)
  })

  it('Escape from an empty room list asks for the composer', async () => {
    const { services, findByText, getByLabelText } = renderPage()
    await findByText('Ops')
    const before = services.composerFocus.value

    fireEvent.keyDown(getByLabelText('Filter by name'), { key: 'Escape' })

    expect(services.composerFocus.value).toBe(before + 1)
  })

  it('Enter on a focused room row asks the new room composer for focus', async () => {
    const { services, findByText } = renderPage()
    const rowText = await findByText('Ops')
    const row = rowText.closest<HTMLAnchorElement>('a.room-link')!
    const before = services.composerFocus.value

    row.focus()
    fireEvent.keyDown(row, { key: 'Enter' })

    await waitFor(() => expect(services.composerFocus.value).toBe(before + 1))
    expect(window.location.pathname).toBe(
      `/${ACCOUNT}/rooms/${encodeURIComponent('!ops:hs')}`,
    )
  })

  it('Enter in the name filter opens the only matching room and asks for composer focus', async () => {
    const { services, findByText, getByLabelText } = renderPage()
    await findByText('Ops')
    const filter = getByLabelText('Filter by name') as HTMLInputElement
    const before = services.composerFocus.value

    fireEvent.input(filter, { target: { value: 'lou' } })
    expect(await findByText('#lounge:hs')).toBeTruthy()
    fireEvent.keyDown(filter, { key: 'Enter' })

    await waitFor(() => expect(services.composerFocus.value).toBe(before + 1))
    expect(window.location.pathname).toBe(
      `/${ACCOUNT}/rooms/${encodeURIComponent('!lounge:hs')}`,
    )
  })

  it('Enter in the name filter opens the top match when several rooms match', async () => {
    // The older room comes first in the response, so only the recent-first
    // sort can make Ops the top match.
    const { services, findByText, getByLabelText } = renderPage([LOUNGE, OPS])
    await findByText('Ops')
    const filter = getByLabelText('Filter by name') as HTMLInputElement
    const before = services.composerFocus.value

    fireEvent.input(filter, { target: { value: 'o' } })
    expect(await findByText('#lounge:hs')).toBeTruthy()
    expect(await findByText('Ops')).toBeTruthy()
    fireEvent.keyDown(filter, { key: 'Enter' })

    await waitFor(() => expect(services.composerFocus.value).toBe(before + 1))
    expect(window.location.pathname).toBe(
      `/${ACCOUNT}/rooms/${encodeURIComponent('!ops:hs')}`,
    )
  })

  it('Enter in the name filter does nothing when no room matches', async () => {
    const { services, findByText, getByLabelText, queryByText } = renderPage()
    await findByText('Ops')
    const filter = getByLabelText('Filter by name') as HTMLInputElement
    const before = services.composerFocus.value
    const path = window.location.pathname

    fireEvent.input(filter, { target: { value: 'no such room' } })
    await waitFor(() => expect(queryByText('Ops')).toBeNull())
    fireEvent.keyDown(filter, { key: 'Enter' })
    // Past the deferral the focus bump would take.
    await new Promise((resolve) => setTimeout(resolve, 20))

    expect(services.composerFocus.value).toBe(before)
    expect(window.location.pathname).toBe(path)
  })

  it('a mouse click on a room row asks the new room composer for focus', async () => {
    const { services, findByText } = renderPage()
    const rowText = await findByText('Ops')
    const row = rowText.closest<HTMLAnchorElement>('a.room-link')!
    const before = services.composerFocus.value

    fireEvent.click(row)

    await waitFor(() => expect(services.composerFocus.value).toBe(before + 1))
    expect(window.location.pathname).toBe(
      `/${ACCOUNT}/rooms/${encodeURIComponent('!ops:hs')}`,
    )
  })

  it('a mouse click leaves focus to the room title in the single-pane layout', async () => {
    const matchMedia = vi.spyOn(window, 'matchMedia').mockImplementation(
      (query: string) =>
        ({
          media: query,
          matches: query === SINGLE_PANE_QUERY,
          onchange: null,
          addListener: () => {},
          removeListener: () => {},
          addEventListener: () => {},
          removeEventListener: () => {},
          dispatchEvent: () => false,
        }) as MediaQueryList,
    )
    try {
      const { services, findByText } = renderPage()
      const rowText = await findByText('Ops')
      const row = rowText.closest<HTMLAnchorElement>('a.room-link')!
      const before = services.composerFocus.value

      fireEvent.click(row)

      await waitFor(() =>
        expect(window.location.pathname).toBe(
          `/${ACCOUNT}/rooms/${encodeURIComponent('!ops:hs')}`,
        ),
      )
      await new Promise((resolve) => setTimeout(resolve, 20))
      expect(services.composerFocus.value).toBe(before)
    } finally {
      matchMedia.mockRestore()
    }
  })
})

describe('RoomList account labels', () => {
  it('rows carry the localpart while the dropdown keeps full ids', async () => {
    const { findByText, container, getByLabelText } = renderPage()
    await findByText('Ops')

    const metas = [
      ...container.querySelectorAll('.room-meta, .room-title-meta'),
    ].map((el) => el.textContent ?? '')
    expect(metas.some((m) => m.startsWith('@me ·'))).toBe(true)
    expect(metas.some((m) => m.startsWith('@work ·'))).toBe(true)
    expect(metas.some((m) => m.includes('example.org'))).toBe(false)

    const options = [
      ...getByLabelText('Account').querySelectorAll('option'),
    ].map((el) => el.textContent)
    expect(options).toContain('@me:example.org')
    expect(options).toContain('@work:example.org')
  })

  it("shows each account's unread total in the dropdown", async () => {
    const { findByText, getByLabelText } = renderPage([
      { ...OPS, notification_count: 2 },
      { ...LOUNGE, notification_count: 3 },
      makeRoom({
        account_id: OTHER_ACCOUNT,
        account_user_id: '@work:example.org',
        room_id: '!work:hs',
        name: 'Work',
        notification_count: 4,
      }),
    ])
    await findByText('Work')

    const options = [
      ...getByLabelText('Account').querySelectorAll('option'),
    ].map((el) => el.textContent)
    expect(options).toEqual([
      'All accounts (9 unread)',
      '@me:example.org (5 unread)',
      '@work:example.org (4 unread)',
    ])
  })

  it('flags unread in the other accounts when one account is selected', async () => {
    const { findByText, getByLabelText, getByRole, container, queryByRole } =
      renderPage([
        { ...OPS, notification_count: 2 },
        makeRoom({
          account_id: OTHER_ACCOUNT,
          account_user_id: '@work:example.org',
          room_id: '!work:hs',
          name: 'Work',
          notification_count: 4,
        }),
      ])
    await findByText('Work')
    const select = getByLabelText('Account') as HTMLSelectElement

    // "All accounts" already shows everything.
    expect(container.querySelector('.account-unread-elsewhere')).toBeNull()
    expect(select.classList.contains('has-unread-elsewhere')).toBe(false)

    changeSelect(select, ACCOUNT)
    const badge = await waitFor(() => {
      const el = container.querySelector('.account-unread-elsewhere')
      expect(el).not.toBeNull()
      return el as HTMLElement
    })
    expect(badge.textContent).toBe('4')
    expect(
      queryByRole('img', { name: '4 unread in other account' }),
    ).not.toBeNull()
    // The caption keeps the select's accessible name clean; the count is its
    // description.
    expect(select.getAttribute('aria-describedby')).toBe(badge.id)
    expect(getByRole('combobox', { name: 'Account' })).toBe(select)
    expect(select.classList.contains('has-unread-elsewhere')).toBe(true)

    // Switching accounts flips which side counts as "elsewhere".
    changeSelect(select, OTHER_ACCOUNT)
    await waitFor(() => {
      expect(
        container.querySelector('.account-unread-elsewhere')?.textContent,
      ).toBe('2')
    })

    // Back to "All accounts", which already covers everything.
    changeSelect(select, 'all')
    await waitFor(() => {
      expect(container.querySelector('.account-unread-elsewhere')).toBeNull()
    })
    expect(select.classList.contains('has-unread-elsewhere')).toBe(false)
  })

  it('omits the account entirely when only one account has rooms', async () => {
    const { findByText, container } = renderPage([OPS, LOUNGE])
    await findByText('Ops')

    const metas = [
      ...container.querySelectorAll('.room-meta, .room-title-meta'),
    ].map((el) => el.textContent ?? '')
    expect(metas.every((m) => !m.includes('@me'))).toBe(true)
  })

  it('omits the account selector when stored rooms belong to one active account', async () => {
    const { findByText, queryByLabelText, queryByText } = renderPage(
      [OPS, OTHER],
      undefined,
      { activeAccounts: [makeAccount(ACCOUNT, '@me:example.org')] },
    )
    await findByText('Ops')

    await waitFor(() => {
      expect(queryByLabelText('Account')).toBeNull()
      expect(queryByText('Work')).toBeNull()
    })
  })

  it('hides rooms and account filters for logged-out accounts', async () => {
    const { findByText, queryByLabelText, queryByText } = renderPage(
      [OPS, OTHER],
      undefined,
      {
        activeAccounts: [
          makeAccount(ACCOUNT, '@me:example.org'),
          {
            ...makeAccount(OTHER_ACCOUNT, '@work:example.org'),
            state: 'deactivated',
          },
        ],
      },
    )
    await findByText('Ops')

    await waitFor(() => {
      expect(queryByLabelText('Account')).toBeNull()
      expect(queryByText('Work')).toBeNull()
    })
  })

  it('gives the room name its own ellipsizable box', async () => {
    const { findByText, container } = renderPage()
    await findByText('Ops')

    const names = [...container.querySelectorAll('.room-title .room-name')]
    expect(names.length).toBe(container.querySelectorAll('.room-row').length)
    expect(names.map((el) => el.textContent)).toContain('Ops')
  })

  it('shows stripped latest-message previews by default', async () => {
    const previewRoom = {
      ...OPS,
      last_event_id: '$latest',
      last_activity_ts: Date.now() - 60_000,
    }
    const paths: string[] = []
    const record = ({ request }: { request: Request }) => {
      paths.push(new URL(request.url).pathname)
    }
    server.events.on('request:start', record)
    onTestFinished(() => server.events.removeListener('request:start', record))
    const { findByText, container } = renderPage([previewRoom], undefined, {
      previews: [
        {
          account_id: ACCOUNT,
          room_id: '!ops:hs',
          event_id: '$latest',
          sender: '@bob:example.org',
          sender_display_name: 'Bob',
          origin_ts: previewRoom.last_activity_ts,
          msgtype: 'm.text',
          body: '**this** is the [start](https://example.org) of the message',
          truncated: false,
        },
      ],
    })

    expect(
      await findByText('Bob: this is the start of the message'),
    ).toBeTruthy()
    expect(container.querySelector('.room-title-meta')?.textContent).toBe('1m')
    expect(container.querySelector('.room-meta')).toBeNull()
    // One batch read: no timeline pages, and no member list for the name.
    expect(paths.filter((path) => path === '/v1/rooms/previews')).toHaveLength(
      1,
    )
    expect(paths.filter((path) => /\/(timeline|members)$/.test(path))).toEqual(
      [],
    )
  })

  it('against a server without batch previews, previews the latest text message when newer events are non-text', async () => {
    const previewRoom = {
      ...OPS,
      last_event_id: '$reaction',
      last_activity_ts: Date.now() - 60_000,
    }
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/timeline`,
        () =>
          HttpResponse.json({
            data: {
              events: [
                {
                  account_id: ACCOUNT,
                  room_id: '!ops:hs',
                  event_id: '$reaction',
                  sender: '@me:example.org',
                  origin_ts: previewRoom.last_activity_ts,
                  arrival_order: previewRoom.last_activity_ts,
                  type: 'm.reaction',
                  body: null,
                  content: {},
                  redacted: false,
                  edited: false,
                  edit_count: 0,
                  relates_to: {
                    rel_type: 'm.annotation',
                    event_id: '$text',
                    key: '👍',
                  },
                },
                {
                  account_id: ACCOUNT,
                  room_id: '!ops:hs',
                  event_id: '$state',
                  sender: '@me:example.org',
                  origin_ts: previewRoom.last_activity_ts - 1,
                  arrival_order: previewRoom.last_activity_ts - 1,
                  type: 'm.room.topic',
                  state_key: '',
                  body: 'topic',
                  content: { topic: 'topic' },
                  redacted: false,
                  edited: false,
                  edit_count: 0,
                },
                {
                  account_id: ACCOUNT,
                  room_id: '!ops:hs',
                  event_id: '$text',
                  sender: '@bob:example.org',
                  origin_ts: previewRoom.last_activity_ts - 2,
                  arrival_order: previewRoom.last_activity_ts - 2,
                  type: 'm.room.message',
                  body: 'the previous text message',
                  content: {
                    msgtype: 'm.text',
                    body: 'the previous text message',
                  },
                  redacted: false,
                  edited: false,
                  edit_count: 0,
                },
              ],
              next_cursor: null,
            },
          }),
      ),
    )
    const { findByText } = renderPage(
      [previewRoom],
      (services) => {
        services.settings.previewRoom.value = true
      },
      { previews: 'unsupported' },
    )

    // The second 405, which settles that the route is missing, comes
    // after the first retry delay.
    expect(
      await findByText(
        'Bob: the previous text message',
        {},
        { timeout: 5_000 },
      ),
    ).toBeTruthy()
  })

  it('against a server without batch previews, skips a redacted latest message and previews the one before it', async () => {
    const previewRoom = {
      ...OPS,
      last_event_id: '$redacted',
      last_activity_ts: Date.now() - 60_000,
    }
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/timeline`,
        () =>
          HttpResponse.json({
            data: {
              events: [
                // A removed message keeps its `m.room.message` type but loses
                // its body: previewable-looking, unpreviewable in fact.
                {
                  account_id: ACCOUNT,
                  room_id: '!ops:hs',
                  event_id: '$redacted',
                  sender: '@bob:example.org',
                  origin_ts: previewRoom.last_activity_ts,
                  arrival_order: previewRoom.last_activity_ts,
                  type: 'm.room.message',
                  body: null,
                  content: {},
                  redacted: true,
                  edited: false,
                  edit_count: 0,
                },
                {
                  account_id: ACCOUNT,
                  room_id: '!ops:hs',
                  event_id: '$text',
                  sender: '@bob:example.org',
                  origin_ts: previewRoom.last_activity_ts - 1,
                  arrival_order: previewRoom.last_activity_ts - 1,
                  type: 'm.room.message',
                  body: 'still here',
                  content: { msgtype: 'm.text', body: 'still here' },
                  redacted: false,
                  edited: false,
                  edit_count: 0,
                },
              ],
              next_cursor: null,
            },
          }),
      ),
    )
    const { findByText } = renderPage(
      [previewRoom],
      (services) => {
        services.settings.previewRoom.value = true
      },
      { previews: 'unsupported' },
    )

    // The second 405, which settles that the route is missing, comes
    // after the first retry delay.
    expect(
      await findByText('Bob: still here', {}, { timeout: 5_000 }),
    ).toBeTruthy()
  })
})

describe('RoomList selection and shortcut hints', () => {
  it('marks the open room with aria-current, and only that one', async () => {
    const { services, findByText, container } = renderPage()
    await findByText('Ops')

    expect(container.querySelectorAll('[aria-current]').length).toBe(0)

    services.activeRoom.value = roomKey(OPS as never)

    await waitFor(() => {
      const current = container.querySelectorAll('a.room-link[aria-current]')
      expect(current.length).toBe(1)
      expect(current[0].getAttribute('aria-current')).toBe('page')
      expect(current[0].textContent).toContain('Ops')
    })

    // Switching rooms moves the marker rather than adding a second one.
    services.activeRoom.value = roomKey(LOUNGE as never)
    await waitFor(() => {
      const current = container.querySelectorAll('a.room-link[aria-current]')
      expect(current.length).toBe(1)
      expect(current[0].textContent).toContain('#lounge:hs')
    })
  })

  it('the room controls advertise the chords that drive them', async () => {
    const { findByText, getByLabelText, container } = renderPage()
    await findByText('Ops')

    const nameFilter = getByLabelText('Filter by name')
    expect(nameFilter.getAttribute('title')).toBe(
      'Filter rooms by name (Ctrl-K)',
    )
    expect(nameFilter.getAttribute('aria-keyshortcuts')).toBe('Control+K')

    const sort = getByLabelText('Sort')
    expect(sort.getAttribute('title')).toBe('Cycle sort order (Ctrl-Shift-S)')
    expect(sort.getAttribute('aria-keyshortcuts')).toBe('Control+Shift+S')

    // The chord cycles the group, so it is announced there, not per chip.
    const group = container.querySelector('.filter-group')!
    expect(group.getAttribute('aria-keyshortcuts')).toBe('Control+Shift+Y')
    const dms = [...group.querySelectorAll('button')].find(
      (b) => b.textContent === 'DM',
    )!
    expect(dms.getAttribute('aria-label')).toBe('DMs')
    expect(dms.getAttribute('title')).toBe(
      'Show DMs — cycle filters (Ctrl-Shift-Y)',
    )
    expect(dms.getAttribute('aria-keyshortcuts')).toBeNull()
  })

  /**
   * A count update in one room must wake one row. The room list used to read
   * unread state from one map-valued signal, so every room subscribed to every
   * update. At 1594 rooms that was 1594 renders and ~0.9MB of VDOM garbage per
   * event — the room list's whole performance problem.
   *
   * jsdom has no layout, so the list here renders unwindowed, which is exactly
   * what makes the fan-out observable: every row is mounted and able to render.
   */
  it('an event in one room re-renders only that room’s row', async () => {
    const renders = new Map<string, number>()
    const previous = options.diffed
    options.diffed = (vnode) => {
      if (typeof vnode.type === 'function') {
        const name = vnode.type.name
        renders.set(name, (renders.get(name) ?? 0) + 1)
      }
      previous?.(vnode)
    }
    try {
      const { services, findByText } = renderPage()
      await findByText('Ops')
      await waitFor(() => expect(renders.get('RoomRow')).toBeGreaterThan(0))

      renders.clear()
      services.rooms.noteUnreadCounts(ACCOUNT, '!ops:hs', 2, 0)
      await waitFor(() => expect(renders.get('RoomRow')).toBe(1))

      // And the badge really did land, so the single render is the right one.
      expect(await findByText('2')).toBeTruthy()
    } finally {
      options.diffed = previous
    }
  })
})

it('shows an Invites row only while invites are pending', async () => {
  const { findByRole, queryByRole, services } = renderPage()
  expect(queryByRole('link', { name: /Invites/ })).toBeNull()
  services.invites.noteAdded({
    account_id: ACCOUNT,
    account_user_id: '@me:hs',
    room_id: '!inv:hs',
    name: 'Pending',
    inviter_user_id: '@alice:hs',
    is_direct: false,
    encrypted: false,
    invited_at: '2026-08-14T12:00:00+00:00',
  })
  expect(await findByRole('link', { name: /Invites/ })).toBeTruthy()
  expect(await findByRole('link', { name: /1 pending invites/ })).toBeTruthy()
  services.invites.noteRemoved(ACCOUNT, '!inv:hs')
  await waitFor(() =>
    expect(queryByRole('link', { name: /Invites/ })).toBeNull(),
  )
})

it('removes a confirmed empty space from the picker and restores All rooms', async () => {
  const empty = makeRoom({
    room_id: '!empty:hs',
    name: 'Empty',
    room_type: 'm.space',
  })
  const populated = makeRoom({
    room_id: '!full:hs',
    name: 'Populated',
    room_type: 'm.space',
  })
  const { services, findByRole, queryByRole } = renderPage(
    [OPS, empty, populated],
    (services) => {
      services.spaces.selected.value = `${ACCOUNT}/!empty:hs`
    },
    {
      withSpaces: true,
      spaceChildren: {
        '!full:hs': [{ room_id: OPS.room_id, via: ['hs'], suggested: false }],
      },
    },
  )
  await findByRole('button', { name: 'Populated' })
  await waitFor(() => expect(services.spaces.loading.value.size).toBe(0))
  expect(queryByRole('button', { name: 'Empty' })).toBeNull()
  expect(services.spaces.selected.value).toBeNull()
  expect(await findByRole('link', { name: /Ops/ })).toBeTruthy()
  expect(services.settings.spaceOrder.value).toEqual([])
})
