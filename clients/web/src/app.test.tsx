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
import type { OAuthCallbackResult } from './auth/provider'
import { App, accountIdForRoomEntry } from './app.tsx'
import { setAppBaseForTests } from './app-base'
import { layoutMode, SINGLE_PANE_QUERY } from './layout'
import type { NotificationClick } from './platform'
import type { Account } from './stores/accounts'
import type { EventDto } from './stores/timeline'
import {
  discoveredRoom,
  roomDiscovery,
  roomPageReadHandlers,
  spaceReadHandlers,
} from './test/room-details'
import { memoryStorage } from './test/memory-storage'
import { SETTINGS_PAGES, settingsPagePath } from './settings-paths'
import { TEST_BASE_URL, UNKNOWN_BACKUP, testServices } from './test/services'
import { createIncomingShareStore } from './incoming-share/store'
import type { IncomingShare } from './incoming-share/types'

const ACCOUNT = '6b53f7f0-0000-4000-8000-000000000001'
const ROOM = '!room:hs'
const ORIGINAL_STANDALONE = (navigator as Navigator & { standalone?: boolean })
  .standalone
const ORIGINAL_INNER_HEIGHT = window.innerHeight
const ACCOUNT_DTO: Account = {
  account_id: ACCOUNT,
  user_id: '@alice:example.org',
  homeserver_url: 'https://matrix.example.org',
  state: 'active',
  sync_state: 'ready',
  verified: true,
  backup: UNKNOWN_BACKUP,
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
}

const server = setupServer(
  ...spaceReadHandlers(TEST_BASE_URL),
  ...roomPageReadHandlers(TEST_BASE_URL),
  http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
    HttpResponse.json({ data: [ACCOUNT_DTO] }),
  ),
  http.get(`${TEST_BASE_URL}/v1/rooms`, () => HttpResponse.json({ data: [] })),
  http.get(`${TEST_BASE_URL}/v1/invites`, () =>
    HttpResponse.json({ data: [] }),
  ),
  http.get(`${TEST_BASE_URL}/v1/accounts/:accountId/verify`, () =>
    HttpResponse.json({ data: [] }),
  ),
  http.get(`${TEST_BASE_URL}/v1/status`, () =>
    HttpResponse.json({
      data: { backfill: { paused: false, free_bytes: 0, accounts: [] } },
    }),
  ),
  // Outbound read receipts + typing notices (ADR 0067/0068) fire from the room
  // read/compose choke points; accepted as no-ops by default.
  http.post(`${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/read`, () =>
    HttpResponse.json({ data: {} }),
  ),
  http.put(`${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/typing`, () =>
    HttpResponse.json({ data: {} }),
  ),
)
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
  server.resetHandlers()
  Object.defineProperty(window, 'visualViewport', {
    configurable: true,
    value: undefined,
  })
  Object.defineProperty(window, 'innerHeight', {
    configurable: true,
    value: ORIGINAL_INNER_HEIGHT,
  })
  document.documentElement.removeAttribute('style')
  Object.defineProperty(navigator, 'standalone', {
    configurable: true,
    value: ORIGINAL_STANDALONE,
  })
  history.replaceState(null, '', '/')
})
afterAll(() => server.close())

describe('App', () => {
  it('shows the pending shares entry and its badge only while the inbox has shares', async () => {
    const services = testServices()
    let records: IncomingShare[] = []
    const shares = createIncomingShareStore(
      {
        subscribe: () => () => {},
        call: async () => structuredClone(records) as never,
      },
      services.api,
      services.timelines,
    )
    services.incomingShares = shares
    render(<App services={services} />)
    expect(screen.queryByRole('link', { name: /^Pending shares/ })).toBeNull()
    records = Array.from({ length: 2 }, (_, index) => ({
      version: 1,
      id: `share-${index}`,
      createdAt: 1,
      session: 'fixture',
      text: 'Saved draft',
      files: [],
      importFailures: [],
      revision: 0,
      operation: { id: `operation-${index}`, state: 'ready' },
    }))
    await shares.refresh()
    const entry = await screen.findByRole('link', { name: 'Pending shares, 2' })
    expect(within(entry).getByText('2').className).toBe('topbar-count-badge')
    records = records.slice(1)
    await shares.refresh()
    await screen.findByRole('link', { name: 'Pending shares, 1' })
    records = []
    await shares.refresh()
    await waitFor(() =>
      expect(
        screen.queryByRole('link', { name: /^Pending shares/ }),
      ).toBeNull(),
    )
    shares.dispose()
  })

  it('keeps an unreadable pending inbox reachable with a warning badge', async () => {
    const services = testServices()
    let fail = true
    const shares = createIncomingShareStore(
      {
        subscribe: () => () => {},
        call: async () => {
          if (fail) throw new Error('unavailable')
          return [] as never
        },
      },
      services.api,
      services.timelines,
    )
    services.incomingShares = shares
    await shares.refresh()
    render(<App services={services} />)
    const entry = screen.getByRole('link', {
      name: 'Pending shares unavailable',
    })
    expect(within(entry).getByText('!').className).toBe('topbar-count-badge')
    fail = false
    await shares.refresh()
    await waitFor(() =>
      expect(
        screen.queryByRole('link', { name: /^Pending shares/ }),
      ).toBeNull(),
    )
    shares.sessionError.value = 'Sharing credentials are unavailable.'
    const credentialEntry = await screen.findByRole('link', {
      name: 'Sharing needs sign-in refresh',
    })
    expect(credentialEntry.getAttribute('title')).toContain(
      'Sharing credentials are unavailable',
    )
    await shares.refresh()
    expect(
      screen.getByRole('link', { name: 'Sharing needs sign-in refresh' }),
    ).toBeTruthy()
    expect(shares.unavailable.value).toBe(false)
    shares.dispose()
  })

  it('gates on the auth provider: signed out renders the login bootstrap', () => {
    const services = testServices({ token: null })
    const { getByRole } = render(<App services={services} />)
    expect(getByRole('button', { name: 'Sign in' })).toBeTruthy()
  })

  function renderForTap() {
    let deliver: ((click: NotificationClick) => void) | null = null
    const services = testServices({
      platform: {
        onNotificationClick: (handler) => {
          deliver = handler
          return () => {}
        },
      },
    })
    installNotificationRouteHandlers()
    render(<App services={services} />)
    expect(deliver).not.toBeNull()
    return (eventId: string, threadRootId: string | null) => {
      deliver!({ accountId: ACCOUNT, roomId: ROOM, eventId, threadRootId })
    }
  }

  it('opens the room a notification tap names', async () => {
    const tap = renderForTap()
    tap('$evt', null)
    await waitFor(() =>
      expect(window.location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
      ),
    )
    expect(window.location.search).toBe('?event=%24evt')
  })

  it.each(['room', 'thread', 'discovered thread'])(
    'recovers a %s notification after both lookup and jump fail transiently',
    async (scope) => {
      const thread = scope !== 'room'
      const tap = renderForTap()
      const target = {
        account_id: ACCOUNT,
        room_id: ROOM,
        event_id: '$tap',
        relates_to: thread ? { rel_type: 'm.thread', event_id: '$root' } : null,
        origin_ts: 1234,
        arrival_order: 1,
        sender: '@bob:hs',
        type: 'm.room.message',
        body: 'target after resume',
        content: { msgtype: 'm.text', body: 'target after resume' },
      }
      let lookups = 0
      let jumps = 0
      server.use(
        http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/%24tap`, () =>
          ++lookups === 1
            ? HttpResponse.error()
            : HttpResponse.json({ data: target }),
        ),
        http.get(
          `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId${thread ? '/threads/:rootId' : ''}/timeline`,
          ({ request }) => {
            const jump =
              new URL(request.url).searchParams.get('at_ts') === '1234'
            if (jump && ++jumps === 1)
              return new HttpResponse(null, { status: 503 })
            return HttpResponse.json({
              data: { events: jump ? [target] : [], next_cursor: null },
            })
          },
        ),
      )
      tap('$tap', scope === 'thread' ? '$root' : null)
      await screen.findByText('target after resume', {}, { timeout: 2500 })
      expect(window.location.search).toBe(
        thread ? '?thread=%24root&event=%24tap' : '?event=%24tap',
      )
      expect([lookups, jumps]).toEqual([2, 2])
    },
  )

  it('opens the thread a reply notification names', async () => {
    const tap = renderForTap()
    tap('$reply', '$root')
    await waitFor(() =>
      expect(window.location.search).toBe('?thread=%24root&event=%24reply'),
    )
  })

  it('cancels the old lookup when another notification opens', async () => {
    const tap = renderForTap()
    let calls = 0
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/%24first`,
        () => {
          calls++
          return HttpResponse.error()
        },
      ),
    )
    tap('$first', null)
    await waitFor(() => expect(calls).toBe(1))
    tap('$second', null)
    await waitFor(() => expect(window.location.search).toBe('?event=%24second'))
    await new Promise((resolve) => setTimeout(resolve, 500))
    expect(calls).toBe(1)
  })

  it('signed in renders the shell with settings, brand home, and the room-list sidebar', async () => {
    const services = testServices()
    const { getByRole, queryByRole } = render(<App services={services} />)

    expect(queryByRole('button', { name: 'Sign in' })).toBeNull()
    expect(queryByRole('link', { name: 'Accounts' })).toBeNull()
    expect(queryByRole('link', { name: 'Rooms' })).toBeNull()
    expect(getByRole('link', { name: 'axon' }).getAttribute('href')).toBe('/')
    expect(getByRole('link', { name: 'Settings' })).toBeTruthy()
    await waitFor(() =>
      expect(getByRole('navigation', { name: 'Rooms' })).toBeTruthy(),
    )
  })

  it('lazy-loads the licenses page from its own chunk', async () => {
    history.replaceState(null, '', '/licenses')
    const { findByRole } = render(<App services={testServices()} />)
    expect(
      await findByRole('heading', { name: 'Open-source licenses' }),
    ).toBeTruthy()
  })

  it('groups connection with the brand and keeps utility actions together', () => {
    const { getByRole } = render(<App services={testServices()} />)
    const brand = getByRole('link', { name: 'axon' })
    const connection = getByRole('status', { name: /^WebSocket/ })
    const threads = getByRole('button', { name: 'Unread threads' })
    const search = getByRole('button', { name: 'Search messages' })
    const settings = getByRole('link', { name: 'Settings' })
    const help = getByRole('button', { name: 'Keyboard shortcuts' })

    expect(brand.parentElement).toBe(connection.parentElement)
    expect(threads.parentElement).toBe(search.parentElement)
    expect(search.parentElement).toBe(settings.parentElement)
    expect(settings.parentElement).toBe(help.parentElement)
    expect(threads.getAttribute('title')).toBe(
      'Unread threads (/unreadthreads)',
    )
    expect(search.getAttribute('title')).toBe(
      'Search messages (/search; / or Ctrl-Shift-F)',
    )
    expect(threads.compareDocumentPosition(search)).toBe(
      Node.DOCUMENT_POSITION_FOLLOWING,
    )
    expect(search.compareDocumentPosition(settings)).toBe(
      Node.DOCUMENT_POSITION_FOLLOWING,
    )
    expect(settings.compareDocumentPosition(help)).toBe(
      Node.DOCUMENT_POSITION_FOLLOWING,
    )
  })

  it('sits the connection indicator next to the room name in single-pane room view', async () => {
    vi.spyOn(window, 'matchMedia').mockImplementation(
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
    installRoomPageHandlers()
    history.replaceState(
      null,
      '',
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
    )
    const { container, getByRole } = render(<App services={testServices()} />)
    const title = await waitFor(() => {
      const button = container.querySelector('.topbar-room-title')
      expect(button).toBeTruthy()
      return button as HTMLElement
    })
    const connection = container.querySelector('.conn') as HTMLElement
    const threads = getByRole('button', { name: 'Unread threads' })
    expect(connection).toBeTruthy()
    expect(connection.getAttribute('title')).toMatch(/^WebSocket:/)

    expect(title.parentElement).toBe(connection.parentElement)
    expect(title.parentElement?.className).toBe('topbar-room-heading')
    expect(title.parentElement).not.toBe(threads.parentElement)
    expect(title.compareDocumentPosition(connection)).toBe(
      Node.DOCUMENT_POSITION_FOLLOWING,
    )
  })

  it('intercepts Matrix.to room links and joins them in the active account', async () => {
    installRoomPageHandlers()
    const joinedRoom = '!joined:hs'
    let joinBody: unknown = null
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`,
        async ({ request }) => {
          joinBody = await request.json()
          return HttpResponse.json({ data: { room_id: joinedRoom } })
        },
      ),
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: ACCOUNT_DTO.user_id,
              room_id: joinedRoom,
              name: 'Joined',
              canonical_alias: '#joined:hs',
              topic: null,
              last_activity_ts: 0,
            },
          ],
        }),
      ),
    )
    const services = testServices()
    render(<App services={services} />)
    await waitFor(() =>
      expect(services.accounts.accounts.value).toHaveLength(1),
    )
    const anchor = document.createElement('a')
    anchor.href = 'https://matrix.to/#/%23joined%3Ahs?via=hs'
    anchor.target = '_blank'
    anchor.textContent = 'Join'
    document.body.append(anchor)

    fireEvent.click(anchor)

    await waitFor(() =>
      expect(window.location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent(joinedRoom)}`,
      ),
    )
    expect(joinBody).toEqual({
      room_id_or_alias: '#joined:hs',
      server_names: ['hs'],
    })
    anchor.remove()
  })

  it('completes an OAuth callback delivered as a deep link', async () => {
    // A shell has no origin a browser can redirect to, so the code comes back
    // over the OS scheme rather than as a navigation to /oauth/callback.
    let deliver: ((url: URL) => void) | null = null
    const base = testServices()
    const completeOAuthRedirect = vi.fn<(url: URL) => Promise<{ ok: true }>>()
    completeOAuthRedirect.mockResolvedValue({ ok: true })
    const services = {
      ...base,
      auth: { ...base.auth, completeOAuthRedirect },
      platform: {
        ...base.platform,
        onDeepLink: (handler: (url: URL) => void) => {
          deliver = handler
          return () => {}
        },
      },
    }
    render(<App services={services} />)
    await waitFor(() => expect(deliver).not.toBeNull())

    deliver!(new URL('org.matrixaxon.axon:/oauth/callback?code=c1&state=s1'))

    expect(completeOAuthRedirect).toHaveBeenCalledOnce()
    expect(completeOAuthRedirect.mock.calls[0][0].toString()).toContain(
      'code=c1',
    )
  })

  it('ignores a deep link that is not the OAuth callback', async () => {
    // The same scheme carries anything else the OS routes here; handing an
    // unrelated URL to the exchange would burn the pending PKCE verifier.
    let deliver: ((url: URL) => void) | null = null
    const base = testServices()
    const completeOAuthRedirect = vi.fn<(url: URL) => Promise<{ ok: true }>>()
    completeOAuthRedirect.mockResolvedValue({ ok: true })
    const services = {
      ...base,
      auth: { ...base.auth, completeOAuthRedirect },
      platform: {
        ...base.platform,
        onDeepLink: (handler: (url: URL) => void) => {
          deliver = handler
          return () => {}
        },
      },
    }
    render(<App services={services} />)
    await waitFor(() => expect(deliver).not.toBeNull())

    deliver!(new URL('axon://room/!abc:example.org'))

    expect(completeOAuthRedirect).not.toHaveBeenCalled()
  })

  it('clears a failed callback error when another callback arrives', async () => {
    // The banner used to outlive the attempt it described: nothing ever reset
    // it, so a failure stayed on screen through the retry that followed.
    let deliver: ((url: URL) => void) | null = null
    const base = testServices()
    const completeOAuthRedirect =
      vi.fn<(url: URL) => Promise<OAuthCallbackResult>>()
    // The second attempt succeeds, which is what makes this pin the clearing
    // rather than a replacement: a second *failure* would overwrite the text
    // whether or not anything ever reset it.
    completeOAuthRedirect
      .mockResolvedValueOnce({ ok: false, message: 'state did not match' })
      .mockResolvedValueOnce({ ok: true })
    const services = {
      ...base,
      auth: { ...base.auth, completeOAuthRedirect },
      platform: {
        ...base.platform,
        onDeepLink: (handler: (url: URL) => void) => {
          deliver = handler
          return () => {}
        },
      },
    }
    // The banner lives on the signed-out screen; a signed-in graph renders
    // `Shell` instead and there is nothing to assert against.
    services.auth.clearToken()
    const { findByText, queryByText } = render(<App services={services} />)
    await waitFor(() => expect(deliver).not.toBeNull())

    deliver!(new URL('org.matrixaxon.axon:/oauth/callback?code=c1&state=s1'))
    expect(await findByText('state did not match')).toBeTruthy()

    deliver!(new URL('org.matrixaxon.axon:/oauth/callback?code=c2&state=s2'))
    await waitFor(() => expect(queryByText('state did not match')).toBeNull())
  })

  it('hands an external link to the platform when it has an opener', async () => {
    // In a packaged build an untouched external link navigates the *app
    // window* to that page, and the shell has no back button to return with —
    // the app is gone until restarted. Message bodies render arbitrary user
    // links, so this has to be caught centrally rather than per-component.
    const openExternal = vi.fn(() => Promise.resolve())
    const services = {
      ...testServices(),
      platform: { ...testServices().platform, openExternal },
    }
    render(<App services={services} />)
    await waitFor(() =>
      expect(services.accounts.accounts.value).toHaveLength(1),
    )
    const anchor = document.createElement('a')
    anchor.href = 'https://example.com/docs'
    anchor.target = '_blank'
    anchor.textContent = 'Docs'
    document.body.append(anchor)

    fireEvent.click(anchor)

    expect(openExternal).toHaveBeenCalledWith('https://example.com/docs')
    anchor.remove()
  })

  it('leaves links alone in a browser, where the anchor is already right', async () => {
    // `openExternal` is null there. Intercepting would break middle-click and
    // modifier-click, and `window.open` is banned repo-wide anyway.
    const services = testServices()
    expect(services.platform.openExternal).toBeNull()
    render(<App services={services} />)
    await waitFor(() =>
      expect(services.accounts.accounts.value).toHaveLength(1),
    )
    const anchor = document.createElement('a')
    anchor.href = 'https://example.com/docs'
    document.body.append(anchor)

    const event = new MouseEvent('click', { bubbles: true, cancelable: true })
    anchor.dispatchEvent(event)

    expect(event.defaultPrevented).toBe(false)
    anchor.remove()
  })

  it('leaves a trace when the link could not be opened', async () => {
    // A denied capability scope or an absent handler presents as a click that
    // does nothing. There is nothing to show the user — the click is already
    // prevented — but discarding the rejection left no record anywhere, which
    // is what the empty catch here used to do.
    const failure = new Error('could not open an external link (https://x)')
    const openExternal = vi.fn(() => Promise.reject(failure))
    const logged = vi.spyOn(console, 'error').mockImplementation(() => {})
    const services = {
      ...testServices(),
      platform: { ...testServices().platform, openExternal },
    }
    render(<App services={services} />)
    await waitFor(() =>
      expect(services.accounts.accounts.value).toHaveLength(1),
    )
    const anchor = document.createElement('a')
    anchor.href = 'https://example.com/docs'
    document.body.append(anchor)

    fireEvent.click(anchor)

    await waitFor(() => expect(logged).toHaveBeenCalledWith(failure))
    logged.mockRestore()
    anchor.remove()
  })

  it('takes a modified or middle click too, where there is no tab to open', async () => {
    // The browser's ctrl/cmd/shift click opens a tab or a window, which is why
    // the handler steps aside for it. The shell has neither: the same click
    // sends its only window to the page, and there is no back button to
    // return by. So there the click is the app's to answer, not the webview's.
    const openExternal = vi.fn(() => Promise.resolve())
    const services = {
      ...testServices(),
      platform: { ...testServices().platform, openExternal },
    }
    render(<App services={services} />)
    await waitFor(() =>
      expect(services.accounts.accounts.value).toHaveLength(1),
    )
    const anchor = document.createElement('a')
    anchor.href = 'https://example.com/docs'
    document.body.append(anchor)

    for (const modifier of [
      { ctrlKey: true },
      { metaKey: true },
      { shiftKey: true },
      { altKey: true },
    ]) {
      openExternal.mockClear()
      const event = new MouseEvent('click', {
        bubbles: true,
        cancelable: true,
        ...modifier,
      })
      anchor.dispatchEvent(event)
      expect(openExternal).toHaveBeenCalledWith('https://example.com/docs')
      expect(event.defaultPrevented).toBe(true)
    }

    // A middle click raises `auxclick`, never `click`.
    openExternal.mockClear()
    anchor.dispatchEvent(
      new MouseEvent('auxclick', {
        bubbles: true,
        cancelable: true,
        button: 1,
      }),
    )
    expect(openExternal).toHaveBeenCalledWith('https://example.com/docs')

    // A right click is a context menu, not a request to open anything.
    openExternal.mockClear()
    anchor.dispatchEvent(
      new MouseEvent('auxclick', {
        bubbles: true,
        cancelable: true,
        button: 2,
      }),
    )
    expect(openExternal).not.toHaveBeenCalled()
    anchor.remove()
  })

  it('leaves a modified click to the browser, which has a tab for it', async () => {
    // The other half of the pair: intercepting here would break the native
    // open-in-a-new-tab that a browser user is entitled to.
    const services = testServices()
    render(<App services={services} />)
    await waitFor(() =>
      expect(services.accounts.accounts.value).toHaveLength(1),
    )
    const anchor = document.createElement('a')
    anchor.href = 'https://example.com/docs'
    document.body.append(anchor)

    const event = new MouseEvent('click', {
      bubbles: true,
      cancelable: true,
      ctrlKey: true,
    })
    anchor.dispatchEvent(event)

    expect(event.defaultPrevented).toBe(false)
    anchor.remove()
  })

  it('does not treat a same-origin link as external', async () => {
    // Those are the client's own routes and must stay in-window.
    const openExternal = vi.fn(() => Promise.resolve())
    const services = {
      ...testServices(),
      platform: { ...testServices().platform, openExternal },
    }
    render(<App services={services} />)
    await waitFor(() =>
      expect(services.accounts.accounts.value).toHaveLength(1),
    )
    const anchor = document.createElement('a')
    anchor.href = '/settings'
    document.body.append(anchor)

    fireEvent.click(anchor)

    expect(openExternal).not.toHaveBeenCalled()
    anchor.remove()
  })

  it('intercepts matrix:room links and joins them in the active account', async () => {
    installRoomPageHandlers()
    const joinedRoom = '!joined:bostoncoop.net'
    let joinBody: unknown = null
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`,
        async ({ request }) => {
          joinBody = await request.json()
          return HttpResponse.json({ data: { room_id: joinedRoom } })
        },
      ),
    )
    const services = testServices()
    render(<App services={services} />)
    await waitFor(() =>
      expect(services.accounts.accounts.value).toHaveLength(1),
    )
    const anchor = document.createElement('a')
    anchor.href = 'matrix:room/a:bostoncoop.net'
    anchor.target = '_blank'
    anchor.textContent = 'Join'
    document.body.append(anchor)

    fireEvent.click(anchor)

    await waitFor(() =>
      expect(window.location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent(joinedRoom)}`,
      ),
    )
    expect(joinBody).toEqual({
      room_id_or_alias: '#a:bostoncoop.net',
      server_names: [],
    })
    anchor.remove()
  })

  it('surfaces clicked Matrix room-link join failures in the shell', async () => {
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`, () =>
        HttpResponse.json(
          {
            error: {
              code: 'forbidden',
              message: 'not invited',
            },
          },
          { status: 403 },
        ),
      ),
    )
    const services = testServices()
    const { container, findByText } = render(<App services={services} />)
    await waitFor(() =>
      expect(services.accounts.accounts.value).toHaveLength(1),
    )
    const anchor = document.createElement('a')
    anchor.href = 'matrix:room/private:hs'
    anchor.textContent = 'Join'
    document.body.append(anchor)

    fireEvent.click(anchor)

    expect(
      await findByText('Could not join #private:hs: not invited'),
    ).toBeTruthy()
    expect(container.querySelector('.shell-banner')).toBeTruthy()
    expect(window.location.pathname).toBe('/')
    anchor.remove()
  })

  it('does not throw when resolving room-entry account from a malformed route segment', () => {
    expect(() =>
      accountIdForRoomEntry('/%E0%A4%A/rooms/', [ACCOUNT_DTO], ACCOUNT),
    ).not.toThrow()
    expect(
      accountIdForRoomEntry('/%E0%A4%A/rooms/', [ACCOUNT_DTO], ACCOUNT),
    ).toBeNull()
  })

  it('asks before joining a matrix protocol-handler callback room', async () => {
    installRoomPageHandlers()
    const joinedRoom = '!joined:hs'
    let joinBody: unknown = null
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`,
        async ({ request }) => {
          joinBody = await request.json()
          return HttpResponse.json({ data: { room_id: joinedRoom } })
        },
      ),
    )
    history.replaceState(
      null,
      '',
      '/?matrix=matrix%3Ar%2Fjoined%253Ahs%3Fvia%3Dhs',
    )

    const { findByRole } = render(<App services={testServices()} />)

    const dialog = await findByRole('dialog', { name: 'Join room?' })
    expect(dialog.textContent).toContain('#joined:hs')
    expect(window.location.search).toBe('')
    expect(joinBody).toBeNull()

    fireEvent.click(within(dialog).getByRole('button', { name: 'Join' }))

    await waitFor(() =>
      expect(window.location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent(joinedRoom)}`,
      ),
    )
    expect(joinBody).toEqual({
      room_id_or_alias: '#joined:hs',
      server_names: ['hs'],
    })
    expect(window.location.search).toBe('')
  })

  it('asks before joining a Matrix.to callback room link', async () => {
    installRoomPageHandlers()
    const joinedRoom = '!joined:hs'
    let joinBody: unknown = null
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`,
        async ({ request }) => {
          joinBody = await request.json()
          return HttpResponse.json({ data: { room_id: joinedRoom } })
        },
      ),
    )
    history.replaceState(
      null,
      '',
      `/?matrixLink=${encodeURIComponent('https://matrix.to/#/%23joined%3Ahs?via=hs')}`,
    )

    const { findByRole } = render(<App services={testServices()} />)

    const dialog = await findByRole('dialog', { name: 'Join room?' })
    expect(dialog.textContent).toContain('#joined:hs')
    expect(window.location.search).toBe('')
    expect(joinBody).toBeNull()

    fireEvent.click(within(dialog).getByRole('button', { name: 'Join' }))

    await waitFor(() =>
      expect(window.location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent(joinedRoom)}`,
      ),
    )
    expect(joinBody).toEqual({
      room_id_or_alias: '#joined:hs',
      server_names: ['hs'],
    })
    expect(window.location.search).toBe('')
  })

  it('previews a room-ID link from /discovery once it is eligible and available', async () => {
    installRoomPageHandlers()
    const reads: string[] = []
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/discovery`,
        ({ params }) => {
          reads.push(decodeURIComponent(String(params.roomId)))
          return HttpResponse.json({
            data: roomDiscovery('!unjoined:hs', {
              discovered: discoveredRoom({ name: 'Salmon count' }),
            }),
          })
        },
      ),
    )
    history.replaceState(
      null,
      '',
      `/?matrixLink=${encodeURIComponent('https://matrix.to/#/%21unjoined%3Ahs?via=hs')}`,
    )
    const { findByRole } = render(<App services={testServices()} />)
    const dialog = await findByRole('dialog', { name: 'Join room?' })
    const preview = await within(dialog).findByRole('region', {
      name: 'Room preview',
    })
    expect(preview.textContent).toContain('Salmon count')
    expect(preview.textContent).toContain('From space directory · updated')
    expect(reads).toEqual(['!unjoined:hs'])
  })

  it('keeps the plain prompt for an ineligible room ID and never probes an alias', async () => {
    installRoomPageHandlers()
    const reads: string[] = []
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/discovery`,
        ({ params }) => {
          reads.push(decodeURIComponent(String(params.roomId)))
          return HttpResponse.json({
            data: roomDiscovery('!stranger:hs', {
              eligible: false,
              discovered: null,
            }),
          })
        },
      ),
    )
    history.replaceState(
      null,
      '',
      `/?matrixLink=${encodeURIComponent('https://matrix.to/#/%21stranger%3Ahs?via=hs')}`,
    )
    const first = render(<App services={testServices()} />)
    const dialog = await first.findByRole('dialog', { name: 'Join room?' })
    await waitFor(() => expect(reads).toEqual(['!stranger:hs']))
    expect(
      within(dialog).queryByRole('region', { name: 'Room preview' }),
    ).toBeNull()
    first.unmount()

    history.replaceState(
      null,
      '',
      '/?matrix=matrix%3Ar%2Fjoined%253Ahs%3Fvia%3Dhs',
    )
    const second = render(<App services={testServices()} />)
    await second.findByRole('dialog', { name: 'Join room?' })
    expect(reads).toEqual(['!stranger:hs'])
  })

  it('opens an already-joined matrix protocol-handler callback room without confirmation', async () => {
    installRoomPageHandlers()
    const joinedRoom = '!joined:hs'
    let joined = false
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: ACCOUNT_DTO.user_id,
              room_id: joinedRoom,
              name: 'Joined',
              canonical_alias: '#joined:hs',
              topic: null,
              last_activity_ts: 0,
            },
          ],
        }),
      ),
      http.post(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`, () => {
        joined = true
        return HttpResponse.json({ data: { room_id: joinedRoom } })
      }),
    )
    history.replaceState(
      null,
      '',
      '/?matrix=matrix%3Ar%2Fjoined%253Ahs%3Fvia%3Dhs',
    )

    const { queryByRole } = render(<App services={testServices()} />)

    await waitFor(() =>
      expect(window.location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent(joinedRoom)}`,
      ),
    )
    expect(queryByRole('dialog', { name: 'Join room?' })).toBeNull()
    expect(joined).toBe(false)
    expect(window.location.search).toBe('')
  })

  it('opens an already-joined protocol-handler room under a base path, once', async () => {
    installRoomPageHandlers()
    const joinedRoom = '!joined:hs'
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: ACCOUNT_DTO.user_id,
              room_id: joinedRoom,
              name: 'Joined',
              canonical_alias: '#joined:hs',
              topic: null,
              last_activity_ts: 0,
            },
          ],
        }),
      ),
    )
    setAppBaseForTests('/axon')
    try {
      history.replaceState(
        null,
        '',
        '/axon/?matrix=matrix%3Ar%2Fjoined%253Ahs%3Fvia%3Dhs',
      )

      render(<App services={testServices()} />)

      // ADR 0144 § 4: the base once, never `/axon/axon/...`.
      await waitFor(() =>
        expect(window.location.pathname).toBe(
          `/axon/${ACCOUNT}/rooms/${encodeURIComponent(joinedRoom)}`,
        ),
      )
      expect(window.location.search).toBe('')
    } finally {
      setAppBaseForTests(null)
    }
  })

  it('opens an already-joined Matrix.to callback room without confirmation', async () => {
    installRoomPageHandlers()
    const joinedRoom = '!joined:hs'
    let joined = false
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: ACCOUNT_DTO.user_id,
              room_id: joinedRoom,
              name: 'Joined',
              canonical_alias: '#joined:hs',
              topic: null,
              last_activity_ts: 0,
            },
          ],
        }),
      ),
      http.post(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`, () => {
        joined = true
        return HttpResponse.json({ data: { room_id: joinedRoom } })
      }),
    )
    history.replaceState(
      null,
      '',
      `/?matrixLink=${encodeURIComponent('https://matrix.to/#/%23joined%3Ahs?via=hs')}`,
    )

    const { queryByRole } = render(<App services={testServices()} />)

    await waitFor(() =>
      expect(window.location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent(joinedRoom)}`,
      ),
    )
    expect(queryByRole('dialog', { name: 'Join room?' })).toBeNull()
    expect(joined).toBe(false)
    expect(window.location.search).toBe('')
  })

  it('cancels a matrix protocol-handler callback without joining', async () => {
    let joined = false
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`, () => {
        joined = true
        return HttpResponse.json({ data: { room_id: '!joined:hs' } })
      }),
    )
    history.replaceState(null, '', '/?matrix=matrix%3Ar%2Fjoined%253Ahs')

    const { findByRole, queryByRole } = render(
      <App services={testServices()} />,
    )

    const dialog = await findByRole('dialog', { name: 'Join room?' })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))

    await waitFor(() =>
      expect(queryByRole('dialog', { name: 'Join room?' })).toBeNull(),
    )
    expect(joined).toBe(false)
    expect(window.location.pathname).toBe('/')
    expect(window.location.search).toBe('')
  })

  it('opens the unread-thread drawer from the topbar count', async () => {
    const services = testServices()
    services.threadUnread.recordLiveEvent(
      {
        account_id: ACCOUNT,
        room_id: ROOM,
        event_id: '$reply',
        sender: '@alice:example.org',
        origin_ts: 200,
        arrival_order: 200,
        type: 'm.room.message',
        body: 'thread reply',
        relates_to: { rel_type: 'm.thread', event_id: '$root' },
      } as unknown as EventDto,
      { roomTitle: 'Ops', rootPreview: 'root body' },
    )
    const { findByRole, findByText, getByRole } = render(
      <App services={services} />,
    )

    fireEvent.click(getByRole('button', { name: 'Unread threads, 1' }))
    await findByRole('dialog', { name: 'Unread threads' })
    expect(await findByText('Ops')).toBeTruthy()
    expect(await findByText('root body')).toBeTruthy()
    expect(await findByText('thread reply')).toBeTruthy()
  })

  it('takes a thread off the topbar when its room turns out to be a pack room (ADR 0156)', async () => {
    let release = () => {}
    const held = new Promise<void>((resolve) => {
      release = resolve
    })
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, async () => {
        await held
        return HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: ACCOUNT_DTO.user_id,
              room_id: ROOM,
              name: 'Packs',
              room_type: 'com.beeper.image_pack',
              last_activity_ts: 0,
            },
          ],
        })
      }),
    )
    const services = testServices()
    services.threadUnread.recordLiveEvent(
      {
        account_id: ACCOUNT,
        room_id: ROOM,
        event_id: '$reply',
        sender: '@alice:example.org',
        origin_ts: 200,
        arrival_order: 200,
        type: 'm.room.message',
        body: 'thread reply',
        relates_to: { rel_type: 'm.thread', event_id: '$root' },
      } as unknown as EventDto,
      { roomTitle: ROOM },
    )
    const { findByRole, queryByText } = render(<App services={services} />)
    fireEvent.click(await findByRole('button', { name: 'Unread threads, 1' }))
    await findByRole('dialog', { name: 'Unread threads' })
    expect(queryByText('thread reply')).toBeTruthy()

    release()
    await waitFor(() => expect(queryByText('thread reply')).toBeNull())
    expect(services.threadUnread.count.value).toBe(0)
  })

  it('tracks the visual viewport for iOS keyboard accessory panning', async () => {
    const listeners = new Map<string, EventListener>()
    const viewport = {
      offsetTop: 42,
      offsetLeft: 3,
      width: 1024,
      height: 620,
      addEventListener: vi.fn((type: string, listener: EventListener) => {
        listeners.set(type, listener)
      }),
      removeEventListener: vi.fn(),
    } as unknown as VisualViewport
    Object.defineProperty(window, 'visualViewport', {
      configurable: true,
      value: viewport,
    })

    const { unmount } = render(<App services={testServices()} />)

    await waitFor(() =>
      expect(
        document.documentElement.style.getPropertyValue('--app-viewport-top'),
      ).toBe('42px'),
    )
    expect(
      document.documentElement.style.getPropertyValue('--app-viewport-left'),
    ).toBe('3px')
    expect(
      document.documentElement.style.getPropertyValue('--app-viewport-width'),
    ).toBe('1024px')
    expect(
      document.documentElement.style.getPropertyValue('--app-viewport-height'),
    ).toBe('620px')

    Object.assign(viewport, { offsetTop: 84, height: 580 })
    listeners.get('resize')?.(new Event('resize'))

    expect(
      document.documentElement.style.getPropertyValue('--app-viewport-top'),
    ).toBe('84px')
    expect(
      document.documentElement.style.getPropertyValue('--app-viewport-height'),
    ).toBe('580px')

    unmount()
    expect(
      document.documentElement.style.getPropertyValue('--app-viewport-top'),
    ).toBe('')
  })

  it('refills the viewport when the keyboard leaves with the focused element', async () => {
    // The mobile half-height shell: the keyboard shrinks the visual viewport,
    // then a state change (leaving a thread, following a link) unmounts the
    // focused composer. iOS dismisses the keyboard without firing a viewport
    // `resize`, so the shell must not stay pinned to the keyboard-up height.
    const listeners = new Map<string, EventListener>()
    const viewport = {
      offsetTop: 0,
      offsetLeft: 0,
      width: 390,
      height: 800,
      scale: 1,
      addEventListener: vi.fn((type: string, listener: EventListener) => {
        listeners.set(type, listener)
      }),
      removeEventListener: vi.fn(),
    } as unknown as VisualViewport
    Object.defineProperty(window, 'visualViewport', {
      configurable: true,
      value: viewport,
    })
    Object.defineProperty(window, 'innerHeight', {
      configurable: true,
      value: 800,
    })

    const composer = document.createElement('textarea')
    document.body.appendChild(composer)
    render(<App services={testServices()} />)
    await waitFor(() =>
      expect(
        document.documentElement.style.getPropertyValue(
          '--app-viewport-height',
        ),
      ).toBe('800px'),
    )

    // Keyboard up over a focused field: the shrunken height is honoured.
    composer.focus()
    Object.assign(viewport, { height: 380 })
    listeners.get('resize')?.(new Event('resize'))
    expect(
      document.documentElement.style.getPropertyValue('--app-viewport-height'),
    ).toBe('380px')

    // The state change takes the focused field away. No `resize` follows, and
    // the visual viewport still reports the keyboard-up height.
    composer.dispatchEvent(new FocusEvent('focusout', { bubbles: true }))
    composer.remove()

    await waitFor(() =>
      expect(
        document.documentElement.style.getPropertyValue(
          '--app-viewport-height',
        ),
      ).toBe(''),
    )
    // Cleared, so `.shell` falls back to `100dvh` and fills the screen again.
    expect(
      document.documentElement.style.getPropertyValue('--app-viewport-top'),
    ).toBe('')
  })

  it('flags the soft keyboard so the bottom inset stops being paid', async () => {
    const listeners = new Map<string, EventListener>()
    const viewport = {
      offsetTop: 0,
      offsetLeft: 0,
      width: 440,
      height: 956,
      scale: 1,
      addEventListener: vi.fn((type: string, listener: EventListener) => {
        listeners.set(type, listener)
      }),
      removeEventListener: vi.fn(),
    } as unknown as VisualViewport
    Object.defineProperty(window, 'visualViewport', {
      configurable: true,
      value: viewport,
    })
    Object.defineProperty(window, 'innerHeight', {
      configurable: true,
      value: 956,
    })
    const root = document.documentElement

    const composer = document.createElement('textarea')
    document.body.appendChild(composer)
    const { unmount } = render(<App services={testServices()} />)
    await waitFor(() =>
      expect(root.style.getPropertyValue('--app-viewport-height')).toBe(
        '956px',
      ),
    )
    expect(root.dataset.keyboard).toBeUndefined()

    try {
      // A hardware keyboard's shortcut bar: focused, slightly shorter, and the
      // home indicator is still showing — keep the inset.
      composer.focus()
      Object.assign(viewport, { height: 900 })
      listeners.get('resize')?.(new Event('resize'))
      expect(root.dataset.keyboard).toBeUndefined()

      // The soft keyboard, first as WebKit reports it for a frame (layout
      // viewport still full height)...
      Object.assign(viewport, { height: 541 })
      listeners.get('resize')?.(new Event('resize'))
      expect(root.dataset.keyboard).toBe('open')

      // ...then settled, with the layout viewport shrunk to match. Measured on
      // an iPhone 18 Pro Max in the shell: `vvH=541 innerH=541`. Comparing
      // against `innerHeight` lost the keyboard here and put the 34pt inset
      // back under the composer.
      Object.defineProperty(window, 'innerHeight', {
        configurable: true,
        value: 541,
      })
      Object.assign(viewport, { offsetTop: 415 })
      listeners.get('resize')?.(new Event('resize'))
      expect(root.dataset.keyboard).toBe('open')

      // Dismissed.
      composer.blur()
      Object.defineProperty(window, 'innerHeight', {
        configurable: true,
        value: 956,
      })
      Object.assign(viewport, { height: 956, offsetTop: 0 })
      listeners.get('resize')?.(new Event('resize'))
      expect(root.dataset.keyboard).toBeUndefined()

      // And never left behind by an unmount mid-keyboard.
      composer.focus()
      Object.assign(viewport, { height: 541 })
      listeners.get('resize')?.(new Event('resize'))
      expect(root.dataset.keyboard).toBe('open')
      unmount()
      expect(root.dataset.keyboard).toBeUndefined()
    } finally {
      composer.remove()
    }
  })

  it('still sees the keyboard after rotating while typing', async () => {
    // The first reading at the new width is already keyboard-short. Seeded
    // from itself, the resting height would be that short reading, and the
    // keyboard would go unseen at this width for the rest of the session.
    const listeners = new Map<string, EventListener>()
    const viewport = {
      offsetTop: 0,
      offsetLeft: 0,
      width: 440,
      height: 956,
      scale: 1,
      addEventListener: vi.fn((type: string, listener: EventListener) => {
        listeners.set(type, listener)
      }),
      removeEventListener: vi.fn(),
    } as unknown as VisualViewport
    Object.defineProperty(window, 'visualViewport', {
      configurable: true,
      value: viewport,
    })
    const setInnerHeight = (value: number) =>
      Object.defineProperty(window, 'innerHeight', {
        configurable: true,
        value,
      })
    setInnerHeight(956)
    // iOS reports the screen in portrait whatever the orientation.
    Object.defineProperty(window.screen, 'width', {
      configurable: true,
      value: 440,
    })
    Object.defineProperty(window.screen, 'height', {
      configurable: true,
      value: 956,
    })
    const root = document.documentElement

    const composer = document.createElement('textarea')
    document.body.appendChild(composer)
    const { unmount } = render(<App services={testServices()} />)
    try {
      composer.focus()
      Object.assign(viewport, { height: 541 })
      setInnerHeight(541)
      listeners.get('resize')?.(new Event('resize'))
      expect(root.dataset.keyboard).toBe('open')

      // Rotated to landscape with the composer still focused: 956 wide, and
      // the keyboard leaves ~200 of the 440 the screen has on this axis.
      Object.assign(viewport, { width: 956, height: 200 })
      setInnerHeight(200)
      listeners.get('resize')?.(new Event('resize'))
      expect(root.dataset.keyboard).toBe('open')

      // Keyboard dismissed in landscape: the full 440, no flag.
      composer.blur()
      Object.assign(viewport, { height: 440 })
      setInnerHeight(440)
      listeners.get('resize')?.(new Event('resize'))
      expect(root.dataset.keyboard).toBeUndefined()
    } finally {
      unmount()
      composer.remove()
      // Back to the prototype's getters.
      delete (window.screen as unknown as Record<string, unknown>).width
      delete (window.screen as unknown as Record<string, unknown>).height
    }
  })

  it('keeps tracking a pinch-zoomed viewport with nothing focused', async () => {
    // Same shape as the stale case but legitimately short: zoomed in, so the
    // shell must keep following the visible area instead of snapping back.
    const viewport = {
      offsetTop: 30,
      offsetLeft: 12,
      width: 200,
      height: 400,
      scale: 2,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    } as unknown as VisualViewport
    Object.defineProperty(window, 'visualViewport', {
      configurable: true,
      value: viewport,
    })
    Object.defineProperty(window, 'innerHeight', {
      configurable: true,
      value: 800,
    })

    render(<App services={testServices()} />)
    await waitFor(() =>
      expect(
        document.documentElement.style.getPropertyValue(
          '--app-viewport-height',
        ),
      ).toBe('400px'),
    )
    expect(
      document.documentElement.style.getPropertyValue('--app-viewport-top'),
    ).toBe('30px')
  })

  it('leaves a spurious page scroll alone rather than snapping it back', async () => {
    // `html`/`body`/`#app` declare the page itself never scrolls — `.timeline`
    // is the one scrollable region. iOS Safari's own focused-element-visible
    // heuristic does not know that: it can nudge the *document's* scroll
    // position while a fixed/sticky composer holds focus and the reader drags
    // inside the timeline, dragging everything positioned off
    // `--app-viewport-top` (the composer included) away from the keyboard.
    const viewport = {
      offsetTop: 0,
      offsetLeft: 0,
      width: 390,
      height: 460,
      scale: 1,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    } as unknown as VisualViewport
    Object.defineProperty(window, 'visualViewport', {
      configurable: true,
      value: viewport,
    })
    const scrollTo = vi.spyOn(window, 'scrollTo').mockImplementation(() => {})

    const services = testServices()
    render(<App services={services} />)
    await waitFor(() =>
      expect(
        document.documentElement.style.getPropertyValue(
          '--app-viewport-height',
        ),
      ).toBe('460px'),
    )

    Object.defineProperty(window, 'scrollX', {
      configurable: true,
      value: 48,
    })
    Object.defineProperty(window, 'scrollY', {
      configurable: true,
      value: 120,
    })
    window.dispatchEvent(new Event('scroll'))

    // The correction was removed (experiment recorded in AGENTS.md): it moved
    // `visualViewport.offsetTop`, which is what the shell is positioned from,
    // so it fought Safari every frame and *was* the jitter.
    expect(scrollTo).not.toHaveBeenCalled()
  })

  it('reserves the standalone iOS keyboard accessory strip while editing', async () => {
    vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue(
      'Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)',
    )
    vi.spyOn(window, 'matchMedia').mockImplementation(
      (query: string) =>
        ({
          media: query,
          matches: query === '(display-mode: standalone)',
          onchange: null,
          addListener: () => {},
          removeListener: () => {},
          addEventListener: () => {},
          removeEventListener: () => {},
          dispatchEvent: () => false,
        }) as MediaQueryList,
    )
    Object.defineProperty(navigator, 'standalone', {
      configurable: true,
      value: true,
    })

    const { unmount } = render(<App services={testServices()} />)
    const textarea = document.createElement('textarea')
    document.body.append(textarea)

    await waitFor(() =>
      expect(
        document.documentElement.style.getPropertyValue(
          '--app-standalone-composer-bottom-padding',
        ),
      ).toBe('4px'),
    )

    textarea.focus()
    await waitFor(() =>
      expect(
        document.documentElement.style.getPropertyValue(
          '--app-keyboard-accessory-inset',
        ),
      ).toBe('4px'),
    )

    textarea.blur()
    await waitFor(() =>
      expect(
        document.documentElement.style.getPropertyValue(
          '--app-keyboard-accessory-inset',
        ),
      ).toBe(''),
    )

    unmount()
    textarea.remove()
    expect(
      document.documentElement.style.getPropertyValue(
        '--app-keyboard-accessory-inset',
      ),
    ).toBe('')
    expect(
      document.documentElement.style.getPropertyValue(
        '--app-standalone-composer-bottom-padding',
      ),
    ).toBe('')
  })

  it('takes a signed-in user with no accounts to the add-account interface', async () => {
    server.use(
      http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    const services = testServices()
    const { findByText, getByRole, queryByRole } = render(
      <App services={services} />,
    )

    expect(await findByText('No accounts yet — add one below.')).toBeTruthy()
    expect(getByRole('heading', { name: 'Accounts' })).toBeTruthy()
    expect(getByRole('button', { name: 'Log in' })).toBeTruthy()
    expect(getByRole('tab', { name: 'Sign in with QR code' })).toBeTruthy()
    expect(queryByRole('heading', { name: 'Theme' })).toBeNull()
    expect(queryByRole('heading', { name: 'Rooms' })).toBeNull()
    expect(window.location.pathname).toBe('/settings/accounts')
  })

  it('keeps a signed-in user with no active account in the Accounts portal', async () => {
    server.use(
      http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
        HttpResponse.json({
          data: [{ ...ACCOUNT_DTO, state: 'deactivated', verified: null }],
        }),
      ),
    )
    history.replaceState(null, '', '/settings')

    const { findByRole, queryByRole } = render(
      <App services={testServices()} />,
    )

    await waitFor(() =>
      expect(window.location.pathname).toBe('/settings/accounts'),
    )
    expect(await findByRole('heading', { name: 'Accounts' })).toBeTruthy()
    await waitFor(() =>
      expect(queryByRole('heading', { name: 'Theme' })).toBeNull(),
    )
  })

  it('sign out drops back to the login bootstrap', async () => {
    installAccountsPageHandlers()
    const services = testServices()
    history.replaceState(null, '', '/settings/accounts')
    const { findByRole } = render(<App services={services} />)

    const signOut = await findByRole('button', { name: 'Sign out' })
    signOut.click()

    expect(await findByRole('button', { name: 'Sign in' })).toBeTruthy()
    expect(services.auth.signedIn.value).toBe(false)
  })

  it.each(['/settings', ...SETTINGS_PAGES.map(settingsPagePath)])(
    'Escape returns from %s to the room list',
    async (path) => {
      const services = testServices()
      history.replaceState(null, '', path)
      const { findByRole } = render(<App services={services} />)

      expect(await findByRole('heading', { name: 'Settings' })).toBeTruthy()
      fireEvent.keyDown(document.body, { key: 'Escape' })

      await waitFor(() => expect(window.location.pathname).toBe('/'))
    },
  )

  it('opens Accounts from the Settings tabs, with the room list still beside it', async () => {
    installAccountsPageHandlers()
    history.replaceState(null, '', '/settings')
    const { container, findByRole } = render(<App services={testServices()} />)

    const tabs = await findByRole('navigation', { name: 'Settings' })
    fireEvent.click(within(tabs).getByRole('link', { name: 'Accounts' }))

    expect(await findByRole('heading', { name: 'Add account' })).toBeTruthy()
    expect(window.location.pathname).toBe('/settings/accounts')
    expect(container.querySelector('.shell-body')!.className).toContain(
      'mode-room-entry',
    )
    expect(
      within(tabs)
        .getByRole('link', { name: 'Accounts' })
        .getAttribute('aria-current'),
    ).toBe('page')
  })

  // ADR 0148 § 4: the first-run rule and the `/accounts` redirect must land
  // once on Settings → Accounts with the query intact, whichever runs first.
  it.each([
    ['an active account', 'active'],
    ['no active account', 'deactivated'],
  ] as const)(
    'carries /accounts?recover=… to Settings → Accounts with %s',
    async (_, state) => {
      installAccountsPageHandlers()
      server.use(
        http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
          HttpResponse.json({ data: [{ ...ACCOUNT_DTO, state }] }),
        ),
      )
      history.replaceState(null, '', `/accounts?recover=${ACCOUNT}`)
      const length = history.length

      const { findByLabelText } = render(<App services={testServices()} />)

      await waitFor(() =>
        expect(window.location.pathname).toBe('/settings/accounts'),
      )
      expect(window.location.search).toBe(`?recover=${ACCOUNT}`)
      if (state === 'active') {
        // The recovery form opens on the account the link names.
        expect(await findByLabelText('Recovery key')).toBeTruthy()
      }
      // Replaced, not pushed: Back does not return to `/accounts`.
      expect(history.length).toBe(length)
    },
  )

  it('carries /accounts?recover=… across when first run is already holding the user', async () => {
    // The race the § 4 exemption exists for: the account list has loaded, so
    // the first-run rule is armed when `/accounts` is reached in the app.
    server.use(
      http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
        HttpResponse.json({
          data: [{ ...ACCOUNT_DTO, state: 'deactivated', verified: null }],
        }),
      ),
    )
    history.replaceState(null, '', '/settings/accounts')
    const services = testServices()
    render(<App services={services} />)
    await waitFor(() => expect(services.accounts.loading.value).toBe(false))

    const anchor = document.createElement('a')
    anchor.href = `/accounts?recover=${ACCOUNT}`
    document.body.append(anchor)
    fireEvent.click(anchor)
    anchor.remove()

    await waitFor(() =>
      expect(window.location.pathname).toBe('/settings/accounts'),
    )
    expect(window.location.search).toBe(`?recover=${ACCOUNT}`)
  })

  it('drops the query of a page first run would not show', async () => {
    server.use(
      http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    history.replaceState(null, '', '/settings/advanced?x=1')

    render(<App services={testServices()} />)

    await waitFor(() =>
      expect(window.location.pathname).toBe('/settings/accounts'),
    )
    expect(window.location.search).toBe('')
  })

  it('keeps first run full width, with no way to the other Settings pages', async () => {
    server.use(
      http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    history.replaceState(null, '', '/settings/accounts')
    const { container, findByText, queryByRole } = render(
      <App services={testServices()} />,
    )

    expect(await findByText('No accounts yet — add one below.')).toBeTruthy()
    expect(container.querySelector('.shell-body')!.className).toContain(
      'mode-utility',
    )
    expect(queryByRole('navigation', { name: 'Settings' })).toBeNull()

    // Escape has nowhere to go: `/` would send the user straight back. The
    // shell's handler calls `preventDefault` when it acts.
    expect(fireEvent.keyDown(document.body, { key: 'Escape' })).toBe(true)
    expect(window.location.pathname).toBe('/settings/accounts')
  })

  it('completes an OAuth callback and renders the signed-in shell', async () => {
    server.use(
      http.post(`${TEST_BASE_URL}/v1/oauth/token`, () =>
        HttpResponse.json({
          access_token: 'oauth-access',
          token_type: 'Bearer',
          expires_in: 3600,
          refresh_token: 'oauth-refresh',
        }),
      ),
    )
    const pendingStorage = memoryStorage({
      'axon.oauth.pending': JSON.stringify({
        state: 'state-123',
        codeVerifier: 'verifier-123',
        provider: 'google',
        redirectUri: 'http://localhost:3000/oauth/callback',
        createdAt: Date.now(),
      }),
    })
    const services = testServices({ token: null, pendingStorage })
    history.replaceState(
      null,
      '',
      '/oauth/callback?code=code-1&state=state-123',
    )

    const { findByRole } = render(<App services={services} />)

    expect(await findByRole('navigation', { name: 'Rooms' })).toBeTruthy()
    expect(services.auth.signedIn.value).toBe(true)
  })

  it('redeems a callback while signed in and returns where it was sent from', async () => {
    // The sign-in a credential change asked for (ADR 0109): a session already
    // exists, and the code must still be redeemed rather than routed as a page.
    let redeemed = 0
    server.use(
      http.post(`${TEST_BASE_URL}/v1/oauth/token`, () => {
        redeemed += 1
        return HttpResponse.json({
          access_token: 'fresh-access',
          token_type: 'Bearer',
          expires_in: 3600,
          refresh_token: 'fresh-refresh',
        })
      }),
    )
    const pendingStorage = memoryStorage({
      'axon.oauth.pending': JSON.stringify({
        state: 'state-123',
        codeVerifier: 'verifier-123',
        provider: 'google',
        redirectUri: 'http://localhost:3000/oauth/callback',
        createdAt: Date.now(),
        returnTo: '/settings/accounts',
      }),
    })
    const storage = memoryStorage({
      'axon.oauth.session': JSON.stringify({
        accessToken: 'old-access',
        refreshToken: 'old-refresh',
        expiresAt: Date.now() + 3_600_000,
        provider: 'google',
      }),
    })
    const services = testServices({ token: null, storage, pendingStorage })
    history.replaceState(
      null,
      '',
      '/oauth/callback?code=code-1&state=state-123',
    )

    const { findByRole } = render(<App services={services} />)

    expect(await findByRole('heading', { name: 'Settings' })).toBeTruthy()
    expect(window.location.pathname).toBe('/settings/accounts')
    expect(redeemed).toBe(1)
    expect(await services.auth.getToken()).toBe('fresh-access')
  })

  it.each(['desktop deep link', 'browser redirect'])(
    'resumes reset review after Axon sign-in by %s',
    async (handoff) => {
      installAccountsPageHandlers()
      const calls: { body: unknown; bearer: string | null }[] = []
      const recovery = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/encryption/recovery`
      let checks = 0
      server.use(
        http.get(
          `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/backup/coverage`,
          () =>
            HttpResponse.json({
              data: {
                revision: `check-${++checks}`,
                outcome: 'no_backup',
                complete: true,
                versions_complete: true,
                can_import: false,
                versions: [],
              },
            }),
        ),
        http.get(`${TEST_BASE_URL}/v1/oauth/providers`, () =>
          HttpResponse.json({ providers: ['google'] }),
        ),
        http.post(`${TEST_BASE_URL}/v1/oauth/token`, () =>
          HttpResponse.json({
            access_token: 'fresh-access',
            token_type: 'Bearer',
            expires_in: 3600,
            refresh_token: 'fresh-refresh',
          }),
        ),
        http.post(recovery, async ({ request }) => {
          const body = (await request.json()) as { action: string }
          calls.push({ body, bearer: request.headers.get('authorization') })
          if (calls.length === 1) {
            return HttpResponse.json(
              {
                error: {
                  code: 'recent_sign_in_required',
                  message: 'Sign in again',
                },
              },
              { status: 403 },
            )
          }
          return HttpResponse.json({
            data:
              body.action === 'cancel'
                ? { status: 'cancelled' }
                : { status: 'confirm_reset', flow_id: 'reset-flow' },
          })
        }),
      )
      const pendingStorage = memoryStorage()
      const storage = memoryStorage({
        'axon.oauth.session': JSON.stringify({
          accessToken: 'old-access',
          refreshToken: 'old-refresh',
          expiresAt: Date.now() + 3_600_000,
          provider: 'google',
        }),
      })
      const navigate = vi.fn<(url: string) => void>()
      let deliver: ((url: URL) => void) | undefined
      const options = { token: null, storage, pendingStorage, navigate }
      const services = testServices({
        ...options,
        oauthProviders: [{ provider: 'google', label: 'Google' }],
        platform: {
          onDeepLink(handler) {
            deliver = handler
            return () => {}
          },
        },
      })
      const returnTo = `/settings/accounts?resetRecovery=${ACCOUNT}`
      history.replaceState(null, '', returnTo)
      const view = render(<App services={services} />)
      fireEvent.click(
        await screen.findByRole('button', {
          name: 'Reset encryption recovery',
        }),
      )
      expect(calls).toHaveLength(0)
      fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
      fireEvent.click(
        await screen.findByRole('button', { name: 'Continue to reset' }),
      )
      fireEvent.click(
        await screen.findByRole('button', { name: 'Sign in to Axon again' }),
      )
      await waitFor(() => expect(navigate).toHaveBeenCalledOnce())
      const authorize = new URL(navigate.mock.calls[0][0])
      const callback = `/oauth/callback?code=code-1&state=${authorize.searchParams.get('state')}`
      if (handoff === 'desktop deep link') {
        deliver?.(new URL(`org.matrixaxon.axon:${callback}`))
      } else {
        view.unmount()
        history.replaceState(null, '', callback)
        render(<App services={testServices(options)} />)
      }

      // The report did not survive the sign-in, so the backups are checked
      // again, and the reset waits for the user to continue from there.
      fireEvent.click(
        await screen.findByRole('button', { name: 'Continue to reset' }),
      )
      expect(
        await screen.findByText(/deletes its room-key backups/),
      ).toBeTruthy()
      expect(calls).toEqual([
        {
          body: { action: 'prepare_reset', backup_revision: 'check-1' },
          bearer: 'Bearer old-access',
        },
        {
          body: { action: 'prepare_reset', backup_revision: 'check-2' },
          bearer: 'Bearer fresh-access',
        },
      ])
      fireEvent.click(
        within(screen.getByRole('dialog')).getByRole('button', {
          name: 'Cancel',
        }),
      )
      await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
      expect(calls[2]?.body).toEqual({
        action: 'cancel',
        flow_id: 'reset-flow',
      })
      expect(calls).toHaveLength(3)
    },
  )
})

describe('layoutMode (ADR 0062)', () => {
  it.each([
    ['/', 'rooms'],
    ['/acct-1/rooms/!ops:hs', 'room'],
    ['/acct-1/rooms/%21ops%3Ahs', 'room'],
    // Redirected, and not a settings page itself.
    ['/accounts', 'utility'],
    ['/settings', 'room-entry'],
    ['/settings/general', 'room-entry'],
    ['/settings/accounts', 'room-entry'],
    ['/settings/notifications', 'room-entry'],
    ['/settings/advanced', 'room-entry'],
    ['/settings/nonsense', 'utility'],
    ['/rooms/discover', 'room-entry'],
    ['/rooms/dm', 'room-entry'],
    ['/rooms/create', 'room-entry'],
    ['/invites', 'room-entry'],
    ['/nonsense', 'utility'],
    // A room URL missing its room id is not a room surface.
    ['/acct-1/rooms/', 'utility'],
    ['/acct-1/rooms', 'utility'],
  ])('%s → %s', (path, mode) => {
    expect(layoutMode(path, false)).toBe(mode)
  })

  it('keeps first run on Settings → Accounts full width (ADR 0148 § 4)', () => {
    expect(layoutMode('/settings/accounts', true)).toBe('utility')
    // First run sends every other path here, so nothing else changes.
    expect(layoutMode('/settings/general', true)).toBe('room-entry')
    expect(layoutMode('/', true)).toBe('rooms')
  })
})

/** What Settings → Accounts reads for an account card and linked sign-ins. */
function installAccountsPageHandlers(): void {
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/accounts/:accountId/users/:userId/profile`,
      () =>
        HttpResponse.json({
          data: {
            user_id: ACCOUNT_DTO.user_id,
            display_name: null,
            avatar_url: null,
          },
        }),
    ),
    http.get(`${TEST_BASE_URL}/v1/accounts/:accountId/devices`, () =>
      HttpResponse.json({
        data: { user_id: ACCOUNT_DTO.user_id, devices: [] },
      }),
    ),
    http.get(`${TEST_BASE_URL}/v1/management/oauth/identities`, () =>
      HttpResponse.json({ data: [] }),
    ),
  )
}

/** Room navigation plus the event a notification deep link asks the thread panel to show. */
function installNotificationRouteHandlers(): void {
  installRoomPageHandlers()
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`,
      ({ params }) =>
        HttpResponse.json({
          data: {
            account_id: ACCOUNT,
            event_id: String(params.eventId),
            room_id: ROOM,
            sender: ACCOUNT_DTO.user_id,
            origin_ts: 1,
            arrival_order: 1,
            type: 'm.room.message',
            body: 'hi',
            content: {},
            redacted: false,
            edited: false,
            edit_count: 0,
            state_key: null,
            reactions: null,
          },
        }),
    ),
  )
}

function installRoomPageHandlers(): void {
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/timeline`,
      () => HttpResponse.json({ data: { events: [], next_cursor: null } }),
    ),
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads`,
      () => HttpResponse.json({ data: [] }),
    ),
    http.get(
      `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
      () => HttpResponse.json({ data: [] }),
    ),
    http.get(`${TEST_BASE_URL}/v1/devices/:deviceId/state/:namespace`, () =>
      HttpResponse.json({ data: { namespace: 'drafts', entries: {} } }),
    ),
    http.put(`${TEST_BASE_URL}/v1/devices/:deviceId/state/:namespace`, () =>
      HttpResponse.json({ data: { updated_at: '2026-07-23T12:00:00Z' } }),
    ),
  )
}

describe('shell layout (ADR 0062)', () => {
  const shellBody = (container: Element) =>
    container.querySelector('.shell-body')!

  it('tags the body with the route’s layout mode', async () => {
    const { container, unmount } = render(<App services={testServices()} />)
    await waitFor(() =>
      expect(shellBody(container).className).toContain('mode-rooms'),
    )
    unmount()

    history.replaceState(null, '', '/licenses')
    const utility = render(<App services={testServices()} />)
    await waitFor(() =>
      expect(shellBody(utility.container).className).toContain('mode-utility'),
    )
  })

  it('the sidebar stays mounted on a utility page (CSS hides it)', async () => {
    history.replaceState(null, '', '/licenses')
    const { container, getByRole, queryByRole } = render(
      <App services={testServices()} />,
    )
    await waitFor(() =>
      expect(shellBody(container).className).toContain('mode-utility'),
    )
    expect(getByRole('navigation', { name: 'Rooms' })).toBeTruthy()
    // Nothing to collapse there, so the toggle is gone rather than pointing
    // aria-controls at an already-hidden sidebar.
    expect(queryByRole('button', { name: 'Hide rooms' })).toBeNull()
  })

  it.each([
    '/rooms/discover',
    '/rooms/dm',
    '/rooms/create',
    '/settings',
    '/settings/accounts',
  ])('keeps the sidebar controls available on %s', async (path) => {
    history.replaceState(null, '', path)
    const { container, getByRole } = render(<App services={testServices()} />)

    await waitFor(() =>
      expect(shellBody(container).className).toContain('mode-room-entry'),
    )
    expect(getByRole('navigation', { name: 'Rooms' })).toBeTruthy()
    expect(getByRole('button', { name: 'Hide rooms' })).toBeTruthy()
  })

  it('the collapse toggle flips aria-expanded and persists the flag', async () => {
    const services = testServices()
    const { container, getByRole } = render(<App services={services} />)
    await waitFor(() => expect(shellBody(container)).toBeTruthy())

    const toggle = getByRole('button', { name: 'Hide rooms' })
    expect(toggle.getAttribute('aria-expanded')).toBe('true')
    expect(toggle.getAttribute('aria-controls')).toBe('room-sidebar')
    expect(shellBody(container).className).not.toContain('sidebar-collapsed')

    fireEvent.click(toggle)

    expect(services.settings.sidebarCollapsed.value).toBe(true)
    expect(shellBody(container).className).toContain('sidebar-collapsed')
    expect(
      getByRole('button', { name: 'Show rooms' }).getAttribute('aria-expanded'),
    ).toBe('false')

    fireEvent.click(getByRole('button', { name: 'Show rooms' }))
    expect(services.settings.sidebarCollapsed.value).toBe(false)
  })

  it('auto-hides a lone space until the user opens it', async () => {
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: ACCOUNT_DTO.user_id,
              room_id: '!only-space:example.org',
              name: 'Only space',
              room_type: 'm.space',
              last_activity_ts: 0,
            },
          ],
        }),
      ),
    )
    const services = testServices()
    const { container, getByRole } = render(<App services={services} />)

    await waitFor(() =>
      expect(getByRole('button', { name: 'Show spaces' })).toBeTruthy(),
    )
    expect(shellBody(container).className).toContain('spaces-pane-collapsed')

    fireEvent.click(getByRole('button', { name: 'Show spaces' }))
    expect(services.settings.spacesPaneAutoHide.value).toBe(false)
    expect(shellBody(container).className).not.toContain(
      'spaces-pane-collapsed',
    )
  })

  it('ignores the spaces chord until the room list says how many spaces there are', async () => {
    // Characterizing existing behaviour, because a web-e2e flake turned on it
    // and the e2e gate now relies on it holding. While `/v1/rooms` is in
    // flight `hasSpaces` is false, so `mod+alt+s` returns without touching
    // anything — there is no rail to toggle yet. The chord is not queued and
    // not replayed: a spec that presses it before the list lands gets nothing,
    // and then watches the rail appear on its own when the list arrives, which
    // reads exactly like the chord having done the opposite of what was asked.
    let releaseRooms: () => void = () => {}
    const roomsLanded = new Promise<void>((resolve) => {
      releaseRooms = resolve
    })
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, async () => {
        await roomsLanded
        return HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: ACCOUNT_DTO.user_id,
              room_id: '!first-space:example.org',
              name: 'First space',
              room_type: 'm.space',
              last_activity_ts: 0,
            },
            {
              account_id: ACCOUNT,
              account_user_id: ACCOUNT_DTO.user_id,
              room_id: '!second-space:example.org',
              name: 'Second space',
              room_type: 'm.space',
              last_activity_ts: 0,
            },
          ],
        })
      }),
    )
    const services = testServices()
    const { container, getByRole } = render(<App services={services} />)

    fireEvent.keyDown(document.body, {
      key: 'S',
      ctrlKey: true,
      altKey: true,
    })
    expect(services.settings.spacesPaneAutoHide.value).toBe(true)
    expect(services.settings.spacesPaneCollapsed.value).toBe(false)

    releaseRooms()
    await waitFor(() =>
      expect(getByRole('button', { name: 'Hide spaces' })).toBeTruthy(),
    )
    expect(shellBody(container).className).not.toContain(
      'spaces-pane-collapsed',
    )

    // With the count known, the chord does exactly what it says.
    fireEvent.keyDown(document.body, {
      key: 'S',
      ctrlKey: true,
      altKey: true,
    })
    expect(services.settings.spacesPaneCollapsed.value).toBe(true)
    expect(shellBody(container).className).toContain('spaces-pane-collapsed')
  })

  it('does not render or toggle the sidebar control in single-pane layout', async () => {
    vi.spyOn(window, 'matchMedia').mockImplementation(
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
    const services = testServices()
    const { container, queryByRole } = render(<App services={services} />)
    await waitFor(() => expect(shellBody(container)).toBeTruthy())

    expect(queryByRole('button', { name: 'Hide rooms' })).toBeNull()
    expect(queryByRole('button', { name: 'Show rooms' })).toBeNull()

    fireEvent.keyDown(document.body, { key: 'b', ctrlKey: true })
    expect(services.settings.sidebarCollapsed.value).toBe(false)
  })
})

describe('shell keyboard shortcuts (ADR 0078)', () => {
  it.each([false, true])(
    'media shortcuts work in text fields (native=%s)',
    async (native) => {
      const shell = window as unknown as Record<string, unknown>
      if (native) shell.__TAURI_INTERNALS__ = {}
      try {
        const services = testServices()
        const { findByRole } = render(<App services={services} />)
        await findByRole('heading', { name: 'Add a Room' })
        const input = document.createElement('textarea')
        document.body.append(input)
        try {
          for (const modifier of [{ ctrlKey: true }, { metaKey: true }]) {
            fireEvent.keyDown(input, { key: 'c', altKey: true, ...modifier })
            expect(services.timelineMediaExpanded.value).toBe(false)
            fireEvent.keyDown(input, { key: 'c', altKey: true, ...modifier })
            expect(services.timelineMediaExpanded.value).toBe(false)
            fireEvent.keyDown(input, { key: 'e', altKey: true, ...modifier })
            expect(services.timelineMediaExpanded.value).toBe(true)
          }
        } finally {
          input.remove()
        }
      } finally {
        delete shell.__TAURI_INTERNALS__
      }
    },
  )

  it.each([false, true])(
    'Mac media shortcuts accept native Option characters (native=%s)',
    async (native) => {
      vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue(
        'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)',
      )
      const shell = window as unknown as Record<string, unknown>
      if (native) shell.__TAURI_INTERNALS__ = {}
      const services = testServices()
      const input = document.createElement('textarea')
      try {
        const { findByRole } = render(<App services={services} />)
        await findByRole('heading', { name: 'Add a Room' })
        document.body.append(input)
        input.value = 'Keep the draft'
        for (const [key, keyCode, expanded] of [
          ['ç', 67, false],
          ['´', 69, true],
          ['ç', 67, false],
          ['Dead', 69, true],
        ] as const) {
          const event = new KeyboardEvent('keydown', {
            key,
            keyCode,
            metaKey: true,
            altKey: true,
            bubbles: true,
            cancelable: true,
          })
          input.dispatchEvent(event)
          expect(event.defaultPrevented).toBe(true)
          expect(services.timelineMediaExpanded.value).toBe(expanded)
          expect(input.value).toBe('Keep the draft')
        }
        const composing = new KeyboardEvent('keydown', {
          key: 'c',
          keyCode: 67,
          metaKey: true,
          altKey: true,
          isComposing: true,
          bubbles: true,
          cancelable: true,
        })
        input.dispatchEvent(composing)
        expect(composing.defaultPrevented).toBe(false)
        expect(services.timelineMediaExpanded.value).toBe(true)
      } finally {
        input.remove()
        delete shell.__TAURI_INTERNALS__
      }
    },
  )

  it('leaves AltGr media chords uncanceled while typing', async () => {
    const services = testServices()
    const { findByRole } = render(<App services={services} />)
    await findByRole('heading', { name: 'Add a Room' })
    const input = document.createElement('textarea')
    document.body.append(input)
    try {
      for (const key of ['c', 'e']) {
        services.timelineMediaExpanded.value = key === 'c'
        const event = new KeyboardEvent('keydown', {
          key,
          ctrlKey: true,
          altKey: true,
          bubbles: true,
          cancelable: true,
        })
        Object.defineProperty(event, 'getModifierState', {
          value: (modifier: string) => modifier === 'AltGraph',
        })
        input.dispatchEvent(event)
        expect(event.defaultPrevented).toBe(false)
        expect(services.timelineMediaExpanded.value).toBe(key === 'c')
      }
    } finally {
      input.remove()
    }
  })

  it('Ctrl-B toggles the sidebar, and is inert on a utility page', async () => {
    const services = testServices()
    const { container } = render(<App services={services} />)
    await waitFor(() => expect(container.querySelector('.shell-body')))

    fireEvent.keyDown(document.body, { key: 'b', ctrlKey: true })
    expect(services.settings.sidebarCollapsed.value).toBe(true)
    fireEvent.keyDown(document.body, { key: 'b', ctrlKey: true })
    expect(services.settings.sidebarCollapsed.value).toBe(false)

    // The shifted twin is the one that still works from the composer, where
    // plain Ctrl-B is bold (ADR 0123).
    fireEvent.keyDown(document.body, {
      key: 'B',
      ctrlKey: true,
      shiftKey: true,
    })
    expect(services.settings.sidebarCollapsed.value).toBe(true)
    fireEvent.keyDown(document.body, {
      key: 'B',
      ctrlKey: true,
      shiftKey: true,
    })
    expect(services.settings.sidebarCollapsed.value).toBe(false)

    cleanup()
    history.replaceState(null, '', '/licenses')
    const utility = testServices()
    render(<App services={utility} />)
    await waitFor(() =>
      expect(document.querySelector('.mode-utility')).toBeTruthy(),
    )
    fireEvent.keyDown(document.body, { key: 'b', ctrlKey: true })
    expect(utility.settings.sidebarCollapsed.value).toBe(false)
  })

  it('Ctrl-Alt-M opens the direct-message form from the composer', async () => {
    const { findByRole } = render(<App services={testServices()} />)
    await findByRole('heading', { name: 'Add a Room' })

    fireEvent.keyDown(document.body, { key: 'm', ctrlKey: true, altKey: true })

    await waitFor(() => expect(window.location.pathname).toBe('/rooms/dm'))
  })

  it('? opens help with separate shortcut and command sections, Escape closes it', async () => {
    const { getByRole, queryByRole, findByRole } = render(
      <App services={testServices()} />,
    )

    fireEvent.keyDown(document.body, { key: '?', shiftKey: true })
    await findByRole('dialog', { name: 'Help' })
    const shortcutSection = getByRole('heading', {
      name: 'Keyboard shortcuts',
    }).closest('section')!
    const commandSection = getByRole('heading', {
      name: 'Commands',
    }).closest('section')!
    expect(shortcutSection.textContent).toContain('Ctrl-K')
    expect(shortcutSection.textContent).toContain('Ctrl-Shift-F')
    expect(shortcutSection.textContent).toContain('Ctrl-Alt-M')
    expect(shortcutSection.textContent).toContain('Ctrl-Shift-Y')
    expect(shortcutSection.textContent).toContain('Cycle filter')
    expect(shortcutSection.textContent).toContain('Shift-Enter')
    expect(shortcutSection.textContent).not.toContain('Send')
    expect(shortcutSection.textContent).not.toContain('/react [emoji]')
    expect(commandSection.textContent).toContain('/react [emoji]')
    expect(commandSection.textContent).toContain('/reply [message]')
    expect(commandSection.textContent).toContain('/room <room>')
    expect(commandSection.textContent).toContain('/dm [user]')
    expect(commandSection.textContent).toContain('/jump [YYYY-MM-DD]')
    expect(commandSection.textContent).toContain('/thread')
    expect(commandSection.textContent).toContain('/help')

    fireEvent.keyDown(document.body, { key: 'Escape' })
    await waitFor(() =>
      expect(queryByRole('dialog', { name: 'Help' })).toBeNull(),
    )

    // Re-open and close with the button.
    fireEvent.keyDown(document.body, { key: '?', shiftKey: true })
    await findByRole('dialog', { name: 'Help' })
    fireEvent.click(getByRole('button', { name: 'Close' }))
    await waitFor(() =>
      expect(queryByRole('dialog', { name: 'Help' })).toBeNull(),
    )
  })

  it('shows commands first and collapses shortcut help in single-pane layout', async () => {
    vi.spyOn(window, 'matchMedia').mockImplementation(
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
    const { getByRole, findByRole } = render(<App services={testServices()} />)

    fireEvent.click(getByRole('button', { name: 'Keyboard shortcuts' }))
    const dialog = await findByRole('dialog', { name: 'Help' })
    const commandSection = within(dialog)
      .getByRole('heading', { name: 'Commands' })
      .closest('section')!
    const shortcutDetails = dialog.querySelector(
      '.shortcut-details',
    ) as HTMLDetailsElement

    expect(shortcutDetails).toBeTruthy()
    expect(shortcutDetails.open).toBe(false)
    expect(shortcutDetails.querySelector('summary')?.textContent).toBe(
      'Keyboard shortcuts',
    )
    expect(commandSection.compareDocumentPosition(shortcutDetails)).toBe(
      Node.DOCUMENT_POSITION_FOLLOWING,
    )
    expect(commandSection.textContent).toContain('/help')
    expect(shortcutDetails.textContent).toContain('Ctrl-K')
  })

  it('renders shortcut help with macOS modifier labels on Apple platforms', async () => {
    vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue(
      'Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)',
    )
    const { findByRole } = render(<App services={testServices()} />)

    fireEvent.keyDown(document.body, { key: '?', shiftKey: true })
    const dialog = await findByRole('dialog', { name: 'Help' })

    expect(dialog.textContent).toContain('⌘-K')
    expect(dialog.textContent).toContain('? or ⌘-/')
    expect(dialog.textContent).toContain('/ or ⌘-G')
    expect(dialog.textContent).not.toContain('TUI')
  })

  it('? does not open the help while typing', async () => {
    const { queryByRole } = render(<App services={testServices()} />)
    const input = document.createElement('input')
    document.body.append(input)
    input.focus()

    fireEvent.keyDown(input, { key: '?', shiftKey: true })

    expect(queryByRole('dialog', { name: 'Help' })).toBeNull()
    input.remove()
  })

  it('Ctrl-/ opens the help from a text field, where ? cannot', async () => {
    const { findByRole } = render(<App services={testServices()} />)
    const textarea = document.createElement('textarea')
    document.body.append(textarea)
    textarea.focus()

    // The composer is where focus usually is, and `?` has to reach it as a
    // character — so help needs a chord that survives a text field.
    fireEvent.keyDown(textarea, { key: '?', shiftKey: true })
    fireEvent.keyDown(textarea, { key: '/', ctrlKey: true })

    expect(await findByRole('dialog', { name: 'Help' })).toBeTruthy()
    textarea.remove()
  })

  it('/help opens the shortcut help from the room composer', async () => {
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: '@me:hs',
              room_id: ROOM,
              name: 'Ops',
              last_activity_ts: 0,
            },
          ],
        }),
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/timeline`,
        () => HttpResponse.json({ data: { events: [], next_cursor: null } }),
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads`,
        () => HttpResponse.json({ data: [] }),
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
        () => HttpResponse.json({ data: [] }),
      ),
      http.get(`${TEST_BASE_URL}/v1/devices/:deviceId/state/:namespace`, () =>
        HttpResponse.json({ data: { namespace: 'drafts', entries: {} } }),
      ),
      http.put(`${TEST_BASE_URL}/v1/devices/:deviceId/state/:namespace`, () =>
        HttpResponse.json({ data: { updated_at: '2026-06-01T12:00:00Z' } }),
      ),
    )
    history.replaceState(
      null,
      '',
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
    )
    const { findByLabelText, findByRole } = render(
      <App services={testServices()} />,
    )
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    expect(
      (await findByRole('button', { name: 'Jump' })).getAttribute('title'),
    ).toBe('Jump to a date (/jump)')

    fireEvent.input(textarea, { target: { value: '/help' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(await findByRole('dialog', { name: 'Help' })).toBeTruthy()
    expect(textarea.value).toBe('')
  })

  it('the help button opens the help and names its chords', async () => {
    const { getByRole, findByRole } = render(<App services={testServices()} />)

    const button = getByRole('button', { name: 'Keyboard shortcuts' })
    expect(button.getAttribute('title')).toBe(
      'Keyboard shortcuts (/help; ? or Ctrl-/)',
    )
    expect(button.getAttribute('aria-keyshortcuts')).toBe('? Control+/')

    fireEvent.click(button)
    expect(await findByRole('dialog', { name: 'Help' })).toBeTruthy()
  })

  it('SAS displaces the device picker so only one modal is mounted', async () => {
    history.replaceState(null, '', '/settings/accounts')
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/users/:userId/profile`,
        () =>
          HttpResponse.json({
            data: {
              user_id: ACCOUNT_DTO.user_id,
              display_name: null,
              avatar_url: null,
            },
          }),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/:accountId/devices`, () =>
        HttpResponse.json({
          data: {
            user_id: ACCOUNT_DTO.user_id,
            devices: [
              {
                device_id: 'AXONDEV',
                display_name: 'axon',
                is_verified: true,
                is_cross_signed_by_owner: true,
                local_trust_state: 'verified',
                algorithms: [],
              },
              {
                device_id: 'ELEMENT',
                display_name: 'Element',
                is_verified: true,
                is_cross_signed_by_owner: true,
                local_trust_state: 'verified',
                algorithms: [],
              },
            ],
          },
        }),
      ),
    )
    const services = testServices()
    const { findByRole, queryByRole } = render(<App services={services} />)
    fireEvent.click(await findByRole('button', { name: 'Verify device' }))
    expect(
      await findByRole('dialog', { name: 'Verify with another device' }),
    ).toBeTruthy()

    services.verification.noteFrame(ACCOUNT, 'requested', {
      flowId: '$flow',
      userId: '@alice:example.org',
      deviceId: 'ELEMENT',
      emoji: null,
      decimals: null,
      reason: null,
    })
    services.verification.open(`${ACCOUNT}\0$flow`)

    await waitFor(() => {
      expect(
        queryByRole('dialog', { name: 'Verify with another device' }),
      ).toBeNull()
    })
    expect(await findByRole('dialog', { name: 'Verify ELEMENT' })).toBeTruthy()
    expect(services.verification.picker.value).toBeNull()
  })

  it('a verification request closes search by replacing, not pushing', async () => {
    history.replaceState(null, '', '/?search=')
    const services = testServices()
    const { findByRole } = render(<App services={services} />)
    await findByRole('dialog', { name: 'Search messages' })

    const pushState = vi.spyOn(history, 'pushState')
    services.verification.noteFrame(ACCOUNT, 'requested', {
      flowId: '$flow',
      userId: '@alice:example.org',
      deviceId: 'ELEMENT',
      emoji: null,
      decimals: null,
      reason: null,
    })
    services.verification.open(`${ACCOUNT}\0$flow`)

    await waitFor(() => expect(window.location.search).toBe(''))
    // Back belongs to whatever the user was doing before search, not to the
    // overlay a verification request took away from them.
    expect(pushState).not.toHaveBeenCalled()
    pushState.mockRestore()
  })

  it('the sidebar toggle advertises its chord', () => {
    const { getByRole } = render(<App services={testServices()} />)
    const toggle = getByRole('button', { name: 'Hide rooms' })
    expect(toggle.getAttribute('title')).toBe(
      'Hide rooms (Ctrl-B); drag or use arrow keys to resize',
    )
    expect(toggle.getAttribute('aria-keyshortcuts')).toBe('Control+B')
  })
})

describe('native-shell keyboard shortcuts (ADR 0107)', () => {
  const shell = window as unknown as Record<string, unknown>
  beforeEach(() => {
    shell.__TAURI_INTERNALS__ = {}
  })
  afterEach(() => {
    delete shell.__TAURI_INTERNALS__
  })

  function onMac() {
    vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue(
      'Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)',
    )
  }

  /** A focused text field, where the composer's chords have to work. */
  function composer(): HTMLTextAreaElement {
    const textarea = document.createElement('textarea')
    document.body.append(textarea)
    textarea.focus()
    return textarea
  }

  it('Ctrl-F opens search from a text field, where a browser keeps its find bar', async () => {
    const { findByRole } = render(<App services={testServices()} />)
    const textarea = composer()

    fireEvent.keyDown(textarea, { key: 'f', ctrlKey: true })

    expect(await findByRole('dialog', { name: 'Search messages' })).toBeTruthy()
    textarea.remove()
  })

  it('Ctrl-N starts a DM, Ctrl-, opens settings, F1 opens help', async () => {
    const { findByRole } = render(<App services={testServices()} />)
    await findByRole('heading', { name: 'Add a Room' })
    const textarea = composer()

    fireEvent.keyDown(textarea, { key: 'n', ctrlKey: true })
    await waitFor(() => expect(window.location.pathname).toBe('/rooms/dm'))

    fireEvent.keyDown(textarea, { key: ',', ctrlKey: true })
    await waitFor(() => expect(window.location.pathname).toBe('/settings'))

    fireEvent.keyDown(textarea, { key: 'F1' })
    expect(await findByRole('dialog', { name: 'Help' })).toBeTruthy()
    textarea.remove()
  })

  it('the help lists the platform chords, including the shell-only settings row', async () => {
    const { findByRole } = render(<App services={testServices()} />)

    fireEvent.keyDown(document.body, { key: '?', shiftKey: true })
    const dialog = await findByRole('dialog', { name: 'Help' })

    expect(dialog.textContent).toContain('/ or Ctrl-F')
    expect(dialog.textContent).toContain('Ctrl-N')
    expect(dialog.textContent).not.toContain('Ctrl-Alt-M')
    expect(dialog.textContent).toContain('Open settings')
    expect(dialog.textContent).toContain('Ctrl-,')
    expect(dialog.textContent).toContain('? or F1')
  })

  it('the topbar advertises the shell chords', () => {
    const { getByRole } = render(<App services={testServices()} />)

    const search = getByRole('button', { name: 'Search messages' })
    expect(search.getAttribute('title')).toBe(
      'Search messages (/search; / or Ctrl-F)',
    )
    expect(search.getAttribute('aria-keyshortcuts')).toBe('/ Control+F')
    const settings = getByRole('link', { name: 'Settings' })
    expect(settings.getAttribute('title')).toBe('Settings (Ctrl-,)')
    expect(settings.getAttribute('aria-keyshortcuts')).toBe('Control+,')
  })

  it('macOS uses Command, leaving Ctrl-F/Ctrl-N to the text field', async () => {
    onMac()
    const { findByRole, queryByRole } = render(
      <App services={testServices()} />,
    )
    await findByRole('heading', { name: 'Add a Room' })
    const textarea = composer()

    // Emacs cursor keys in every Mac text field; the shell must not steal them.
    fireEvent.keyDown(textarea, { key: 'f', ctrlKey: true })
    fireEvent.keyDown(textarea, { key: 'n', ctrlKey: true })
    // ⌘-G is Find Next in a native Mac app, not Find.
    fireEvent.keyDown(textarea, { key: 'g', metaKey: true })
    expect(queryByRole('dialog', { name: 'Search messages' })).toBeNull()
    expect(window.location.pathname).toBe('/')

    fireEvent.keyDown(textarea, { key: 'f', metaKey: true })
    expect(await findByRole('dialog', { name: 'Search messages' })).toBeTruthy()
    textarea.remove()
  })

  it('macOS help shows the Command chords', async () => {
    onMac()
    const { findByRole } = render(<App services={testServices()} />)

    fireEvent.keyDown(document.body, { key: '?', shiftKey: true })
    const dialog = await findByRole('dialog', { name: 'Help' })

    expect(dialog.textContent).toContain('/ or ⌘-F')
    expect(dialog.textContent).toContain('⌘-N')
    expect(dialog.textContent).toContain('⌘-,')
    expect(dialog.textContent).toContain('? or ⌘-?')
  })
})

describe('native-shell page zoom (ADR 0107)', () => {
  const shell = window as unknown as Record<string, unknown>
  beforeEach(() => {
    shell.__TAURI_INTERNALS__ = {}
  })
  afterEach(() => {
    delete shell.__TAURI_INTERNALS__
  })

  function renderZoomable() {
    const setZoom = vi.fn<(factor: number) => Promise<void>>(() =>
      Promise.resolve(),
    )
    const services = testServices({ platform: { setZoom } })
    const view = render(<App services={services} />)
    return { ...view, services, setZoom }
  }

  it('applies and changes the zoom on the sign-in screen too', async () => {
    const setZoom = vi.fn<(factor: number) => Promise<void>>(() =>
      Promise.resolve(),
    )
    const services = testServices({ platform: { setZoom } })
    services.settings.zoom.value = 1.5
    services.auth.clearToken()
    const { findByRole } = render(<App services={services} />)
    await findByRole('button', { name: 'Sign in' })
    await waitFor(() => expect(setZoom).toHaveBeenLastCalledWith(1.5))

    fireEvent.keyDown(document.body, { key: '=', ctrlKey: true })
    expect(services.settings.zoom.value).toBe(1.75)
    await waitFor(() => expect(setZoom).toHaveBeenLastCalledWith(1.75))
  })

  it('applies the saved level on launch', async () => {
    const setZoom = vi.fn<(factor: number) => Promise<void>>(() =>
      Promise.resolve(),
    )
    const services = testServices({ platform: { setZoom } })
    services.settings.zoom.value = 1.5
    render(<App services={services} />)

    await waitFor(() => expect(setZoom).toHaveBeenLastCalledWith(1.5))
  })

  it('Ctrl-= / Ctrl-- step the zoom and Ctrl-0 resets it, from a text field', async () => {
    const { services, setZoom } = renderZoomable()
    const textarea = document.createElement('textarea')
    document.body.append(textarea)
    textarea.focus()

    fireEvent.keyDown(textarea, { key: '=', ctrlKey: true })
    expect(services.settings.zoom.value).toBe(1.1)
    fireEvent.keyDown(textarea, { key: '+', ctrlKey: true, shiftKey: true })
    expect(services.settings.zoom.value).toBe(1.25)
    await waitFor(() => expect(setZoom).toHaveBeenLastCalledWith(1.25))

    fireEvent.keyDown(textarea, { key: '-', ctrlKey: true })
    expect(services.settings.zoom.value).toBe(1.1)
    fireEvent.keyDown(textarea, { key: '0', ctrlKey: true })
    expect(services.settings.zoom.value).toBe(1)
    await waitFor(() => expect(setZoom).toHaveBeenLastCalledWith(1))
    textarea.remove()
  })

  it('macOS zooms on Command, not Ctrl', () => {
    vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue(
      'Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)',
    )
    const { services } = renderZoomable()

    fireEvent.keyDown(document.body, { key: '=', ctrlKey: true })
    expect(services.settings.zoom.value).toBe(1)
    fireEvent.keyDown(document.body, { key: '=', metaKey: true })
    expect(services.settings.zoom.value).toBe(1.1)
  })

  it('the help lists zoom only where the platform can set it', async () => {
    const { findByRole } = renderZoomable()
    fireEvent.keyDown(document.body, { key: '?', shiftKey: true })
    const dialog = await findByRole('dialog', { name: 'Help' })
    expect(dialog.textContent).toContain('Zoom in / out')
    expect(dialog.textContent).toContain('Ctrl-0')

    cleanup()
    // A mobile shell: native, but `setZoom` is null.
    const mobile = render(<App services={testServices()} />)
    fireEvent.keyDown(document.body, { key: '?', shiftKey: true })
    const bare = await mobile.findByRole('dialog', { name: 'Help' })
    expect(bare.textContent).toContain('Open settings')
    expect(bare.textContent).not.toContain('Zoom in / out')
  })

  it('leaves the keys alone when the platform cannot zoom', () => {
    const services = testServices()
    render(<App services={services} />)
    const event = new KeyboardEvent('keydown', {
      key: '=',
      ctrlKey: true,
      bubbles: true,
      cancelable: true,
    })
    document.body.dispatchEvent(event)
    expect(event.defaultPrevented).toBe(false)
    expect(services.settings.zoom.value).toBe(1)
  })
})

describe('the browser keeps its own platform chords (ADR 0107)', () => {
  it('Ctrl-F, Ctrl-N and Ctrl-, are left to the browser', async () => {
    const { findByRole, queryByRole } = render(
      <App services={testServices()} />,
    )
    await findByRole('heading', { name: 'Add a Room' })

    for (const key of ['f', 'n', ',']) {
      const event = new KeyboardEvent('keydown', {
        key,
        ctrlKey: true,
        bubbles: true,
        cancelable: true,
      })
      document.body.dispatchEvent(event)
      expect(event.defaultPrevented).toBe(false)
    }
    expect(queryByRole('dialog', { name: 'Search messages' })).toBeNull()
    expect(window.location.pathname).toBe('/')

    fireEvent.keyDown(document.body, { key: '?', shiftKey: true })
    const dialog = await findByRole('dialog', { name: 'Help' })
    expect(dialog.textContent).not.toContain('Open settings')
  })
})

describe('privacy policy (ADR 0107)', () => {
  it('is linked from the Settings footer', async () => {
    history.replaceState(null, '', '/settings')
    const { findByRole } = render(<App services={testServices()} />)

    const link = await findByRole('link', { name: 'Privacy policy' })
    fireEvent.click(link)

    expect(
      await findByRole('heading', { name: 'Axon Privacy Policy' }),
    ).toBeTruthy()
    expect(window.location.pathname).toBe('/privacy')
  })

  it('is linked from the help dialog, which closes on the way', async () => {
    const { findByRole, queryByRole } = render(
      <App services={testServices()} />,
    )
    fireEvent.keyDown(document.body, { key: '?', shiftKey: true })
    const dialog = await findByRole('dialog', { name: 'Help' })

    fireEvent.click(
      within(dialog).getByRole('link', { name: 'Privacy policy' }),
    )

    await waitFor(() => expect(window.location.pathname).toBe('/privacy'))
    expect(queryByRole('dialog', { name: 'Help' })).toBeNull()
  })

  it('opens when the menu asks, closing the help dialog first', async () => {
    const { findByRole, queryByRole } = render(
      <App services={testServices()} />,
    )
    fireEvent.keyDown(document.body, { key: '?', shiftKey: true })
    await findByRole('dialog', { name: 'Help' })

    window.dispatchEvent(new Event('axon:show-privacy'))

    expect(
      await findByRole('heading', { name: 'Axon Privacy Policy' }),
    ).toBeTruthy()
    expect(queryByRole('dialog', { name: 'Help' })).toBeNull()
  })

  it("opens the policy's contact link before sign-in through the opener", async () => {
    const openExternal = vi.fn(() => Promise.resolve())
    const services = {
      ...testServices(),
      platform: { ...testServices().platform, openExternal },
    }
    services.auth.clearToken()
    const { findByRole, getByRole } = render(<App services={services} />)
    await findByRole('button', { name: 'Sign in' })

    fireEvent.click(getByRole('button', { name: 'Privacy policy' }))
    fireEvent.click(
      getByRole('link', {
        name: 'https://github.com/matrix-axon/matrix-axon/issues',
      }),
    )

    expect(openExternal).toHaveBeenCalledWith(
      'https://github.com/matrix-axon/matrix-axon/issues',
    )
  })

  it('keeps a half-entered sign-in while the policy is open', async () => {
    // The sign-in form stays mounted, only hidden, so Back returns to exactly
    // what the user had typed rather than a reset form.
    const services = testServices()
    services.auth.clearToken()
    const { findByLabelText, getByLabelText, getByRole, queryByRole } = render(
      <App services={services} />,
    )
    fireEvent.input(await findByLabelText('Access token'), {
      target: { value: 'tok-half-typed' },
    })

    fireEvent.click(getByRole('button', { name: 'Privacy policy' }))
    expect(getByRole('heading', { name: 'Axon Privacy Policy' })).toBeTruthy()
    // Hidden, so not offered to the user or to assistive tech meanwhile.
    expect(queryByRole('button', { name: 'Sign in' })).toBeNull()
    fireEvent.click(getByRole('button', { name: '← Back' }))

    expect((getByLabelText('Access token') as HTMLInputElement).value).toBe(
      'tok-half-typed',
    )
  })

  it('is reachable before sign-in, in place, with a way back', async () => {
    const services = testServices()
    services.auth.clearToken()
    const { findByRole, getByRole } = render(<App services={services} />)
    await findByRole('button', { name: 'Sign in' })

    fireEvent.click(getByRole('button', { name: 'Privacy policy' }))
    expect(getByRole('heading', { name: 'Axon Privacy Policy' })).toBeTruthy()
    fireEvent.click(getByRole('button', { name: '← Back' }))
    expect(await findByRole('button', { name: 'Sign in' })).toBeTruthy()

    // And from the menu, which can fire on this screen too.
    window.dispatchEvent(new Event('axon:show-privacy'))
    expect(
      await findByRole('heading', { name: 'Axon Privacy Policy' }),
    ).toBeTruthy()
  })
})

describe('changing the server', () => {
  /** A packaged build: no same-origin API to fall back on. */
  const shellServices = () => {
    const base = testServices()
    return {
      ...base,
      platform: { ...base.platform, defaultApiBaseUrl: null },
    }
  }

  it('offers a way off the current server from the sign-in screen', async () => {
    // Signing out clears the credential but keeps the server, and Settings is
    // behind the signed-in shell — so without this a packaged build pointed at
    // a wrong or dead address has no route back to the setup screen at all,
    // short of deleting its data directory by hand.
    const services = shellServices()
    services.auth.clearToken()
    render(<App services={services} />)

    expect(
      await screen.findByRole('button', { name: /use a different server/i }),
    ).toBeTruthy()
  })

  it('does not offer it in a browser, where the server is the origin', async () => {
    const services = testServices()
    services.auth.clearToken()
    render(<App services={services} />)

    await screen.findByText(/sign in with sso/i)
    expect(
      screen.queryByRole('button', { name: /use a different server/i }),
    ).toBeNull()
  })
})
