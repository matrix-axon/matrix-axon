import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
  type RenderResult,
} from '@testing-library/preact'
import { HttpResponse, delay, http } from 'msw'
import { setupServer } from 'msw/node'
import { LocationProvider } from 'preact-iso'
import { signal } from '@preact/signals'
import {
  afterAll,
  afterEach,
  beforeAll,
  describe,
  expect,
  it,
  vi,
} from 'vitest'
import { ServicesContext } from '../services'
import { createMembersStore } from '../stores/members'
import {
  emptyRoomDetails,
  emptyRoomPreview,
  roomDetailsKey,
  type RoomDetailsStore,
} from '../stores/room-details'
import type { RoomDto } from '../stores/room-list'
import { DIRECT_UNSUPPORTED_MESSAGE } from '../stores/rooms'
import {
  discoveredRoom,
  hierarchyChild,
  hierarchyPage,
  homeserverDetailsDto,
  memberPage,
  metadataDto,
  roomDiscovery,
  roomPageReadHandlers,
  snapshot,
  spaceDiscovery,
  spaceReadHandlers,
  unknownSnapshot,
} from '../test/room-details'
import { TEST_BASE_URL, testServices } from '../test/services'
import { RoomInfoPanel } from './RoomInfoPanel'
import { fakeBackButton } from '../test/back-button'

const ACCOUNT = '6b53f7f0-0000-4000-8000-000000000001'
const FIRST = '!first:hs'
const SECOND = '!second:hs'

const server = setupServer(
  ...spaceReadHandlers(TEST_BASE_URL, 404),
  ...roomPageReadHandlers(TEST_BASE_URL),
)
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  cleanup()
  server.resetHandlers()
  vi.unstubAllGlobals()
})
afterAll(() => server.close())

const room = (
  roomId: string,
  name: string,
  extra: Partial<RoomDto> = {},
): RoomDto =>
  ({
    account_id: ACCOUNT,
    account_user_id: '@me:example.org',
    room_id: roomId,
    name,
    last_activity_ts: 0,
    notification_count: 0,
    highlight_count: 0,
    ...extra,
  }) as unknown as RoomDto

/**
 * `/metadata` answers per room: the first is encrypted and invite-only, the
 * second's homeserver confirmed it has no encryption state, and it is public.
 * Every other read is empty. `failSecond` makes the second room's detail reads
 * fail, which is what a room switch while offline looks like.
 */
function handlers(
  options: {
    failSecond?: boolean
    myLevel?: number
    /** Override the whole `users` map — `{}` is the room-v12 creator shape. */
    users?: Record<string, number>
  } = {},
) {
  const base = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId`
  const metadataFor = (roomId: string) =>
    decodeURIComponent(roomId) === FIRST
      ? metadataDto()
      : metadataDto({
          encryption: unknownSnapshot({
            absence_confirmed_at: 1_700_000_000_000,
          }),
          join_rules: snapshot({ join_rule: 'public' }),
        })
  const offline = (roomId: unknown) =>
    options.failSecond === true && decodeURIComponent(String(roomId)) !== FIRST
  const unavailable = () =>
    HttpResponse.json(
      { error: { code: 'unavailable', message: 'offline' } },
      { status: 503 },
    )
  return [
    http.get(`${base}/metadata`, ({ params }) =>
      offline(params.roomId)
        ? unavailable()
        : HttpResponse.json({ data: metadataFor(String(params.roomId)) }),
    ),
    http.get(`${base}/info`, ({ params }) =>
      offline(params.roomId)
        ? unavailable()
        : HttpResponse.json({
            data: { member_counts: { joined: 3, invited: 1, observed_at: 0 } },
          }),
    ),
    http.get(`${base}/homeserver_details`, ({ params }) =>
      offline(params.roomId)
        ? unavailable()
        : HttpResponse.json({ data: homeserverDetailsDto() }),
    ),
    http.get(`${base}/space/children`, () => HttpResponse.json({ data: [] })),
    http.get(`${base}/space/hierarchy`, () =>
      HttpResponse.json({ data: hierarchyPage([]) }),
    ),
    http.get(`${base}/space/parents`, () => HttpResponse.json({ data: [] })),
    http.get(`${base}/upgrade`, () =>
      HttpResponse.json({
        data: { upgraded_from: null, tombstoned_to: null },
      }),
    ),
    http.get(`${base}/members`, () => HttpResponse.json({ data: [] })),
    // The avatar viewer fetches the real bytes through the media proxy.
    http.get(`${TEST_BASE_URL}/v1/media/:account/:server/:id`, () =>
      HttpResponse.arrayBuffer(new ArrayBuffer(8), {
        headers: { 'content-type': 'image/png' },
      }),
    ),
    http.get(`${base}/power_levels`, () =>
      HttpResponse.json({
        data: {
          ...powerLevels(options.myLevel ?? 100),
          ...(options.users === undefined ? {} : { users: options.users }),
        },
      }),
    ),
  ]
}

/** Resolved levels as the server returns them: `state_default` 50 gates edits. */
function powerLevels(myLevel: number) {
  return {
    ban: 50,
    invite: 0,
    kick: 50,
    redact: 50,
    events_default: 0,
    state_default: 50,
    users_default: 0,
    users: { '@me:example.org': myLevel },
  }
}

const NO_PINNED_MESSAGES = { events: [], error: null }

function renderPanel(
  roomId: string,
  extra: Partial<RoomDto> = {},
  roomTitles: ReadonlyMap<string, string> = new Map(),
  services = testServices(),
) {
  const members = createMembersStore(services.api, ACCOUNT, roomId)
  const view = render(
    <ServicesContext.Provider value={services}>
      <LocationProvider>
        <RoomInfoPanel
          pinnedMessages={NO_PINNED_MESSAGES}
          accountId={ACCOUNT}
          roomId={roomId}
          room={room(roomId, roomId === FIRST ? 'First' : 'Second', extra)}
          roomTitles={roomTitles}
          members={members}
          onClose={() => {}}
          onOpenMember={() => {}}
        />
      </LocationProvider>
    </ServicesContext.Provider>,
  )
  const showRoom = (next: string) =>
    view.rerender(
      <ServicesContext.Provider value={services}>
        <LocationProvider>
          <RoomInfoPanel
            pinnedMessages={NO_PINNED_MESSAGES}
            accountId={ACCOUNT}
            roomId={next}
            room={room(next, next === FIRST ? 'First' : 'Second')}
            roomTitles={new Map()}
            members={members}
            onClose={() => {}}
            onOpenMember={() => {}}
          />
        </LocationProvider>
      </ServicesContext.Provider>,
    )
  return { ...view, showRoom, services, members }
}

const detail = (label: string): string => {
  const terms = [...document.querySelectorAll('.detail-list dt')]
  const term = terms.find((node) => node.textContent === label)
  return term?.nextElementSibling?.textContent ?? ''
}

it('keeps Details to name, topic, members and encryption, and the rest under Advanced', async () => {
  server.use(...handlers())
  const { container } = renderPanel(FIRST, { topic: 'Counting fish' })
  const section = container.querySelector(
    'section[aria-labelledby="room-info-details"]',
  ) as HTMLElement
  const labels = (list: Element | null) =>
    [...(list?.querySelectorAll('dt') ?? [])].map((dt) => dt.textContent)
  await waitFor(() =>
    expect(labels(section.querySelector(':scope > dl.detail-list'))).toEqual([
      'Name',
      'Topic',
      'Members',
      'Encryption',
    ]),
  )
  const advanced = section.querySelector(
    ':scope > details.room-info-advanced',
  ) as HTMLDetailsElement
  expect(advanced.open).toBe(false)
  expect(labels(advanced.querySelector('dl.detail-list'))).toEqual(
    expect.arrayContaining([
      'Room ID',
      'Account ID',
      'Your Matrix ID',
      'Canonical alias',
      'Advertised aliases',
      'Aliases on your homeserver',
      'Avatar',
      'Last activity',
      'Last event',
      'Access',
      'History visibility',
      'Guest access',
      'Room type',
      'Room version',
    ]),
  )
})

it('copies a populated detail on click and skips placeholders', async () => {
  const writeText = vi.fn().mockResolvedValue(undefined)
  vi.stubGlobal('navigator', { clipboard: { writeText } })
  server.use(...handlers())
  const { getByRole, findByText, queryByRole } = renderPanel(FIRST)

  fireEvent.click(getByRole('button', { name: 'Copy Room ID' }))
  await waitFor(() => expect(writeText).toHaveBeenCalledWith(FIRST))
  expect(await findByText('Copied', { exact: true })).toBeTruthy()

  fireEvent.click(getByRole('button', { name: 'Copy Name' }))
  await waitFor(() => expect(writeText).toHaveBeenCalledWith('First'))

  expect(queryByRole('button', { name: 'Copy Topic' })).toBeNull()
  expect(queryByRole('button', { name: 'Copy Avatar' })).toBeNull()
})

it('shows only the rendered title, never a stale cached one (ADR 0118)', () => {
  // The title cache holds whatever this browser last saw for the room, for
  // every room. An unnamed group renamed live keeps its old calculated name
  // there until the next refresh, and a "DM name" row would present it as
  // the correspondent's name.
  server.use(...handlers())
  renderPanel(
    FIRST,
    { is_direct: false, display_name: 'Alice, Bob' },
    new Map([[`${ACCOUNT}/${FIRST}`, 'Alice, Bob']]),
  )
  expect(detail('Name')).toBe('First')
  const labels = [...document.querySelectorAll('.detail-list dt')].map(
    (node) => node.textContent,
  )
  expect(labels).not.toContain('DM name')
  expect(document.querySelector('.detail-list')?.textContent).not.toContain(
    'Alice, Bob',
  )
})

it('shows a colored letter in the identity header when the room has no avatar', () => {
  server.use(...handlers())
  const { container } = renderPanel(FIRST)
  const identity = container.querySelector('.room-info-identity')
  const avatar = identity?.querySelector<HTMLElement>('.room-avatar')
  expect(identity?.querySelector('.room-info-identity-name')?.textContent).toBe(
    'First',
  )
  expect(identity?.querySelector('.room-info-identity-topic')).toBeNull()
  expect(avatar?.textContent).toBe('F')
  expect(avatar?.querySelector('img')).toBeNull()
  expect(avatar?.className).toMatch(/\broom-avatar-color-\d\b/)
})

it('shows the room avatar in the identity header', async () => {
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/media/${ACCOUNT}/hs/avatar`,
      () =>
        new HttpResponse('avatar-bytes', {
          headers: { 'content-type': 'image/png' },
        }),
    ),
    ...handlers(),
  )
  const { container } = renderPanel(FIRST, { avatar_url: 'mxc://hs/avatar' })
  await waitFor(() => {
    const img = container.querySelector<HTMLImageElement>(
      '.room-info-identity .room-avatar img',
    )
    expect(img?.src).toMatch(/^blob:/)
  })
  expect(detail('Avatar')).toBe('mxc://hs/avatar')
})

it('shows the topic under the identity name when the room has one', () => {
  server.use(...handlers())
  const { container } = renderPanel(FIRST, { topic: 'Planning the next hike' })
  expect(
    container.querySelector('.room-info-identity-topic')?.textContent,
  ).toBe('Planning the next hike')
})

it('never shows the previous room’s state after a room switch', async () => {
  server.use(...handlers())
  const { showRoom } = renderPanel(FIRST)
  await waitFor(() => expect(detail('Encryption')).toBe('m.megolm.v1.aes-sha2'))

  // The panel is not remounted across room navigation, so a stale slice would
  // survive here — and encryption is exactly the field that must not lie.
  showRoom(SECOND)
  expect(detail('Encryption')).toBe('Loading…')
  await waitFor(() => expect(detail('Encryption')).toBe('Not encrypted'))
  expect(detail('Access')).toBe('public')
})

it('reports a failed room-state read instead of pending forever', async () => {
  server.use(...handlers({ failSecond: true }))
  const { showRoom, findByText, getByRole } = renderPanel(FIRST)
  await waitFor(() => expect(detail('Encryption')).toBe('m.megolm.v1.aes-sha2'))

  showRoom(SECOND)
  await waitFor(() => expect(detail('Encryption')).toBe('Unavailable'))
  // Each failed read is named, with the server's reason, and Retry re-reads.
  expect(await findByText('Could not load room settings: offline')).toBeTruthy()
  expect(await findByText('Could not load member counts: offline')).toBeTruthy()
  expect(
    await findByText(
      'Could not load homeserver aliases and directory visibility: offline',
    ),
  ).toBeTruthy()
  server.use(...handlers())
  fireEvent.click(getByRole('button', { name: 'Retry' }))
  await waitFor(() => expect(detail('Encryption')).toBe('Not encrypted'))
  await waitFor(() =>
    expect(document.querySelector('.room-info-details-error')).toBeNull(),
  )
})

it('loads fresh member counts when opening over the timeline and retries a failed read', async () => {
  const services = testServices()
  const warning = {
    user_id: '@alice:hs',
    kind: 'pin_violation',
    fingerprint: 'a'.repeat(64),
  }
  let joined = 9
  let response: Promise<Response> | undefined
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/info`,
      () =>
        response ??
        HttpResponse.json({
          data: {
            member_counts: { joined, invited: 0, observed_at: 0 },
            identity_changes: [warning],
          },
        }),
    ),
    ...handlers(),
  )
  services.roomDetails.watchInfo({
    accountId: ACCOUNT,
    roomId: FIRST,
    joined: true,
  })
  await waitFor(() =>
    expect(services.roomDetails.state.value.identityChanges).toEqual([warning]),
  )

  let failRead: (response: Response) => void
  response = new Promise<Response>((resolve) => {
    failRead = resolve
  })
  const { getByRole, findByText } = renderPanel(FIRST, {}, new Map(), services)
  expect(detail('Members')).toBe('Loading…')
  expect(services.roomDetails.state.value.identityChanges).toEqual([warning])
  expect(await findByText(/Full member list available/)).toBeTruthy()

  failRead!(
    HttpResponse.json(
      { error: { code: 'unavailable', message: 'offline' } },
      { status: 503 },
    ),
  )
  expect(await findByText('Could not load member counts: offline')).toBeTruthy()
  expect(detail('Members')).toBe('Unavailable')
  expect(services.roomDetails.state.value.identityChanges).toEqual([warning])
  expect(await findByText(/Full member list available/)).toBeTruthy()

  response = undefined
  joined = 4
  fireEvent.click(getByRole('button', { name: 'Retry' }))
  await waitFor(() => expect(detail('Members')).toBe('4 joined · 0 invited'))
  expect(await findByText(/Full member list available/)).toBeTruthy()
})

it('confirms before joining a relationship link, and reports a failed join', async () => {
  const base = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId`
  let joins = 0
  server.use(
    http.get(`${base}/space/hierarchy`, () =>
      HttpResponse.json({
        data: hierarchyPage([hierarchyChild('!child:hs', { name: 'General' })]),
      }),
    ),
    http.get(`${base}/discovery`, () =>
      HttpResponse.json({
        data: roomDiscovery('!child:hs', { discovered: null }),
      }),
    ),
    http.post(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`, () => {
      joins += 1
      return HttpResponse.json(
        { error: { code: 'forbidden', message: 'no invite' } },
        { status: 403 },
      )
    }),
    ...handlers(),
  )
  const { findByRole, getByRole, findByText } = renderPanel(FIRST, {
    room_type: 'm.space',
  })

  // The label reads like navigation, but the room is not joined: opening it is
  // a membership change and must be confirmed.
  ;(await findByRole('button', { name: 'Child: General' })).click()
  expect(await findByText('Join this room?')).toBeTruthy()
  getByRole('button', { name: 'Cancel' }).click()
  expect(joins).toBe(0)
  ;(await findByRole('button', { name: 'Child: General' })).click()
  ;(await findByRole('button', { name: 'Join and open' })).click()

  await waitFor(() => expect(joins).toBe(1))
  expect(await findByText(/Could not join Child: General/)).toBeTruthy()
})

it('surfaces relationship errors rather than a permanent loading line', async () => {
  const base = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId`
  server.use(
    // Every relationship read fails, as when the server is unreachable. These
    // come first: msw resolves with the first matching handler.
    http.get(`${base}/space/hierarchy`, () =>
      HttpResponse.json(
        { error: { code: 'unavailable', message: 'offline' } },
        { status: 503 },
      ),
    ),
    http.get(`${base}/space/parents`, () =>
      HttpResponse.json(
        { error: { code: 'unavailable', message: 'offline' } },
        { status: 503 },
      ),
    ),
    http.get(`${base}/upgrade`, () =>
      HttpResponse.json(
        { error: { code: 'unavailable', message: 'offline' } },
        { status: 503 },
      ),
    ),
    ...handlers(),
  )
  const { queryAllByText, queryByText, findByText } = renderPanel(FIRST, {
    room_type: 'm.space',
  })

  // One per failed read: parents and upgrade, and the space's children.
  await waitFor(() =>
    expect(queryAllByText('Could not load this section.').length).toBe(2),
  )
  expect(
    await findByText('Could not load rooms in this space: offline'),
  ).toBeTruthy()
  expect(queryByText('Loading room relationships…')).toBeNull()
})

/** The rows under "Spaces and upgrades", as button label plus notes. */
function childRows(): string[] {
  return [...document.querySelectorAll('.room-state-child')].map((row) =>
    [...row.querySelectorAll('button, span')]
      .map((part) => part.textContent ?? '')
      .join(' | '),
  )
}

function countLine(): string | null {
  return (
    document.querySelector('.room-state-children-count')?.textContent ?? null
  )
}

it('names space children by ADR 0128 precedence, never merging sources', async () => {
  const base = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId`
  const requests: URL[] = []
  server.use(
    http.get(`${base}/space/hierarchy`, ({ request }) => {
      requests.push(new URL(request.url))
      return HttpResponse.json({
        data: hierarchyPage(
          [
            // Joined: synced fields, even with a summary on hand.
            hierarchyChild('!joined:hs', {
              joined: true,
              name: 'Synced name',
              discovered: discoveredRoom({ name: 'Directory name' }),
            }),
            // Unjoined with an available summary: the summary, even its
            // missing name, which falls to the room ID rather than the
            // synced name.
            hierarchyChild('!found:hs', {
              name: 'Stale synced',
              discovered: discoveredRoom({ name: null, topic: 'Fish' }),
            }),
            // A denial is not a summary: synced fields.
            hierarchyChild('!hidden:hs', {
              name: 'Left long ago',
              discovered: discoveredRoom({ status: 'not_returned' }),
            }),
            // Nothing at all: the room ID.
            hierarchyChild('!bare:hs'),
          ],
          { total_children: 9, next_cursor: 'c1' },
        ),
      })
    }),
    ...handlers(),
  )
  renderPanel(FIRST, { room_type: 'm.space' })
  await waitFor(() => expect(childRows()).toHaveLength(4))
  expect(childRows()).toEqual([
    'Child: Synced name | Joined',
    expect.stringMatching(
      /^Child: !found:hs \| Fish \| Not joined · From space directory · updated \S+$/,
    ),
    'Child: Left long ago | Not joined · Not in space directory',
    'Child: !bare:hs | Not joined · Not looked up',
  ])
  expect(countLine()).toBe('Showing 4 of 9')
  // Opening a joined space's information is the user asking (decision 7).
  expect(requests[0].searchParams.get('enrich')).toBe('true')
  expect(requests[0].searchParams.get('limit')).toBe('50')
})

it.each([
  [
    { state: 'running' as const, rooms_cached: 12 },
    'Looking up rooms… (12 found)',
  ],
  [
    { support: 'unsupported' as const, outcome: 'failed' as const },
    "Your homeserver can't list this space's rooms",
  ],
  [
    { outcome: 'failed' as const, failure: 'forbidden' as const },
    "Your homeserver didn't allow listing this space's rooms",
  ],
  [
    { outcome: 'truncated' as const },
    'The space directory listed only part of this space',
  ],
])('shows the crawl progress row for %o', async (discovery, line) => {
  const base = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId`
  server.use(
    http.get(`${base}/space/hierarchy`, () =>
      HttpResponse.json({
        data: hierarchyPage([hierarchyChild('!a:hs')], {
          discovery: spaceDiscovery(discovery),
        }),
      }),
    ),
    ...handlers(),
  )
  renderPanel(FIRST, { room_type: 'm.space' })
  await waitFor(() => expect(countLine()).toBe(`Showing 1 of 1 · ${line}`))
})

it('pages a space with Load more, without enrich', async () => {
  const base = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId`
  const requests: URL[] = []
  server.use(
    http.get(`${base}/space/hierarchy`, ({ request }) => {
      const url = new URL(request.url)
      requests.push(url)
      const cursor = url.searchParams.get('cursor')
      return HttpResponse.json({
        data:
          cursor === null
            ? hierarchyPage([hierarchyChild('!a:hs')], {
                total_children: 2,
                next_cursor: 'c1',
              })
            : // A link whose order moved mid-walk repeats a row.
              hierarchyPage(
                [hierarchyChild('!a:hs'), hierarchyChild('!b:hs')],
                {
                  total_children: 2,
                },
              ),
      })
    }),
    ...handlers(),
  )
  const { findByRole, queryByRole } = renderPanel(FIRST, {
    room_type: 'm.space',
  })
  fireEvent.click(await findByRole('button', { name: 'Load more' }))
  await waitFor(() => expect(countLine()).toBe('Showing 2 of 2'))
  expect(childRows()).toHaveLength(2)
  expect(queryByRole('button', { name: 'Load more' })).toBeNull()
  expect(requests).toHaveLength(2)
  expect(requests[1].searchParams.get('cursor')).toBe('c1')
  expect(requests[1].searchParams.has('enrich')).toBe(false)
})

it('never reads a hierarchy for a room that is not a space', async () => {
  const base = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId`
  let reads = 0
  server.use(
    http.get(`${base}/space/hierarchy`, () => {
      reads += 1
      return HttpResponse.json({ data: hierarchyPage([]) })
    }),
    ...handlers(),
  )
  const { findByText } = renderPanel(FIRST)
  expect(await findByText('No related spaces or upgrade links.')).toBeTruthy()
  expect(reads).toBe(0)
  expect(countLine()).toBeNull()
})

it('previews an unjoined child from its summary, then from /discovery', async () => {
  const base = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId`
  let discoveryReads = 0
  let release: () => void = () => {}
  const held = new Promise<void>((resolve) => (release = resolve))
  server.use(
    http.get(`${base}/space/hierarchy`, () =>
      HttpResponse.json({
        data: hierarchyPage([
          hierarchyChild('!salmon:hs', {
            discovered: discoveredRoom({ name: 'Salmon count', topic: 'Old' }),
          }),
        ]),
      }),
    ),
    http.get(`${base}/discovery`, async ({ params }) => {
      discoveryReads += 1
      expect(decodeURIComponent(String(params.roomId))).toBe('!salmon:hs')
      await held
      return HttpResponse.json({
        data: roomDiscovery('!salmon:hs', {
          discovered: discoveredRoom({
            source: 'summary',
            topic: 'Counting fish',
            encryption: null,
            withheld: ['canonical_alias'],
          }),
        }),
      })
    }),
    ...handlers(),
  )
  const { findByRole, findByText, getByRole, queryByRole } = renderPanel(
    FIRST,
    { room_type: 'm.space' },
  )
  fireEvent.click(await findByRole('button', { name: 'Child: Salmon count' }))
  // The row's summary seeds the preview while `/discovery` is in flight.
  const preview = await findByRole('region', { name: 'Room preview' })
  expect(preview.textContent).toContain('Old')
  release()
  expect(await findByText('Counting fish')).toBeTruthy()
  const rows = [...preview.querySelectorAll('dt')].map((dt) => [
    dt.textContent,
    dt.nextElementSibling?.textContent,
  ])
  expect(rows).toContainEqual(['Encryption', 'Unknown'])
  expect(rows).toContainEqual(['Members', '4 joined'])
  // A withheld field is left out, not shown as empty.
  expect(rows.map(([label]) => label)).not.toContain('Canonical alias')
  expect(discoveryReads).toBe(1)
  getByRole('button', { name: 'Cancel' }).click()
  await waitFor(() =>
    expect(queryByRole('region', { name: 'Room preview' })).toBeNull(),
  )
})

/**
 * jsdom never loads resources, so a real `Image` fires neither `load` nor
 * `error` and the decode check would hang forever. Stub it to settle the way
 * a browser would for these bytes. The genuine decode is covered by the
 * Playwright lane, where a real engine reads a real corrupt file.
 */
function stubImageDecoding(readable: boolean): void {
  vi.stubGlobal(
    'Image',
    class {
      naturalWidth = readable ? 8 : 0
      naturalHeight = readable ? 8 : 0
      onload: (() => void) | null = null
      onerror: (() => void) | null = null
      set src(_value: string) {
        queueMicrotask(() => {
          if (readable) this.onload?.()
          else this.onerror?.()
        })
      }
    },
  )
}

/**
 * Dispatch the `change` a browser fires when a file is picked.
 *
 * Not `fireEvent.change`: `@testing-library/preact` re-maps that to React's
 * `onChange` semantics (an `input` event), and a file input never fires
 * `input` — so the handler under test would simply never run and the
 * assertion would pass or fail for the wrong reason. `fireEvent(el, event)`
 * dispatches the real event while keeping the `act()` wrapper.
 */
function pickFile(input: HTMLInputElement): void {
  fireEvent(input, new Event('change', { bubbles: true }))
}

/**
 * Open the editor. Edit stays disabled until the power-levels read lands, and
 * a click on a disabled button is silently a no-op — so wait for the gate to
 * actually open rather than clicking into the void.
 */
async function openEditor(view: {
  findByRole: RenderResult['findByRole']
  findByLabelText: RenderResult['findByLabelText']
}) {
  const button = await view.findByRole('button', { name: 'Edit' })
  await waitFor(() => expect(button.hasAttribute('disabled')).toBe(false))
  fireEvent.click(button)
  await view.findByLabelText('Name')
  return button
}

it('cautions below state_default but still allows editing', async () => {
  server.use(...handlers({ myLevel: 100 }))
  const admin = renderPanel(FIRST)
  const enabled = await admin.findByRole('button', { name: 'Edit' })
  await waitFor(() => expect(enabled.hasAttribute('disabled')).toBe(false))
  cleanup()

  server.resetHandlers()
  server.use(...handlers({ myLevel: 10 }))
  const member = renderPanel(FIRST)
  const cautioned = await member.findByRole('button', { name: 'Edit' })
  await waitFor(() =>
    expect(document.body.textContent).toContain('appears as 10'),
  )
  // Cautioned, not blocked: the thresholds cannot see a room-version-12
  // creator, who holds infinite power yet never appears in `users`.
  expect(cautioned.hasAttribute('disabled')).toBe(false)
  expect(document.body.textContent).toContain('homeserver decides')
})

it('lets a room-version-12 creator edit despite reading as level 0', async () => {
  // From room v12 a creator's power is infinite and they cannot be listed in
  // `users` at all, so `users` is empty and the thresholds resolve them to
  // `users_default`. Blocking on that locked a room's own owner out.
  server.use(...handlers({ users: {} }))
  const view = renderPanel(FIRST)
  const edit = await view.findByRole('button', { name: 'Edit' })
  // Wait for the levels to actually land: before they do, nothing is gated
  // on them and this would pass without proving anything.
  await waitFor(() =>
    expect(document.body.textContent).toContain('appears as 0'),
  )
  expect(edit.hasAttribute('disabled')).toBe(false)
  fireEvent.click(edit)
  expect(await view.findByLabelText('Name')).toBeTruthy()
})

it('writes only the fields that actually changed', async () => {
  const calls: string[] = []
  const bodies: Record<string, unknown> = {}
  server.use(
    ...handlers(),
    http.put(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/name`,
      async ({ request }) => {
        // Record the body *before* announcing the call: a waiter on `calls`
        // would otherwise be free to run while this is still awaiting.
        bodies.name = await request.json()
        calls.push('name')
        return HttpResponse.json({ data: {} })
      },
    ),
    http.put(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/topic`,
      () => {
        calls.push('topic')
        return HttpResponse.json({ data: {} })
      },
    ),
  )
  const view = renderPanel(FIRST)
  const { getByRole, getByLabelText } = view
  await openEditor(view)

  fireEvent.input(getByLabelText('Name'), { target: { value: 'Renamed' } })
  fireEvent.click(getByRole('button', { name: 'Save' }))

  await waitFor(() => expect(calls).toEqual(['name']))
  expect(bodies.name).toEqual({ name: 'Renamed' })
  // The untouched topic must not be rewritten — an empty topic PUT would
  // clear a topic the user never touched.
  expect(calls).not.toContain('topic')
})

it('reports a forbidden save instead of claiming success', async () => {
  server.use(
    ...handlers(),
    http.put(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/name`, () =>
      HttpResponse.json(
        { error: { code: 'forbidden', message: 'nope' } },
        { status: 403 },
      ),
    ),
  )
  const view = renderPanel(FIRST)
  const { findByRole, getByRole, getByLabelText } = view
  await openEditor(view)
  fireEvent.input(getByLabelText('Name'), { target: { value: 'Renamed' } })
  fireEvent.click(getByRole('button', { name: 'Save' }))

  const alert = await findByRole('alert')
  expect(alert.textContent).toContain('Could not save')
  expect(alert.textContent).toContain('not allowed')
  // Still editing: the user keeps their typing rather than losing it.
  expect(getByLabelText('Name')).toBeTruthy()
})

it('refuses a non-image avatar without sending anything', async () => {
  server.use(...handlers())
  const view = renderPanel(FIRST)
  const { findByRole, getByRole, container } = view
  await openEditor(view)

  const picker = container.querySelector<HTMLInputElement>('input[type="file"]')
  expect(picker).toBeTruthy()
  const file = new File(['not an image'], 'a.txt', { type: 'text/plain' })
  Object.defineProperty(picker, 'files', { value: [file] })
  pickFile(picker as HTMLInputElement)

  // No upload handler is registered; msw would error on a request, and the
  // message must name the actual reason rather than a generic failure.
  const alert = await findByRole('alert')
  expect(alert.textContent).toContain('must be an image')
  expect(getByRole('button', { name: 'Save' }).hasAttribute('disabled')).toBe(
    true,
  )
})

it('confirms before discarding unsaved changes on close', async () => {
  const onClose = vi.fn()
  server.use(...handlers())
  const services = testServices()
  const members = createMembersStore(services.api, ACCOUNT, FIRST)
  const { findByRole, findByLabelText, getByRole } = render(
    <ServicesContext.Provider value={services}>
      <LocationProvider>
        <RoomInfoPanel
          pinnedMessages={NO_PINNED_MESSAGES}
          accountId={ACCOUNT}
          roomId={FIRST}
          room={room(FIRST, 'First')}
          roomTitles={new Map()}
          members={members}
          onClose={onClose}
          onOpenMember={() => {}}
        />
      </LocationProvider>
    </ServicesContext.Provider>,
  )
  const edit = await findByRole('button', { name: 'Edit' })
  await waitFor(() => expect(edit.hasAttribute('disabled')).toBe(false))
  fireEvent.click(edit)
  fireEvent.input(await findByLabelText('Name'), {
    target: { value: 'Renamed' },
  })

  fireEvent.click(getByRole('button', { name: 'Close' }))
  expect(onClose).not.toHaveBeenCalled()
  await findByRole('dialog', { name: 'Discard unsaved room settings' })

  fireEvent.click(getByRole('button', { name: 'Discard changes' }))
  expect(onClose).toHaveBeenCalled()
})

it('asks before Android’s Back button drops an unsaved edit (#1590)', async () => {
  const back = fakeBackButton()
  server.use(...handlers())
  const view = renderPanel(FIRST)
  const edit = await view.findByRole('button', { name: 'Edit' })
  await waitFor(() => expect(edit.hasAttribute('disabled')).toBe(false))
  fireEvent.click(edit)
  fireEvent.input(await view.findByLabelText('Name'), {
    target: { value: 'Renamed' },
  })
  await waitFor(() => expect(back.listening()).toBe(true))

  back.press()

  await view.findByRole('dialog', { name: 'Discard unsaved room settings' })
})

it('drops edit state when the panel moves to another room', async () => {
  server.use(...handlers())
  const view = renderPanel(FIRST)
  const { getByLabelText, queryByLabelText, showRoom } = view
  await openEditor(view)
  fireEvent.input(getByLabelText('Name'), { target: { value: 'Renamed' } })

  showRoom(SECOND)
  // Without the room-keyed edit state this would still be open, holding a
  // rename typed for the previous room and ready to save it onto this one.
  await waitFor(() => expect(queryByLabelText('Name')).toBeNull())
})

it('refuses a file that is named like an image but does not decode', async () => {
  // `file.type` comes from the extension, so this arrives as a valid
  // `image/jpeg` and clears every cheap check — the server accepts these too.
  stubImageDecoding(false)
  server.use(...handlers())
  const view = renderPanel(FIRST)
  const { findByRole, getByRole, container } = view
  await openEditor(view)

  const picker = container.querySelector<HTMLInputElement>('input[type="file"]')
  const file = new File(['definitely not a jpeg'], 'holiday.jpg', {
    type: 'image/jpeg',
  })
  Object.defineProperty(picker, 'files', { value: [file] })
  pickFile(picker as HTMLInputElement)

  const alert = await findByRole('alert')
  expect(alert.textContent).toContain('holiday.jpg')
  expect(alert.textContent).toContain('could not be read')
  // Nothing staged, so there is nothing to save and no request was made.
  expect(getByRole('button', { name: 'Save' }).hasAttribute('disabled')).toBe(
    true,
  )
})

it('accepts a file whose bytes do decode', async () => {
  stubImageDecoding(true)
  server.use(...handlers())
  const view = renderPanel(FIRST)
  const { getByRole, container, queryByRole } = view
  await openEditor(view)

  const picker = container.querySelector<HTMLInputElement>('input[type="file"]')
  const file = new File(['real bytes'], 'holiday.jpg', { type: 'image/jpeg' })
  Object.defineProperty(picker, 'files', { value: [file] })
  pickFile(picker as HTMLInputElement)

  await waitFor(() =>
    expect(getByRole('button', { name: 'Save' }).hasAttribute('disabled')).toBe(
      false,
    ),
  )
  expect(queryByRole('alert')).toBeNull()
})

/** A drop carrying `files`, as a browser delivers it. */
function dropFiles(target: Element, files: File[]): void {
  const event = new Event('drop', { bubbles: true }) as DragEvent
  Object.defineProperty(event, 'dataTransfer', {
    value: { files, types: ['Files'] },
  })
  fireEvent(target, event)
}

/**
 * A paste carrying `files`, as a browser delivers a copied image. Returns the
 * event so a test can read `defaultPrevented` — the only observable signal
 * for whether the handler consumed the paste or let it fall through to the
 * focused field.
 */
function pasteFiles(target: Element, files: File[]): ClipboardEvent {
  const event = new Event('paste', {
    bubbles: true,
    cancelable: true,
  }) as ClipboardEvent
  Object.defineProperty(event, 'clipboardData', {
    value: { files, items: [] },
  })
  fireEvent(target, event)
  return event
}

it('accepts an avatar dropped onto the form', async () => {
  stubImageDecoding(true)
  server.use(...handlers())
  const view = renderPanel(FIRST)
  const { getByRole, container } = view
  await openEditor(view)

  const form = container.querySelector('.room-settings-form')
  dropFiles(form as Element, [
    new File(['bytes'], 'a.png', { type: 'image/png' }),
  ])

  await waitFor(() =>
    expect(getByRole('button', { name: 'Save' }).hasAttribute('disabled')).toBe(
      false,
    ),
  )
})

it('runs a dropped file through the same checks as the picker', async () => {
  // The point of routing every source through one entry point: a drop must
  // not be a way to skip the decode the picker does.
  stubImageDecoding(false)
  server.use(...handlers())
  const view = renderPanel(FIRST)
  const { findByRole, getByRole, container } = view
  await openEditor(view)

  const form = container.querySelector('.room-settings-form')
  dropFiles(form as Element, [
    new File(['nope'], 'holiday.jpg', { type: 'image/jpeg' }),
  ])

  const alert = await findByRole('alert')
  expect(alert.textContent).toContain('could not be read')
  expect(getByRole('button', { name: 'Save' }).hasAttribute('disabled')).toBe(
    true,
  )
})

it('accepts a pasted image but leaves a text paste alone', async () => {
  stubImageDecoding(true)
  server.use(...handlers())
  const view = renderPanel(FIRST)
  const { getByRole, getByLabelText, container } = view
  await openEditor(view)

  const form = container.querySelector('.room-settings-form') as Element

  // A text paste carries no image: it must fall through to the field the user
  // is typing in rather than being swallowed by the avatar handler. Leaving
  // the event uncancelled is exactly what "falls through" means here.
  const textPaste = pasteFiles(form, [])
  expect(textPaste.defaultPrevented).toBe(false)
  fireEvent.input(getByLabelText('Name'), { target: { value: 'Typed' } })
  expect((getByLabelText('Name') as HTMLInputElement).value).toBe('Typed')

  const imagePaste = pasteFiles(form, [
    new File(['bytes'], 'shot.png', { type: 'image/png' }),
  ])
  expect(imagePaste.defaultPrevented).toBe(true)
  await waitFor(() =>
    expect(getByRole('button', { name: 'Save' }).hasAttribute('disabled')).toBe(
      false,
    ),
  )
})

it('opens the avatar at full size, and only when there is one', async () => {
  server.use(...handlers())
  // No avatar: the fallback is a coloured letter, so there is nothing to open.
  const plain = renderPanel(FIRST)
  await plain.findByRole('button', { name: 'Edit' })
  expect(
    plain.queryByRole('button', { name: /View the .* avatar at full size/ }),
  ).toBeNull()
  cleanup()

  server.resetHandlers()
  server.use(...handlers())
  const withAvatar = renderPanel(FIRST, { avatar_url: 'mxc://hs/pic' })
  const open = await withAvatar.findByRole('button', {
    name: /View the .* avatar at full size/,
  })
  fireEvent.click(open)
  expect(
    await withAvatar.findByRole('dialog', { name: /First avatar/ }),
  ).toBeTruthy()
})

it('routes a replace from the viewer through the form, not straight to a write', async () => {
  stubImageDecoding(true)
  server.use(...handlers())
  const view = renderPanel(FIRST, { avatar_url: 'mxc://hs/pic' })
  // The replace control is gated on the power-levels read, so wait for the
  // gate to resolve before opening the viewer rather than racing it.
  const edit = await view.findByRole('button', { name: 'Edit' })
  await waitFor(() => expect(edit.hasAttribute('disabled')).toBe(false))
  const open = view.getByRole('button', {
    name: /View the .* avatar at full size/,
  })
  fireEvent.click(open)
  await view.findByRole('dialog', { name: /First avatar/ })

  const picker = document.querySelector<HTMLInputElement>(
    '.room-info-avatar-replace input[type="file"]',
  )
  expect(picker).toBeTruthy()
  Object.defineProperty(picker, 'files', {
    value: [new File(['bytes'], 'new.png', { type: 'image/png' })],
  })
  pickFile(picker as HTMLInputElement)

  // The viewer closes and the edit form opens with the image staged — no
  // request has gone out, and Save is what commits it. No PUT handler is
  // registered here, so an immediate write would fail loudly.
  await waitFor(() =>
    expect(
      view.getByRole('button', { name: 'Save' }).hasAttribute('disabled'),
    ).toBe(false),
  )
  expect(view.getByLabelText('Name')).toBeTruthy()
})

it('still offers the viewer replace control below the threshold', async () => {
  // Same reasoning as the Edit button: a room-version-12 creator reads as
  // level 0 here, and hiding the control would strand them.
  server.use(...handlers({ myLevel: 10 }))
  const view = renderPanel(FIRST, { avatar_url: 'mxc://hs/pic' })
  await waitFor(() =>
    expect(document.body.textContent).toContain('appears as 10'),
  )
  fireEvent.click(
    view.getByRole('button', { name: /View the .* avatar at full size/ }),
  )
  await view.findByRole('dialog', { name: /First avatar/ })

  expect(document.querySelector('.room-info-avatar-replace')).toBeTruthy()
})

it('does not write back a field someone else changed while the editor was open', async () => {
  const puts: string[] = []
  server.use(
    ...handlers(),
    http.put(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/name`,
      () => {
        puts.push('name')
        return HttpResponse.json({ data: {} })
      },
    ),
    http.put(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/topic`,
      () => {
        puts.push('topic')
        return HttpResponse.json({ data: {} })
      },
    ),
  )
  const services = testServices()
  const members = createMembersStore(services.api, ACCOUNT, FIRST)
  const render1 = (name: string) => (
    <ServicesContext.Provider value={services}>
      <LocationProvider>
        <RoomInfoPanel
          pinnedMessages={NO_PINNED_MESSAGES}
          accountId={ACCOUNT}
          roomId={FIRST}
          room={room(FIRST, name)}
          roomTitles={new Map()}
          members={members}
          onClose={() => {}}
          onOpenMember={() => {}}
        />
      </LocationProvider>
    </ServicesContext.Provider>
  )
  const view = render(render1('First'))
  const edit = await view.findByRole('button', { name: 'Edit' })
  await waitFor(() => expect(edit.hasAttribute('disabled')).toBe(false))
  fireEvent.click(edit)
  await view.findByLabelText('Name')

  // Another client renames the room while this editor is open; the live patch
  // flows in through the `room` prop.
  view.rerender(render1('Renamed Elsewhere'))

  // The user edits only the topic and saves.
  fireEvent.input(view.getByLabelText('Topic'), {
    target: { value: 'my topic' },
  })
  fireEvent.click(view.getByRole('button', { name: 'Save' }))

  await waitFor(() => expect(puts).toContain('topic'))
  // Measured against the live prop, the untouched name field would look dirty
  // and Save would write the pre-rename value back, reverting the other
  // client's change.
  expect(puts).not.toContain('name')
})

it('stops offering to discard once the save is in flight', async () => {
  const onClose = vi.fn()
  let releaseName: (() => void) | undefined
  const held = new Promise<void>((resolve) => {
    releaseName = resolve
  })
  server.use(
    ...handlers(),
    http.put(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/name`,
      async () => {
        await held
        return HttpResponse.json({ data: {} })
      },
    ),
  )
  const services = testServices()
  const members = createMembersStore(services.api, ACCOUNT, FIRST)
  const view = render(
    <ServicesContext.Provider value={services}>
      <LocationProvider>
        <RoomInfoPanel
          pinnedMessages={NO_PINNED_MESSAGES}
          accountId={ACCOUNT}
          roomId={FIRST}
          room={room(FIRST, 'First')}
          roomTitles={new Map()}
          members={members}
          onClose={onClose}
          onOpenMember={() => {}}
        />
      </LocationProvider>
    </ServicesContext.Provider>,
  )
  const edit = await view.findByRole('button', { name: 'Edit' })
  await waitFor(() => expect(edit.hasAttribute('disabled')).toBe(false))
  fireEvent.click(edit)
  fireEvent.input(await view.findByLabelText('Name'), {
    target: { value: 'Renamed' },
  })
  fireEvent.click(view.getByRole('button', { name: 'Save' }))

  // The requests are out: the changes are not unsaved, so a discard prompt
  // would be describing something that has already happened, and closing
  // does not cancel them.
  fireEvent.click(view.getByRole('button', { name: 'Close' }))
  expect(
    view.queryByRole('dialog', { name: 'Discard unsaved room settings' }),
  ).toBeNull()
  expect(onClose).toHaveBeenCalled()

  releaseName?.()
})

it('does not treat a DM peer picture as the room avatar', async () => {
  stubImageDecoding(true)
  const DM = '!dm:hs'
  server.use(
    // Registered before the shared factory: msw takes the first match, and
    // `handlers()` answers `/members` with an empty list.
    // A direct room with no avatar: the store resolves the peer's avatar
    // from members, which is what `dmAvatar` reads.
    http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
      HttpResponse.json({
        data: [
          {
            account_id: ACCOUNT,
            account_user_id: '@me:example.org',
            room_id: DM,
            last_activity_ts: 1,
            notification_count: 0,
            highlight_count: 0,
            is_direct: true,
          },
        ],
      }),
    ),
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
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
              avatar_url: 'mxc://hs/bob',
            },
          ],
        }),
    ),
    http.get(`${TEST_BASE_URL}/v1/media/:account/:server/:id`, () =>
      HttpResponse.arrayBuffer(new ArrayBuffer(8), {
        headers: { 'content-type': 'image/png' },
      }),
    ),
    ...handlers(),
  )
  const services = testServices()
  await services.rooms.refresh()
  const members = createMembersStore(services.api, ACCOUNT, DM)
  const view = render(
    <ServicesContext.Provider value={services}>
      <LocationProvider>
        <RoomInfoPanel
          pinnedMessages={NO_PINNED_MESSAGES}
          accountId={ACCOUNT}
          roomId={DM}
          room={services.rooms.rooms.value[0]}
          roomTitles={services.rooms.titles.value}
          members={members}
          onClose={() => {}}
          onOpenMember={() => {}}
        />
      </LocationProvider>
    </ServicesContext.Provider>,
  )

  // The panel asks for the peer's picture itself, since its row may be
  // scrolled out of the list, and shows it as the room list does.
  await waitFor(() =>
    expect(services.rooms.dmAvatar(`${ACCOUNT}/${DM}`)).toBe('mxc://hs/bob'),
  )
  await waitFor(() =>
    expect(
      view.container.querySelector('.room-info-identity .room-avatar'),
    ).toBeTruthy(),
  )
  const edit = await view.findByRole('button', { name: 'Edit' })
  await waitFor(() => expect(edit.hasAttribute('disabled')).toBe(false))
  fireEvent.click(edit)
  await view.findByLabelText('Name')

  // But the room itself has no `m.room.avatar`, so there is nothing to
  // remove: a DELETE would clear an already-absent avatar and leave the
  // peer's picture on screen, looking like the button did nothing.
  expect(
    view
      .getByRole('button', { name: 'Remove avatar' })
      .hasAttribute('disabled'),
  ).toBe(true)
  // And the editor says why the picture it was showing is not in the form.
  expect(view.container.textContent).toContain('other member')
})

/** Render the panel with a controllable room, for navigation-style rerenders. */
function renderSwitchable(onClose = () => {}) {
  const services = testServices()
  const members = createMembersStore(services.api, ACCOUNT, FIRST)
  const tree = (roomId: string, name: string) => (
    <ServicesContext.Provider value={services}>
      <LocationProvider>
        <RoomInfoPanel
          pinnedMessages={NO_PINNED_MESSAGES}
          accountId={ACCOUNT}
          roomId={roomId}
          room={room(roomId, name)}
          roomTitles={new Map()}
          members={members}
          onClose={onClose}
          onOpenMember={() => {}}
        />
      </LocationProvider>
    </ServicesContext.Provider>
  )
  const view = render(tree(FIRST, 'First'))
  return {
    ...view,
    show: (id: string, n: string) => view.rerender(tree(id, n)),
  }
}

it('confirms before opening member information discards an unsaved edit', async () => {
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members/page`,
      () =>
        HttpResponse.json({
          data: memberPage([
            {
              user_id: '@bob:example.org',
              membership: 'join',
              display_name: 'Bob',
            },
          ]),
        }),
    ),
    ...handlers(),
  )
  const services = testServices()
  const members = createMembersStore(services.api, ACCOUNT, FIRST)
  const onOpenMember = vi.fn()
  const view = render(
    <ServicesContext.Provider value={services}>
      <LocationProvider>
        <RoomInfoPanel
          pinnedMessages={NO_PINNED_MESSAGES}
          accountId={ACCOUNT}
          roomId={FIRST}
          room={room(FIRST, 'First')}
          roomTitles={new Map()}
          members={members}
          onClose={() => {}}
          onOpenMember={onOpenMember}
        />
      </LocationProvider>
    </ServicesContext.Provider>,
  )
  const member = await view.findByRole('button', {
    name: 'View information for Bob (@bob:example.org)',
  })

  await openEditor(view)
  fireEvent.input(view.getByLabelText('Name'), { target: { value: 'Renamed' } })
  fireEvent.click(member, { detail: 1 })

  const dialog = await view.findByRole('dialog', {
    name: 'Discard unsaved room settings',
  })
  expect(onOpenMember).not.toHaveBeenCalled()
  fireEvent.click(
    within(dialog).getByRole('button', { name: 'Discard changes' }),
  )
  expect(onOpenMember).toHaveBeenCalledWith(
    expect.objectContaining({ user_id: '@bob:example.org' }),
    false,
  )
})

it('confirms before opening a related room discards an unsaved edit', async () => {
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/space/parents`,
      () =>
        HttpResponse.json({
          data: [
            {
              room_id: '!parent:hs',
              room_type: 'm.space',
              name: 'Parent Space',
              canonical: false,
              via: [],
            },
          ],
        }),
    ),
    ...handlers(),
  )
  const view = renderPanel(FIRST)
  await openEditor(view)
  fireEvent.input(view.getByLabelText('Name'), { target: { value: 'Renamed' } })

  fireEvent.click(
    await view.findByRole('button', { name: /Parent: Parent Space/ }),
  )
  await view.findByRole('dialog', { name: 'Discard unsaved room settings' })

  // Confirming resumes what it interrupted rather than merely closing.
  fireEvent.click(view.getByRole('button', { name: 'Discard changes' }))
  await waitFor(() => expect(view.queryByLabelText('Name')).toBeNull())
})

it('finishes a save cleanly even when its form is gone', async () => {
  let release: (() => void) | undefined
  const held = new Promise<void>((resolve) => {
    release = resolve
  })
  let refreshes = 0
  const onClose = vi.fn()
  server.use(
    http.put(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/name`,
      async () => {
        await held
        return HttpResponse.json({ data: {} })
      },
    ),
    http.get(`${TEST_BASE_URL}/v1/rooms`, () => {
      refreshes += 1
      return HttpResponse.json({ data: [] })
    }),
    ...handlers(),
  )
  const view = renderSwitchable(onClose)
  fireEvent.click(await view.findByRole('button', { name: 'Edit' }))
  fireEvent.input(await view.findByLabelText('Name'), {
    target: { value: 'Renamed' },
  })
  fireEvent.click(view.getByRole('button', { name: 'Save' }))

  // Switch rooms while the PUT is still in flight, then let it land.
  view.show(SECOND, 'Second')
  await waitFor(() => expect(view.queryByLabelText('Name')).toBeNull())
  release?.()

  // The socket-down fallback refresh must still run: the write succeeded, so
  // the room list should reflect it whoever is on screen by now. It is also
  // the signal that the save has finished unwinding.
  await waitFor(() => expect(refreshes).toBeGreaterThan(0))

  // Now edit the *new* room and close. If the finished save left the
  // parent's `settingsSaving` stuck true, the discard guard is skipped and
  // this second edit vanishes with no confirmation.
  fireEvent.click(view.getByRole('button', { name: 'Edit' }))
  fireEvent.input(await view.findByLabelText('Name'), {
    target: { value: 'Second Rename' },
  })
  fireEvent.click(view.getByRole('button', { name: 'Close' }))

  await view.findByRole('dialog', { name: 'Discard unsaved room settings' })
  expect(onClose).not.toHaveBeenCalled()
})

it('does not carry a saved-status banner into another room', async () => {
  server.use(
    ...handlers(),
    http.put(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/name`, () =>
      HttpResponse.json({ data: {} }),
    ),
    http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
      HttpResponse.json({ data: [] }),
    ),
  )
  const view = renderSwitchable()
  fireEvent.click(await view.findByRole('button', { name: 'Edit' }))
  fireEvent.input(await view.findByLabelText('Name'), {
    target: { value: 'Renamed' },
  })
  fireEvent.click(view.getByRole('button', { name: 'Save' }))
  await view.findByText(/Saved name\./)

  view.show(SECOND, 'Second')
  // Nothing was saved in this room; claiming otherwise misattributes it.
  await waitFor(() => expect(view.queryByText(/Saved name\./)).toBeNull())
})

it('does not infer a parent from a removed cached space relationship', async () => {
  const parent = '!parent:hs'
  const activeParent = '!active-parent:hs'
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/space/children`,
      ({ params }) =>
        HttpResponse.json({
          data:
            String(params.roomId) === parent
              ? [{ room_id: FIRST, via: [], suggested: false }]
              : String(params.roomId) === activeParent
                ? [{ room_id: FIRST, via: ['hs'], suggested: false }]
                : [],
        }),
    ),
    ...handlers(),
  )
  const services = testServices()
  server.use(
    http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
      HttpResponse.json({
        data: [
          room(FIRST, 'First'),
          room(parent, 'Removed Parent', { room_type: 'm.space' }),
          room(activeParent, 'Active Parent', { room_type: 'm.space' }),
        ],
      }),
    ),
  )
  await services.rooms.refresh()
  const members = createMembersStore(services.api, ACCOUNT, FIRST)
  const view = render(
    <ServicesContext.Provider value={services}>
      <LocationProvider>
        <RoomInfoPanel
          pinnedMessages={NO_PINNED_MESSAGES}
          accountId={ACCOUNT}
          roomId={FIRST}
          room={room(FIRST, 'First')}
          roomTitles={new Map()}
          members={members}
          onClose={() => {}}
          onOpenMember={() => {}}
        />
      </LocationProvider>
    </ServicesContext.Provider>,
  )
  await view.findByRole('button', { name: 'Parent: Active Parent' })
  await waitFor(() => expect(services.spaces.loading.value.size).toBe(0))
  expect(
    view.queryByRole('button', { name: 'Parent: Removed Parent' }),
  ).toBeNull()
})

/**
 * Serve one room's detail reads. msw serves the first match, so these go
 * before `handlers()` in a `server.use` call.
 */
function detailHandlers(reads: {
  metadata?: () => unknown
  info?: () => unknown
  homeserverDetails?: () => unknown
}) {
  const base = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId`
  return [
    ...(reads.metadata === undefined
      ? []
      : [
          http.get(`${base}/metadata`, () =>
            HttpResponse.json({ data: reads.metadata?.() }),
          ),
        ]),
    ...(reads.info === undefined
      ? []
      : [
          http.get(`${base}/info`, () =>
            HttpResponse.json({ data: reads.info?.() }),
          ),
        ]),
    ...(reads.homeserverDetails === undefined
      ? []
      : [
          http.get(`${base}/homeserver_details`, () =>
            HttpResponse.json({ data: reads.homeserverDetails?.() }),
          ),
        ]),
  ]
}

it('labels advertised and homeserver aliases as separate lists (ADR 0133)', async () => {
  server.use(...handlers())
  const { queryByText, getByRole } = renderPanel(FIRST)
  await waitFor(() => expect(detail('Advertised aliases')).toBe('#alt:hs'))
  expect(detail('Canonical alias')).toBe('#room:hs')
  await waitFor(() =>
    expect(detail('Aliases on your homeserver')).toBe('#local:hs'),
  )
  expect(queryByText('Full alias list')).toBeNull()
  expect(queryByText('Unavailable from current API')).toBeNull()
  // Real aliases are data, so they copy.
  expect(getByRole('button', { name: 'Copy Advertised aliases' })).toBeTruthy()
})

it('fills the canonical alias from the room summary before /metadata answers', async () => {
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/metadata`,
      async () => {
        await delay('infinite')
        return HttpResponse.json({})
      },
    ),
    ...handlers(),
  )
  renderPanel(FIRST, { canonical_alias: '#summary:hs' })
  expect(detail('Canonical alias')).toBe('#summary:hs')
  // No row waits for another read: member counts fill while /metadata hangs.
  await waitFor(() => expect(detail('Members')).toBe('3 joined · 1 invited'))
  expect(detail('Canonical alias')).toBe('#summary:hs')
  expect(detail('Advertised aliases')).toBe('Loading…')
  expect(detail('Encryption')).toBe('Loading…')
})

it('keeps the summary canonical alias while the aliases snapshot has no answer', async () => {
  server.use(
    ...detailHandlers({
      metadata: () => metadataDto({ aliases: unknownSnapshot() }),
    }),
    ...handlers(),
  )
  renderPanel(FIRST, { canonical_alias: '#summary:hs' })
  await waitFor(() =>
    expect(detail('Advertised aliases')).toBe('Unknown (not cached)'),
  )
  expect(detail('Canonical alias')).toBe('#summary:hs')
})

it('lets a confirmed absence of aliases override the summary alias', async () => {
  server.use(
    ...detailHandlers({
      metadata: () =>
        metadataDto({
          aliases: unknownSnapshot({ absence_confirmed_at: 1_700_000_000_000 }),
        }),
    }),
    ...handlers(),
  )
  renderPanel(FIRST, { canonical_alias: '#summary:hs' })
  await waitFor(() => expect(detail('Canonical alias')).toBe('None'))
})

it('keeps a shown answer, with no alarm, when a later re-read fails', async () => {
  let fail = false
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/metadata`,
      () =>
        fail
          ? HttpResponse.json(
              { error: { code: 'unavailable', message: 'offline' } },
              { status: 503 },
            )
          : HttpResponse.json({ data: metadataDto() }),
    ),
    ...handlers(),
  )
  const { services, queryByRole } = renderPanel(FIRST)
  await waitFor(() => expect(detail('Encryption')).toBe('m.megolm.v1.aes-sha2'))
  fail = true
  services.live.start()
  services.sockets[0]!.emitOpen()
  services.sockets[0]!.emitMessage(
    JSON.stringify({
      type: 'room_details.changed',
      account_id: ACCOUNT,
      payload: { room_id: FIRST, sources: ['metadata'] },
    }),
  )
  await waitFor(() =>
    expect(services.roomDetails.state.value.metadata.error).toBe('offline'),
  )
  expect(detail('Encryption')).toBe('m.megolm.v1.aes-sha2')
  expect(queryByRole('alert')).toBeNull()
})

it('never calls an uncached encryption state unencrypted', async () => {
  server.use(
    ...detailHandlers({
      metadata: () => metadataDto({ encryption: unknownSnapshot() }),
    }),
    ...handlers(),
  )
  const { queryByRole } = renderPanel(FIRST)
  await waitFor(() => expect(detail('Encryption')).toBe('Unknown (not cached)'))
  expect(queryByRole('button', { name: 'Copy Encryption' })).toBeNull()
})

it('shows the encryption default only once the homeserver confirms the absence', async () => {
  let encryption: unknown = unknownSnapshot({
    absence_check: { state: 'queued' },
  })
  server.use(
    ...detailHandlers({ metadata: () => metadataDto({ encryption }) }),
    ...handlers(),
  )
  const { services } = renderPanel(FIRST)
  await waitFor(() => expect(detail('Encryption')).toBe('Checking…'))

  // The absence job finishes; the server publishes `metadata` and the panel
  // re-reads without polling.
  encryption = unknownSnapshot({ absence_confirmed_at: 1_700_000_000_000 })
  services.live.start()
  services.sockets[0]!.emitOpen()
  services.sockets[0]!.emitMessage(
    JSON.stringify({
      type: 'room_details.changed',
      account_id: ACCOUNT,
      payload: { room_id: FIRST, sources: ['metadata'] },
    }),
  )
  await waitFor(() => expect(detail('Encryption')).toBe('Not encrypted'))
})

it('shows redacted state as redacted, with retained fields noted', async () => {
  server.use(
    ...detailHandlers({
      metadata: () =>
        metadataDto({
          join_rules: snapshot(
            { join_rule: 'invite' },
            { redacted: true, status: 'unavailable' },
          ),
          history_visibility: unknownSnapshot({
            status: 'unavailable',
            redacted: true,
          }),
        }),
    }),
    ...handlers(),
  )
  renderPanel(FIRST)
  await waitFor(() =>
    expect(detail('Access')).toBe('invite · redacted; retained fields shown'),
  )
  expect(detail('History visibility')).toBe('Redacted')
})

it('keeps a stale homeserver value visible beside a failed refresh', async () => {
  server.use(
    ...detailHandlers({
      homeserverDetails: () =>
        homeserverDetailsDto({
          local_aliases: {
            status: 'available',
            aliases: ['#old:hs'],
            fetched_at: 1,
            expires_at: 2,
            refresh: { state: 'idle', failure: 'timeout' },
          },
        }),
    }),
    ...handlers(),
  )
  renderPanel(FIRST)
  await waitFor(() =>
    expect(detail('Aliases on your homeserver')).toBe(
      "#old:hs · may be out of date · couldn't refresh",
    ),
  )
})

it('shows member counts, and unknown rather than zero before they are observed', async () => {
  server.use(...handlers())
  renderPanel(FIRST)
  await waitFor(() => expect(detail('Members')).toBe('3 joined · 1 invited'))

  cleanup()
  server.use(...detailHandlers({ info: () => ({ member_counts: null }) }))
  renderPanel(FIRST)
  await waitFor(() =>
    expect(detail('Members')).toBe('Unknown (not yet observed)'),
  )
})

it('shows creation, directory and ACL details in a collapsed Advanced group', async () => {
  server.use(
    ...detailHandlers({
      metadata: () =>
        metadataDto({
          creation: snapshot(
            {
              room_version: '12',
              predecessor: { room_id: '!old:hs' },
              additional_creators: ['@co:hs'],
            },
            { sender: '@creator:hs' },
          ),
          server_acl: snapshot({ allow: ['*'], deny: ['bad.example'] }),
        }),
    }),
    ...handlers(),
  )
  const { container } = renderPanel(FIRST)
  const advanced = container.querySelector('details.room-info-advanced')
  expect(advanced).toBeTruthy()
  expect((advanced as HTMLDetailsElement).open).toBe(false)
  await waitFor(() => expect(detail('Room version')).toBe('12'))
  expect(detail('Creator')).toBe('@creator:hs, @co:hs')
  expect(detail('Predecessor room')).toBe('!old:hs')
  expect(detail('Server ACL')).toBe(
    '1 allowed · 1 denied · IP literals not specified',
  )
  await waitFor(() => expect(detail('Directory visibility')).toBe('Private'))
})

it('does not read homeserver details for a room missing from the joined list', async () => {
  const homeserverReads = vi.fn()
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/homeserver_details`,
      () => {
        homeserverReads()
        return HttpResponse.json({ data: homeserverDetailsDto() })
      },
    ),
    ...handlers(),
  )
  const services = testServices()
  const members = createMembersStore(services.api, ACCOUNT, FIRST)
  render(
    <ServicesContext.Provider value={services}>
      <LocationProvider>
        <RoomInfoPanel
          pinnedMessages={NO_PINNED_MESSAGES}
          accountId={ACCOUNT}
          roomId={FIRST}
          room={undefined}
          roomTitles={new Map()}
          members={members}
          onClose={() => {}}
          onOpenMember={() => {}}
        />
      </LocationProvider>
    </ServicesContext.Provider>,
  )
  await waitFor(() => expect(detail('Encryption')).toBe('m.megolm.v1.aes-sha2'))
  expect(detail('Aliases on your homeserver')).toBe('Unknown (not cached)')
  expect(homeserverReads).not.toHaveBeenCalled()
})

it('treats a topic that is literally "None" as data (issue 252)', async () => {
  const writeText = vi.fn().mockResolvedValue(undefined)
  vi.stubGlobal('navigator', { clipboard: { writeText } })
  server.use(...handlers())
  const { getByRole } = renderPanel(FIRST, { topic: 'None' })
  fireEvent.click(getByRole('button', { name: 'Copy Topic' }))
  await waitFor(() => expect(writeText).toHaveBeenCalledWith('None'))
})

it('never renders details the store holds for a different room', () => {
  // The store learns of a room switch in an effect, after the render that
  // shows the new room; in a browser that render paints. `act()` flushes the
  // effect before a test can look, so hold the store on the first room
  // explicitly and render the second.
  server.use(...handlers())
  const services = testServices()
  const firstRoomDetails = {
    ...emptyRoomDetails(roomDetailsKey(ACCOUNT, FIRST)),
    metadata: {
      value: metadataDto(),
      error: null,
      requested: true,
    },
    info: {
      value: { member_counts: { joined: 9, invited: 0, observed_at: 0 } },
      error: null,
      requested: true,
    },
  }
  const stuck: RoomDetailsStore = {
    browse: services.roomDetails.browse,
    state: signal(firstRoomDetails),
    preview: signal(emptyRoomPreview()),
    show: () => {},
    watchInfo: () => {},
    refreshInfo: () => {},
    loadMore: () => {},
    retry: () => {},
    showPreview: () => {},
    closePreview: () => {},
    retryPreview: () => {},
    dispose: () => {},
  }
  render(
    <ServicesContext.Provider value={{ ...services, roomDetails: stuck }}>
      <LocationProvider>
        <RoomInfoPanel
          pinnedMessages={NO_PINNED_MESSAGES}
          accountId={ACCOUNT}
          roomId={SECOND}
          room={room(SECOND, 'Second')}
          roomTitles={new Map()}
          members={createMembersStore(services.api, ACCOUNT, SECOND)}
          onClose={() => {}}
          onOpenMember={() => {}}
        />
      </LocationProvider>
    </ServicesContext.Provider>,
  )
  expect(detail('Encryption')).toBe('Loading…')
  expect(detail('Members')).toBe('Loading…')
})

it('pages matching members from the server and refreshes coverage and roles on a member frame', async () => {
  const alice = {
    user_id: '@alice:hs',
    display_name: 'Alice',
    membership: 'join',
    power_level: 'infinite' as const,
    is_creator: true,
  }
  const bob = {
    user_id: '@bob:hs',
    display_name: 'Bob',
    membership: 'join',
    power_level: -5,
  }
  const charlie = {
    user_id: '@charlie:hs',
    display_name: 'Charlie',
    membership: 'invite',
    power_level: 0,
  }
  const cara = {
    user_id: '@cara:hs',
    display_name: 'Cara',
    membership: 'join',
    power_level: 10,
  }
  const reads: Array<[string | null, string | null]> = []
  let complete = false
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members/page`,
      ({ request }) => {
        const params = new URL(request.url).searchParams
        const query = params.get('q')
        const cursor = params.get('cursor')
        reads.push([query, cursor])
        if (query !== null) {
          return HttpResponse.json({ data: memberPage([cara]) })
        }
        return HttpResponse.json({
          data: memberPage(
            cursor === null ? [alice] : complete ? [charlie] : [bob],
            {
              complete,
              total: 2,
              next_cursor:
                cursor === null
                  ? complete
                    ? 'new-cursor'
                    : 'first-cursor'
                  : null,
              snapshot: complete
                ? { status: 'available', refresh: { state: 'idle' } }
                : { status: 'unknown', refresh: { state: 'running' } },
            },
          ),
        })
      },
    ),
    ...handlers(),
  )
  const view = renderPanel(FIRST)
  const region = within(view.getByRole('region', { name: 'Members' }))
  expect(await region.findByText(/Fetching the full member list/)).toBeTruthy()
  expect(await region.findByText('Creator · Power level ∞')).toBeTruthy()
  fireEvent.click(region.getByRole('button', { name: 'Show more' }))
  expect(await region.findByText('Power level -5')).toBeTruthy()
  expect(region.queryByRole('button', { name: 'Show more' })).toBeNull()

  complete = true
  view.services.live.start()
  view.services.sockets[0]!.emitOpen()
  for (const sources of [['member_counts'], ['members'], ['members']]) {
    view.services.sockets[0]!.emitMessage(
      JSON.stringify({
        type: 'room_details.changed',
        account_id: ACCOUNT,
        payload: { room_id: FIRST, sources },
      }),
    )
  }
  expect(await region.findByText('Charlie')).toBeTruthy()
  expect(region.queryByText('Bob')).toBeNull()
  expect(region.getByText(/Full member list available/)).toBeTruthy()
  expect(reads).toEqual([
    [null, null],
    [null, 'first-cursor'],
    [null, null],
    [null, 'new-cursor'],
  ])

  const search = region.getByLabelText('Search members')
  fireEvent.input(search, { target: { value: 'C' } })
  fireEvent.input(search, { target: { value: 'CÁ' } })
  expect(region.queryByText('Charlie')).toBeNull()
  expect(await region.findByText('Cara')).toBeTruthy()
  expect(region.getByText('Power level 10')).toBeTruthy()
  expect(reads.slice(4)).toEqual([['CÁ', null]])
})

it('loads all search matches progressively, stops the active read, and resumes from the held cursor', async () => {
  const reads: Array<[string | null, string | null, string | null]> = []
  let pending:
    { signal: AbortSignal; resolve: (response: Response) => void } | undefined
  const rows = ['Alice', 'Alicia', 'Alina'].map((display_name) => ({
    user_id: `@${display_name.toLowerCase()}:hs`,
    display_name,
    membership: 'join',
  }))
  const reply = (index: number, next_cursor: string | null) =>
    HttpResponse.json({
      data: memberPage([rows[index]!], {
        total: rows.length,
        next_cursor,
        complete: false,
        snapshot: { status: 'forbidden', refresh: { state: 'idle' } },
      }),
    })
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members/page`,
      ({ request }) => {
        const params = new URL(request.url).searchParams
        const q = params.get('q')
        const cursor = params.get('cursor')
        reads.push([q, cursor, params.get('limit')])
        if (q === null) return HttpResponse.json({ data: memberPage() })
        if (cursor === null) return reply(0, 'second')
        if (cursor === 'second') return reply(1, 'third')
        if (pending) return reply(2, null)
        return new Promise<Response>((resolve) => {
          pending = { signal: request.signal, resolve }
        })
      },
    ),
    ...handlers(),
  )
  const view = renderPanel(FIRST)
  const region = within(view.getByRole('region', { name: 'Members' }))
  fireEvent.input(region.getByLabelText('Search members'), {
    target: { value: 'Ali' },
  })
  expect(await region.findByText('Alice')).toBeTruthy()

  fireEvent.click(region.getByRole('button', { name: 'Show all' }))
  expect(
    await region.findByText(
      /Showing 2 of 3 available matches\. Loading more pages/,
    ),
  ).toBeTruthy()
  await waitFor(() => expect(pending).toBeDefined())
  fireEvent.click(region.getByRole('button', { name: 'Stop loading' }))
  expect(pending?.signal.aborted).toBe(true)
  pending?.resolve(reply(2, null))
  expect(region.queryByText('Alina')).toBeNull()
  expect(region.getByText('Alicia')).toBeTruthy()

  fireEvent.click(region.getByRole('button', { name: 'Show all' }))
  expect(await region.findByText('Alina')).toBeTruthy()
  expect(
    region.getByText(
      /Showing 3 of 3 available matches.*homeserver denied access/,
    ),
  ).toBeTruthy()
  expect(region.queryByRole('button', { name: 'Show more' })).toBeNull()
  expect(reads.filter(([query]) => query !== null)).toEqual([
    ['Ali', null, '50'],
    ['Ali', 'second', '500'],
    ['Ali', 'third', '500'],
    ['Ali', 'third', '500'],
  ])
})

it.each([1, 2])(
  'restarts a refresh once when %i replay cursor requests fail',
  async (failures) => {
    const cursors: Array<string | null> = []
    let refreshing = false
    let remainingFailures = failures
    const page = (name: string, next_cursor: string | null) =>
      HttpResponse.json({
        data: memberPage(
          [
            {
              user_id: `@${name.toLowerCase()}:hs`,
              display_name: name,
              membership: 'join',
            },
          ],
          { total: 2, next_cursor },
        ),
      })
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members/page`,
        ({ request }) => {
          const cursor = new URL(request.url).searchParams.get('cursor')
          cursors.push(cursor)
          if (!refreshing)
            return cursor === null
              ? page('Alice', 'initial')
              : page('Bob', null)
          if (cursor === null) {
            return remainingFailures === failures
              ? page('Stale', 'expired')
              : page('Cara', 'fresh')
          }
          if (remainingFailures > 0) {
            remainingFailures -= 1
            return HttpResponse.json(
              {
                error: {
                  code: 'bad_request',
                  message: 'member cursor expired, restart paging',
                },
              },
              { status: 400 },
            )
          }
          return page('Dan', null)
        },
      ),
      ...handlers(),
    )
    const view = renderPanel(FIRST)
    const region = within(view.getByRole('region', { name: 'Members' }))
    expect(await region.findByText('Alice')).toBeTruthy()
    fireEvent.click(region.getByRole('button', { name: 'Show more' }))
    expect(await region.findByText('Bob')).toBeTruthy()

    refreshing = true
    fireEvent.click(region.getByRole('button', { name: 'Refresh' }))
    if (failures === 1) {
      expect(await region.findByText('Dan')).toBeTruthy()
      expect(region.getByText('Cara')).toBeTruthy()
      expect(region.queryByText('Alice')).toBeNull()
    } else {
      expect((await region.findByRole('alert')).textContent).toContain(
        'member cursor expired',
      )
      expect(region.getByText('Alice')).toBeTruthy()
      expect(region.getByText('Bob')).toBeTruthy()
    }
    expect(region.queryByText('Stale')).toBeNull()
    expect(cursors).toEqual([null, 'initial', null, 'expired', null, 'fresh'])
  },
)

it('keeps the last loaded rows when a member refresh fails and recovers on retry', async () => {
  let fail = false
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members/page`,
      () =>
        fail
          ? HttpResponse.json(
              { error: { code: 'unavailable', message: 'Offline' } },
              { status: 503 },
            )
          : HttpResponse.json({
              data: memberPage(
                [
                  {
                    user_id: '@alice:hs',
                    display_name: 'Alice',
                    membership: 'join',
                  },
                ],
                { roles: 'unavailable' },
              ),
            }),
    ),
    ...handlers(),
  )
  const view = renderPanel(FIRST)
  const region = within(view.getByRole('region', { name: 'Members' }))
  const refresh = () =>
    fireEvent.click(region.getByRole('button', { name: 'Refresh' }))
  expect(await region.findByText('Power levels unavailable.')).toBeTruthy()
  fail = true
  refresh()
  expect((await region.findByRole('alert')).textContent).toContain('Offline')
  expect(region.getByText('Alice')).toBeTruthy()
  expect(region.getByText('Showing the last loaded results.')).toBeTruthy()
  expect(region.queryByText(/Full member list available/)).toBeNull()

  fail = false
  refresh()
  expect(await region.findByText(/Full member list available/)).toBeTruthy()
  expect(region.queryByRole('alert')).toBeNull()
})

it('refreshes members on reconnect and reopen, and aborts a read when changing rooms', async () => {
  const services = testServices()
  let firstReads = 0
  let pendingSignal: AbortSignal | undefined
  let rejectRead: ((response: Response) => void) | undefined
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members/page`,
      ({ params, request }) => {
        if (decodeURIComponent(String(params.roomId)) === SECOND) {
          return HttpResponse.json({
            data: memberPage([
              { user_id: '@bob:hs', display_name: 'Bob', membership: 'join' },
            ]),
          })
        }
        firstReads += 1
        if (firstReads === 3) {
          pendingSignal = request.signal
          return new Promise<Response>((resolve) => {
            rejectRead = resolve
          })
        }
        return HttpResponse.json({
          data: memberPage([
            {
              user_id: '@alice:hs',
              display_name: `Alice ${firstReads}`,
              membership: 'join',
            },
          ]),
        })
      },
    ),
    ...handlers(),
  )
  const view = renderPanel(FIRST, {}, new Map(), services)
  expect(await view.findByText('Alice 1')).toBeTruthy()
  services.live.start()
  services.sockets[0]!.emitOpen()
  window.dispatchEvent(new Event('online'))
  services.sockets[1]!.emitOpen()
  expect(await view.findByText('Alice 2')).toBeTruthy()

  fireEvent.click(view.getByRole('button', { name: 'Refresh' }))
  await waitFor(() => expect(pendingSignal).toBeDefined())
  view.showRoom(SECOND)
  expect(view.queryByText('Alice 2')).toBeNull()
  expect(await view.findByText('Bob')).toBeTruthy()
  expect(pendingSignal?.aborted).toBe(true)
  rejectRead?.(HttpResponse.error())

  view.unmount()
  expect(services.roomMembers.state.peek().page).toBeNull()
  const reopened = renderPanel(FIRST, {}, new Map(), services)
  expect(await reopened.findByText('Alice 4')).toBeTruthy()
  services.live.stop()
})

it.each([
  ['an unseeded child', null],
  ['a seeded child', discoveredRoom({ name: 'Seeded', topic: 'Seed topic' })],
])(
  'reports a failed preview read for %s, with a Retry that recovers',
  async (_name, seed) => {
    const base = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId`
    let fail = true
    server.use(
      http.get(`${base}/space/hierarchy`, () =>
        HttpResponse.json({
          data: hierarchyPage([
            hierarchyChild('!salmon:hs', { name: 'Salmon', discovered: seed }),
          ]),
        }),
      ),
      http.get(`${base}/discovery`, () =>
        fail
          ? HttpResponse.json(
              {
                error: {
                  code: 'unavailable',
                  message: 'preview temporarily unavailable',
                },
              },
              { status: 503 },
            )
          : HttpResponse.json({
              data: roomDiscovery('!salmon:hs', {
                discovered: discoveredRoom({ topic: 'Counting fish' }),
              }),
            }),
      ),
      ...handlers(),
    )
    const { findByRole, findByText } = renderPanel(FIRST, {
      room_type: 'm.space',
    })
    const name = seed === null ? 'Child: Salmon' : 'Child: Seeded'
    fireEvent.click(await findByRole('button', { name }))
    const preview = await findByRole('region', { name: 'Room preview' })
    const alert = await within(preview).findByRole('alert')
    expect(alert.textContent).toContain(
      "Couldn't look up this room: preview temporarily unavailable",
    )
    if (seed === null) {
      // Settled and failed: never the "Retrieving" of a read in flight.
      expect(preview.textContent).not.toContain('Retrieving')
    } else {
      // What the row already knew stays, marked as not refreshed.
      expect(preview.textContent).toContain('Seed topic')
      expect(
        preview.querySelector('.room-join-preview-note')?.textContent,
      ).toMatch(/· couldn't refresh$/)
    }
    fail = false
    fireEvent.click(within(preview).getByRole('button', { name: 'Retry' }))
    expect(await findByText('Counting fish')).toBeTruthy()
    expect(within(preview).queryByRole('alert')).toBeNull()
  },
)

describe('Notifications (ADR 0145 § 5)', () => {
  const modePath = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/notification-mode`

  it('names the default mode in force and writes a new setting', async () => {
    const writes: unknown[] = []
    let current = { mode: 'default', effective_mode: 'mentions_and_keywords' }
    server.use(
      ...handlers(),
      http.get(modePath, () => HttpResponse.json({ data: current })),
      http.put(modePath, async ({ request }) => {
        const body = (await request.json()) as { mode: 'mute' }
        writes.push(body)
        current = { mode: body.mode, effective_mode: body.mode }
        return HttpResponse.json({ data: current })
      }),
    )
    const view = renderPanel(FIRST)
    const group = await view.findByRole('radiogroup', { name: 'Notifications' })
    const fallback = within(group).getByRole('radio', {
      name: 'Default (Mentions and keywords)',
    }) as HTMLInputElement
    expect(fallback.checked).toBe(true)

    fireEvent.click(within(group).getByRole('radio', { name: 'Mute' }))
    await waitFor(() => expect(writes).toEqual([{ mode: 'mute' }]))
    await waitFor(() =>
      expect(
        (within(group).getByRole('radio', { name: 'Mute' }) as HTMLInputElement)
          .checked,
      ).toBe(true),
    )
    // Off `default`, the server no longer reports what the default gives.
    expect(within(group).getByRole('radio', { name: 'Default' })).toBeTruthy()
  })

  it('reports a failed write and keeps the mode it read again', async () => {
    server.use(
      ...handlers(),
      http.put(modePath, () =>
        HttpResponse.json(
          { error: { code: 'upstream', message: 'homeserver said no' } },
          { status: 502 },
        ),
      ),
    )
    const view = renderPanel(FIRST)
    const group = await view.findByRole('radiogroup', { name: 'Notifications' })
    fireEvent.click(within(group).getByRole('radio', { name: 'Mute' }))
    expect(
      (await view.findByText(/Could not change notifications/)).textContent,
    ).toBe('Could not change notifications: homeserver said no')
    await waitFor(() =>
      expect(
        (
          within(group).getByRole('radio', {
            name: 'Default (All messages)',
          }) as HTMLInputElement
        ).checked,
      ).toBe(true),
    )
  })

  it('reports a failed read with a Retry', async () => {
    let fail = true
    server.use(
      ...handlers(),
      http.get(modePath, () =>
        fail
          ? HttpResponse.json(
              { error: { code: 'unavailable', message: 'offline' } },
              { status: 503 },
            )
          : HttpResponse.json({
              data: { mode: 'mute', effective_mode: 'mute' },
            }),
      ),
    )
    const view = renderPanel(FIRST)
    expect(
      (await view.findByText(/Could not load notifications/)).textContent,
    ).toBe('Could not load notifications: offline')
    fail = false
    const section = view
      .getByRole('heading', { name: 'Notifications' })
      .closest('section')!
    fireEvent.click(within(section).getByRole('button', { name: 'Retry' }))
    const group = await view.findByRole('radiogroup', { name: 'Notifications' })
    expect(
      (within(group).getByRole('radio', { name: 'Mute' }) as HTMLInputElement)
        .checked,
    ).toBe(true)
  })

  it('reports a failed re-read beside the mode it still shows, with a Retry', async () => {
    let fail = false
    server.use(
      ...handlers(),
      http.get(modePath, () =>
        fail
          ? HttpResponse.json(
              { error: { code: 'unavailable', message: 'offline' } },
              { status: 503 },
            )
          : HttpResponse.json({
              data: { mode: 'mute', effective_mode: 'mute' },
            }),
      ),
    )
    const view = renderPanel(FIRST)
    const group = await view.findByRole('radiogroup', { name: 'Notifications' })
    fail = true
    // What a frame or a reconnect does.
    act(() => view.services.roomNotificationMode.retry())
    expect(
      (await view.findByText(/Could not refresh notifications/)).textContent,
    ).toBe('Could not refresh notifications: offline')
    expect(
      (within(group).getByRole('radio', { name: 'Mute' }) as HTMLInputElement)
        .checked,
    ).toBe(true)
    fail = false
    const section = view
      .getByRole('heading', { name: 'Notifications' })
      .closest('section')!
    fireEvent.click(within(section).getByRole('button', { name: 'Retry' }))
    await waitFor(() => expect(within(section).queryByRole('alert')).toBeNull())
  })

  it('says the server needs an update when it has no such route', async () => {
    server.use(
      ...handlers(),
      http.get(modePath, () =>
        HttpResponse.json(
          { error: { code: 'not_found', message: 'route not found' } },
          { status: 404 },
        ),
      ),
    )
    const view = renderPanel(FIRST)
    expect(
      await view.findByText(/This Axon server cannot change notification/),
    ).toBeTruthy()
    const section = view
      .getByRole('heading', { name: 'Notifications' })
      .closest('section')!
    expect(within(section).queryByRole('alert')).toBeNull()
    expect(within(section).queryByRole('button', { name: 'Retry' })).toBeNull()
    expect(within(section).queryByRole('radiogroup')).toBeNull()
  })

  it('leaves the section out for a space', async () => {
    let reads = 0
    server.use(
      ...handlers(),
      http.get(modePath, () => {
        reads += 1
        return HttpResponse.json({
          data: { mode: 'default', effective_mode: 'all' },
        })
      }),
    )
    const view = renderPanel(FIRST, { room_type: 'm.space' })
    await view.findByRole('heading', { name: 'Details' })
    expect(view.queryByRole('heading', { name: 'Notifications' })).toBeNull()
    expect(reads).toBe(0)
  })
})

describe('Room list placement', () => {
  it('shows favorite and low priority and writes through the favorites store', async () => {
    server.use(...handlers())
    const services = testServices()
    const setLowPriority = vi
      .spyOn(services.favourites, 'setLowPriority')
      .mockReturnValue(true)
    const pin = vi.spyOn(services.favourites, 'pin').mockReturnValue(true)
    const view = renderPanel(
      FIRST,
      { tags: [{ name: 'm.lowpriority' }] },
      new Map(),
      services,
    )
    const section = (
      await view.findByRole('heading', { name: 'Room list' })
    ).closest('section')!
    const favorite = within(section).getByRole('checkbox', {
      name: 'Favorite',
    }) as HTMLInputElement
    const low = within(section).getByRole('checkbox', {
      name: 'Low priority',
    }) as HTMLInputElement
    expect(favorite.checked).toBe(false)
    expect(low.checked).toBe(true)

    fireEvent.click(low)
    expect(setLowPriority).toHaveBeenCalledWith(`${ACCOUNT}/${FIRST}`, false)
    fireEvent.click(favorite)
    expect(pin).toHaveBeenCalledWith(`${ACCOUNT}/${FIRST}`)
  })

  it('shows a room tagged both ways as a favorite only', async () => {
    server.use(...handlers())
    const view = renderPanel(FIRST, {
      tags: [{ name: 'm.favourite', order: 0.5 }, { name: 'm.lowpriority' }],
    })
    const section = (
      await view.findByRole('heading', { name: 'Room list' })
    ).closest('section')!
    expect(
      (
        within(section).getByRole('checkbox', {
          name: 'Favorite',
        }) as HTMLInputElement
      ).checked,
    ).toBe(true)
    expect(
      (
        within(section).getByRole('checkbox', {
          name: 'Low priority',
        }) as HTMLInputElement
      ).checked,
    ).toBe(false)
  })
})

describe('Direct message (ADR 0103)', () => {
  const directPath = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(FIRST)}/direct`

  async function directBox(view: ReturnType<typeof renderPanel>) {
    const section = (
      await view.findByRole('heading', { name: 'Room list' })
    ).closest('section')!
    const box = within(section).getByRole('checkbox', {
      name: 'Direct message',
    }) as HTMLInputElement
    return { section, box }
  }

  it('marks a room, showing the new value while the write runs', async () => {
    let release = () => {}
    const writes: string[] = []
    server.use(
      ...handlers(),
      http.put(directPath, async () => {
        writes.push('PUT')
        await new Promise<void>((resolve) => (release = resolve))
        return HttpResponse.json({ data: {} })
      }),
    )
    const services = testServices()
    const setDirect = vi.spyOn(services.rooms, 'setDirect')
    const view = renderPanel(FIRST, { is_direct: false }, new Map(), services)
    const { section, box } = await directBox(view)
    expect(box.checked).toBe(false)

    fireEvent.click(box)
    expect(setDirect).toHaveBeenCalledWith(ACCOUNT, FIRST, true)
    await waitFor(() => expect(writes).toEqual(['PUT']))
    expect(box.checked).toBe(true)
    expect(box.disabled).toBe(true)
    expect(within(section).getByRole('status').textContent).toBe('Saving…')

    release()
    await waitFor(() => expect(box.disabled).toBe(false))
    expect(within(section).queryByRole('status')).toBeNull()
    expect(within(section).queryByRole('alert')).toBeNull()
  })

  it('unmarks a direct message', async () => {
    const writes: string[] = []
    server.use(
      ...handlers(),
      http.delete(directPath, () => {
        writes.push('DELETE')
        return HttpResponse.json({ data: {} })
      }),
    )
    const view = renderPanel(FIRST, { is_direct: true })
    const { box } = await directBox(view)
    expect(box.checked).toBe(true)
    fireEvent.click(box)
    await waitFor(() => expect(writes).toEqual(['DELETE']))
  })

  it("shows the server's refusal and the value as it stands", async () => {
    server.use(
      ...handlers(),
      http.put(directPath, () =>
        HttpResponse.json(
          {
            error: {
              code: 'invalid_request',
              message: 'this room has more than 100 other members',
            },
          },
          { status: 400 },
        ),
      ),
    )
    const view = renderPanel(FIRST, { is_direct: false })
    const { section, box } = await directBox(view)
    fireEvent.click(box)
    expect((await within(section).findByRole('alert')).textContent).toBe(
      'Could not change direct message: this room has more than 100 other members',
    )
    expect(box.checked).toBe(false)
    expect(box.disabled).toBe(false)
  })

  it('says to update a server without the route', async () => {
    server.use(
      ...handlers(),
      http.put(directPath, () =>
        HttpResponse.json(
          { error: { code: 'not_found', message: 'route not found' } },
          { status: 404 },
        ),
      ),
    )
    const view = renderPanel(FIRST, { is_direct: false })
    const { section, box } = await directBox(view)
    fireEvent.click(box)
    expect((await within(section).findByRole('alert')).textContent).toBe(
      DIRECT_UNSUPPORTED_MESSAGE,
    )
  })
})
