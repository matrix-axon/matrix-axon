import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from '@testing-library/preact'
import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import { LocationProvider } from 'preact-iso'
import { afterAll, afterEach, beforeAll, expect, it, vi } from 'vitest'
import { ServicesContext } from '../services'
import type { RoomDto } from '../stores/room-list'
import type { BrowseLink } from '../stores/space-browse'
import {
  discoveredRoom,
  hierarchyChild,
  hierarchyPage,
  roomDiscovery,
  spaceDiscovery,
} from '../test/room-details'
import { TEST_BASE_URL, testServices } from '../test/services'
import { RailSpaceBrowser } from './RailSpaceBrowser'

const ACCOUNT = '6b53f7f0-0000-4000-8000-000000000001'
const ROOT = '!root:hs'
const BRANCH = '!branch:hs'
const TARGET = '!opaque'
const ACCOUNT_URL = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}`
const BROWSE_URL = `${ACCOUNT_URL}/rooms/:root/space/browse`

const server = setupServer(
  http.get(`${TEST_BASE_URL}/v1/invites`, () =>
    HttpResponse.json({ data: [] }),
  ),
  http.get(`${TEST_BASE_URL}/v1/rooms`, () => HttpResponse.json({ data: [] })),
  http.get(`${ACCOUNT_URL}/rooms/:id/discovery`, ({ params }) =>
    HttpResponse.json({ data: roomDiscovery(String(params.id)) }),
  ),
)
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  cleanup()
  server.resetHandlers()
})
afterAll(() => server.close())

function link(
  parent: string,
  child: string,
  name: string,
  extra: Partial<NonNullable<BrowseLink['discovered']>> = {},
): BrowseLink {
  return {
    parent_room_id: parent,
    child_room_id: child,
    joined: false,
    suggested: false,
    origin_ts: 1,
    discovered: discoveredRoom({ name, ...extra }),
  }
}

function browseServer(getLinks: () => BrowseLink[], older = false) {
  const discovery = spaceDiscovery()
  server.use(
    http.post(BROWSE_URL, () =>
      older
        ? new HttpResponse('Not Found', { status: 404 })
        : HttpResponse.json({ data: discovery }),
    ),
    http.get(BROWSE_URL, () =>
      older
        ? new HttpResponse('Not Found', { status: 404 })
        : HttpResponse.json({ data: { links: getLinks(), discovery } }),
    ),
    http.get(`${ACCOUNT_URL}/rooms/:root/space/hierarchy`, () =>
      HttpResponse.json({
        data: hierarchyPage([
          hierarchyChild(TARGET, {
            via: ['direct.test'],
            discovered: discoveredRoom({ name: 'Direct child' }),
          }),
        ]),
      }),
    ),
  )
}

function renderBrowser(onClose = vi.fn()) {
  const services = testServices()
  const root = {
    room_id: ROOT,
    account_id: ACCOUNT,
    name: 'Root',
    room_type: 'm.space',
  } as RoomDto
  render(
    <ServicesContext.Provider value={services}>
      <LocationProvider>
        <RailSpaceBrowser
          space={root}
          opener={document.createElement('button')}
          onClose={onClose}
        />
      </LocationProvider>
    </ServicesContext.Provider>,
  )
  return services
}

async function clickButton(name: string) {
  fireEvent.click(await screen.findByRole('button', { name, exact: true }))
}

function rejectJoin() {
  const joined = vi.fn()
  server.use(
    http.post(`${ACCOUNT_URL}/rooms/join`, async ({ request }) => {
      joined(await request.json())
      return HttpResponse.json(
        { error: { code: 'not_found', message: 'Unknown room' } },
        { status: 404 },
      )
    }),
  )
  return joined
}

it.each([
  ['advertised', ['primary.test', 'backup.test']],
  ['direct-child fallback', ['direct.test']],
] as const)('uses %s hints for a root join', async (source, hints) => {
  const target = link(ROOT, TARGET, 'Target')
  const edge = source === 'advertised' ? { ...target, via: [...hints] } : target
  browseServer(() => [edge])
  const joined = rejectJoin()

  renderBrowser()
  await clickButton('Join Target')
  expect(joined).not.toHaveBeenCalled()
  await clickButton('Join and open')
  expect((await screen.findByRole('alert')).textContent).toContain(
    'Could not find Target',
  )
  expect(joined).toHaveBeenCalledExactlyOnceWith({
    room_id_or_alias: TARGET,
    server_names: hints,
  })
})

it('joins a nested link without borrowing the root direct-child hints', async () => {
  browseServer(() => [
    link(ROOT, BRANCH, 'Branch', { room_type: 'm.space' }),
    link(BRANCH, TARGET, 'Target'),
  ])
  const joined = rejectJoin()

  renderBrowser()
  await clickButton('Browse Branch')
  await clickButton('Join Target')
  await clickButton('Join and open')
  expect((await screen.findByRole('alert')).textContent).toContain(
    'This space link has no routing hints.',
  )
  expect(joined).toHaveBeenCalledExactlyOnceWith({
    room_id_or_alias: TARGET,
    server_names: [],
  })
})

it('knocks with the nested link hints and leaves browsing open', async () => {
  const target = {
    ...link(BRANCH, TARGET, 'Target', { join_rule: 'knock' }),
    via: ['knock.test'],
  }
  browseServer(() => [
    link(ROOT, BRANCH, 'Branch', { room_type: 'm.space' }),
    target,
  ])
  const knocked = vi.fn()
  server.use(
    http.post(`${ACCOUNT_URL}/rooms/knock`, async ({ request }) => {
      knocked(await request.json())
      return HttpResponse.json({ data: { room_id: TARGET } })
    }),
  )

  renderBrowser()
  await clickButton('Browse Branch')
  expect(screen.queryByRole('button', { name: 'Join Target' })).toBeNull()
  await clickButton('Knock on Target')
  expect(knocked).not.toHaveBeenCalled()
  await clickButton('Send knock')
  expect(await screen.findByText('Knock sent to Target.')).toBeTruthy()
  expect(screen.getByRole('dialog', { name: 'Browse Root' })).toBeTruthy()
  expect(knocked).toHaveBeenCalledExactlyOnceWith({
    room_id_or_alias: TARGET,
    server_names: ['knock.test'],
    reason: null,
  })
})

it.each([true, false])(
  'scopes invite confirmation to this account (invite still present: %s)',
  async (stillPresent) => {
    browseServer(() => [link(ROOT, TARGET, 'Target', { join_rule: 'invite' })])
    const invite = {
      account_id: ACCOUNT,
      room_id: TARGET,
      name: 'Target',
      inviter: '@inviter:hs',
      received_at: Date.now(),
    }
    const joined = vi.fn()
    server.use(
      http.get(`${TEST_BASE_URL}/v1/invites`, () =>
        HttpResponse.json({
          data: [invite, { ...invite, account_id: 'other' }],
        }),
      ),
      http.post(`${ACCOUNT_URL}/rooms/join`, async ({ request }) => {
        joined(await request.json())
        return HttpResponse.json({ data: { room_id: TARGET } })
      }),
    )
    const onClose = vi.fn()

    const services = renderBrowser(onClose)
    await clickButton('Accept invite to Target')
    if (!stillPresent) services.invites.noteRemoved(ACCOUNT, TARGET)
    await clickButton('Accept and open')
    if (stillPresent) {
      await waitFor(() => expect(onClose).toHaveBeenCalledOnce())
      expect(joined).toHaveBeenCalledExactlyOnceWith({
        room_id_or_alias: TARGET,
      })
    } else {
      expect((await screen.findByRole('alert')).textContent).toContain(
        'This invite is no longer available.',
      )
      expect(joined).not.toHaveBeenCalled()
    }
  },
)

it('truncates the breadcrumb and refuses confirmation after a link is removed', async () => {
  let links = [
    link(ROOT, BRANCH, 'Branch', { room_type: 'm.space' }),
    link(BRANCH, TARGET, 'Target'),
  ]
  browseServer(() => links)
  const joined = rejectJoin()

  const services = renderBrowser()
  await clickButton('Browse Branch')
  const trail = screen.getByRole('navigation', { name: 'Space path' })
  expect(within(trail).getByText('Branch').getAttribute('aria-current')).toBe(
    'page',
  )
  await clickButton('Join Target')

  links = []
  services.live.start()
  const socket = services.sockets[0]!
  socket.emitOpen()
  socket.emitMessage(
    JSON.stringify({
      type: 'room_details.changed',
      account_id: ACCOUNT,
      payload: { room_id: ROOT, sources: ['space_browse'] },
    }),
  )
  await waitFor(() =>
    expect(within(trail).getByText('Root').getAttribute('aria-current')).toBe(
      'page',
    ),
  )
  expect(within(trail).queryByText('Branch')).toBeNull()
  await clickButton('Join and open')
  expect((await screen.findByRole('alert')).textContent).toContain(
    'This room is no longer in the browse results.',
  )
  expect(joined).not.toHaveBeenCalled()
  services.live.stop()
})

it('shows empty branches and labels the browse depth limit', async () => {
  const second = '!second:hs'
  browseServer(() => [
    link(ROOT, BRANCH, 'Branch', { room_type: 'm.space' }),
    link(BRANCH, '!empty:hs', 'Empty branch', { room_type: 'm.space' }),
    link(BRANCH, second, 'Second level', { room_type: 'm.space' }),
    link(second, '!third:hs', 'Third level', { room_type: 'm.space' }),
  ])

  renderBrowser()
  await clickButton('Browse Branch')
  await clickButton('Browse Empty branch')
  expect(
    screen.getByText('No rooms were returned for this branch.'),
  ).toBeTruthy()
  await clickButton('Branch')
  await clickButton('Browse Second level')
  expect(screen.getByText('Browse depth limit reached')).toBeTruthy()
  expect(
    screen.queryByRole('button', { name: 'Browse Third level' }),
  ).toBeNull()
  expect(screen.getByRole('button', { name: 'Join Third level' })).toBeTruthy()
})

it('uses the direct children view when the server lacks nested browse', async () => {
  browseServer(() => [], true)

  renderBrowser()
  expect(
    await screen.findByText(
      'Nested browsing is unavailable on this Axon server.',
    ),
  ).toBeTruthy()
  const direct = screen.getByRole('region', { name: 'Direct children' })
  expect(
    await within(direct).findByRole('button', { name: 'Direct child' }),
  ).toBeTruthy()
})
