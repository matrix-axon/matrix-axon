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
import {
  afterAll,
  afterEach,
  beforeAll,
  describe,
  expect,
  it,
  vi,
} from 'vitest'
import { LocationProvider } from 'preact-iso'
import {
  createServices,
  ServicesContext,
  type AppServices,
} from '../../services'
import { browserPlatform } from '../../platform'
import { PUSH_REGISTRATION_KEY } from '../../push/registration'
import * as serverUrl from '../../server-url'
import { memoryStorage } from '../../test/memory-storage'
import {
  resetInstallPromptForTest,
  setupInstallPromptCapture,
  type BeforeInstallPromptEvent,
} from '../../install-prompt'
import { BUILD_INFO } from '../../build-info'
import {
  cacheNamespace,
  createMemoryCacheStore,
} from '../../stores/cache-store'
import { TEST_BASE_URL, testServices } from '../../test/services'
import { SINGLE_PANE_QUERY } from '../../layout'
import { SettingsPage } from './SettingsPage'
import { createIncomingShareStore } from '../../incoming-share/store'

const ACCOUNT = '6b53f7f0-0000-4000-8000-000000000001'
const ROOM = '!ops:hs'

let cleanupPromptCapture: (() => void) | null = null

const server = setupServer(
  http.get(`${TEST_BASE_URL}/v1/preferences/message_gestures`, () =>
    HttpResponse.json(
      { error: { code: 'not_found', message: 'preference not found' } },
      { status: 404 },
    ),
  ),
  http.get(`${TEST_BASE_URL}/v1/invites`, () =>
    HttpResponse.json({ data: [] }),
  ),
  http.get(`${TEST_BASE_URL}/v1/accounts/:accountId/verify`, () =>
    HttpResponse.json({ data: [] }),
  ),
  http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
    HttpResponse.json({ data: [] }),
  ),
  http.get(`${TEST_BASE_URL}/v1/management/oauth/identities`, () =>
    HttpResponse.json({ data: [] }),
  ),
  http.get(`${TEST_BASE_URL}/v1/status`, () =>
    HttpResponse.json({
      data: { backfill: { paused: false, free_bytes: 0, accounts: [] } },
    }),
  ),
)

beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  cleanup()
  cleanupPromptCapture?.()
  cleanupPromptCapture = null
  resetInstallPromptForTest()
  server.resetHandlers()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
  window.history.replaceState(null, '', '/')
})
afterAll(() => server.close())

/** Settings at `path`, as the router shows it there (ADR 0148). */
function settingsAt(path: string, services: AppServices) {
  window.history.replaceState(null, '', path)
  return render(
    <ServicesContext.Provider value={services}>
      <LocationProvider>
        <SettingsPage />
      </LocationProvider>
    </ServicesContext.Provider>,
  )
}

/** The single-pane (phone) layout, where `/settings` is a menu. */
function asSinglePane(): void {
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
}

describe('Settings pages (ADR 0148)', () => {
  it('shows General at /settings in the two-pane layout, without rewriting the URL', () => {
    const { getByRole, queryByRole } = settingsAt('/settings', testServices())

    expect(getByRole('heading', { level: 1, name: 'Settings' })).toBeTruthy()
    const nav = getByRole('navigation', { name: 'Settings' })
    const links = within(nav).getAllByRole('link')
    expect(links.map((link) => link.textContent)).toEqual([
      'General',
      'Accounts',
      'Notifications',
      'Advanced',
    ])
    expect(links.map((link) => link.getAttribute('href'))).toEqual([
      '/settings/general',
      '/settings/accounts',
      '/settings/notifications',
      '/settings/advanced',
    ])
    expect(
      within(nav)
        .getByRole('link', { name: 'General' })
        .getAttribute('aria-current'),
    ).toBe('page')
    expect(getByRole('heading', { name: 'Theme' })).toBeTruthy()
    expect(queryByRole('heading', { name: 'Notifications' })).toBeNull()
    expect(queryByRole('link', { name: 'Settings' })).toBeNull()
    expect(window.location.pathname).toBe('/settings')
  })

  it.each([
    ['/settings/general', 'General', 'Theme'],
    ['/settings/notifications', 'Notifications', 'Notifications'],
    ['/settings/advanced', 'Advanced', 'Axon status'],
  ])('marks %s as the current tab', async (path, tab, heading) => {
    const { findByRole, getByRole } = settingsAt(path, testServices())

    const current = within(getByRole('navigation', { name: 'Settings' }))
      .getAllByRole('link')
      .filter((link) => link.getAttribute('aria-current') === 'page')
    expect(current.map((link) => link.textContent)).toEqual([tab])
    expect(
      await findByRole('heading', { level: 2, name: heading }),
    ).toBeTruthy()
  })

  it('puts each panel on the page ADR 0148 gives it', async () => {
    const services = testServices({
      platform: { browserCanAdoptApp: false, defaultApiBaseUrl: null },
    })
    // An empty list with nothing to link hides Linked sign-ins altogether.
    server.use(
      http.get(`${TEST_BASE_URL}/v1/management/oauth/identities`, () =>
        HttpResponse.json({
          data: [
            {
              id: '11111111-0000-4000-8000-000000000002',
              provider: 'google',
              email: 'owner@example.org',
              linked_at: '2026-08-01T12:00:00Z',
              current: true,
              sign_in_available: true,
            },
          ],
        }),
      ),
    )
    // Axon status and the account list draw once their reads answer.
    const headings = async (path: string, waitFor: string) => {
      const { findByRole, getAllByRole, unmount } = settingsAt(path, services)
      await findByRole('heading', { level: 2, name: waitFor })
      const names = getAllByRole('heading', { level: 2 }).map(
        (heading) => heading.textContent,
      )
      unmount()
      return names
    }

    expect(await headings('/settings/general', 'Theme')).toEqual([
      'Theme',
      'Messages',
      'Link previews',
      'Rooms',
    ])
    expect(await headings('/settings/advanced', 'Axon status')).toEqual([
      'Axon status',
      'Encryption warnings',
      'Debug',
    ])
    expect(await headings('/settings/accounts', 'Linked sign-ins')).toEqual([
      'Authorize another Matrix device',
      'Add account',
      'Linked sign-ins',
      'Axon Server',
      'Session',
    ])

    // The account settings show only with an account signed in.
    const both = { encrypted: 'all', unencrypted: 'all' }
    server.use(
      http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
        HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              user_id: '@me:hs',
              state: 'active',
              sync_state: 'live',
            },
          ],
        }),
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/notification-settings`,
        () =>
          HttpResponse.json({
            data: {
              defaults: { group: both, one_to_one: both },
              all_disabled: false,
            },
          }),
      ),
    )
    await services.accounts.refresh()
    expect(
      await headings('/settings/notifications', 'Matrix account notifications'),
    ).toEqual(['Notifications', 'Matrix account notifications', 'App icon'])
  })

  it('offers Emoji & stickers once the server says it can manage packs', async () => {
    server.use(
      http.get(`${TEST_BASE_URL}/v1/capabilities`, () =>
        HttpResponse.json({ data: { image_pack_management: true } }),
      ),
    )
    const services = testServices()
    const { getByRole, findByRole, unmount } = settingsAt(
      '/settings/general',
      services,
    )
    const labels = () =>
      within(getByRole('navigation', { name: 'Settings' }))
        .getAllByRole('link')
        .map((link) => link.textContent)
    expect(labels()).not.toContain('Emoji & stickers')
    services.capabilities.refresh()
    const link = await findByRole('link', { name: 'Emoji & stickers' })
    expect(link.getAttribute('href')).toBe('/settings/emoji')
    expect(labels()).toEqual([
      'General',
      'Accounts',
      'Notifications',
      'Emoji & stickers',
      'Advanced',
    ])
    unmount()

    asSinglePane()
    const menu = within(
      settingsAt('/settings', services).getByRole('navigation', {
        name: 'Settings',
      }),
    )
    const entry = menu.getByRole('link', { name: 'Emoji & stickers' })
    expect(
      document.getElementById(entry.getAttribute('aria-describedby')!)
        ?.textContent,
    ).toBe('Custom emoji and sticker packs')
  })

  it('offers a menu of the pages at /settings on a phone', () => {
    asSinglePane()
    const { getByRole, queryByRole } = settingsAt('/settings', testServices())

    expect(getByRole('heading', { level: 1, name: 'Settings' })).toBeTruthy()
    const menu = getByRole('navigation', { name: 'Settings' })
    const general = within(menu).getByRole('link', { name: 'General' })
    expect(general.getAttribute('href')).toBe('/settings/general')
    expect(general.getAttribute('aria-current')).toBeNull()
    expect(
      document.getElementById(general.getAttribute('aria-describedby')!)
        ?.textContent,
    ).toBe('Theme, messages, rooms')
    expect(within(menu).getAllByRole('link')).toHaveLength(4)
    expect(queryByRole('heading', { name: 'Theme' })).toBeNull()
  })

  it.each([
    ['a browser', true, 'Message alerts, account defaults'],
    [
      'a packaged build',
      false,
      'Message alerts, account defaults, app icon badge',
    ],
  ])(
    'summarizes each page by what it holds today in %s',
    (_name, browserCanAdoptApp, notifications) => {
      asSinglePane()
      const { getByRole } = settingsAt(
        '/settings',
        testServices({ platform: { browserCanAdoptApp } }),
      )

      const menu = getByRole('navigation', { name: 'Settings' })
      const summary = (name: string) =>
        document.getElementById(
          within(menu)
            .getByRole('link', { name })
            .getAttribute('aria-describedby')!,
        )?.textContent
      // A browser keeps the badge in General's Install app panel, and the
      // version is in every page's footer, until ADR 0148 § 7 step 3.
      expect(summary('Notifications')).toBe(notifications)
      expect(summary('Advanced')).toBe(
        'Encryption warnings, server status, debugging',
      )
    },
  )

  it('says signing out keeps the settings on every page, not just Accounts', async () => {
    const { findByRole, getByText } = settingsAt(
      '/settings/accounts',
      testServices(),
    )

    expect(await findByRole('button', { name: 'Sign out' })).toBeTruthy()
    expect(
      getByText(/Your settings on every Settings page are kept\./),
    ).toBeTruthy()
  })

  it('gives each page a way back to the menu on a phone, in place of the tabs', async () => {
    asSinglePane()
    const { findByRole, getByRole, queryByRole } = settingsAt(
      '/settings/advanced',
      testServices(),
    )

    expect(getByRole('heading', { level: 1, name: 'Advanced' })).toBeTruthy()
    expect(getByRole('link', { name: 'Settings' }).getAttribute('href')).toBe(
      '/settings',
    )
    expect(queryByRole('navigation', { name: 'Settings' })).toBeNull()
    expect(await findByRole('heading', { name: 'Axon status' })).toBeTruthy()
  })

  it('stacks a phone page over the menu its back swipe reveals, hidden until then', () => {
    asSinglePane()
    const { container } = settingsAt('/settings/advanced', testServices())

    const surface = container.querySelector('.settings-back-surface')!
    expect(surface.classList.contains('settings-stacked')).toBe(true)
    const menu = surface.querySelector<HTMLElement>('.settings-back-menu')!
    // Before the page in the DOM, so the page paints over it.
    expect(
      menu.nextElementSibling?.classList.contains('settings-back-pane'),
    ).toBe(true)
    expect(menu.hidden).toBe(true)
    expect(
      within(menu)
        .getAllByRole('link', { hidden: true })
        .slice(0, 4)
        .map((link) => link.getAttribute('href')),
    ).toEqual([
      '/settings/general',
      '/settings/accounts',
      '/settings/notifications',
      '/settings/advanced',
    ])
  })

  it.each([
    ['the phone menu', '/settings', true],
    ['a page beside the room list', '/settings/advanced', false],
  ])('does not stack %s', (_name, path, singlePane) => {
    if (singlePane) {
      asSinglePane()
    }
    const { container } = settingsAt(path, testServices())

    expect(container.querySelector('.settings-stacked')).toBeNull()
    expect(container.querySelector('.settings-back-menu')).toBeNull()
  })

  it('does not stack first run on a phone, which has no menu to go back to', async () => {
    asSinglePane()
    const { container, findByText } = settingsAt(
      '/settings/accounts',
      testServices({ platform: { defaultApiBaseUrl: null } }),
    )

    expect(await findByText('No accounts yet — add one below.')).toBeTruthy()
    expect(container.querySelector('.settings-stacked')).toBeNull()
    expect(container.querySelector('.settings-back-menu')).toBeNull()
  })

  it('shows the Accounts page alone in first run, with Change server and Sign out', async () => {
    const services = testServices({
      platform: { defaultApiBaseUrl: null },
    })
    const { findByText, getByRole, queryByRole } = settingsAt(
      '/settings/accounts',
      services,
    )

    expect(await findByText('No accounts yet — add one below.')).toBeTruthy()
    expect(getByRole('heading', { level: 1, name: 'Accounts' })).toBeTruthy()
    expect(queryByRole('navigation', { name: 'Settings' })).toBeNull()
    expect(queryByRole('link', { name: 'Settings' })).toBeNull()
    expect(queryByRole('link', { name: 'Privacy policy' })).toBeNull()
    expect(getByRole('button', { name: 'Change server' })).toBeTruthy()

    fireEvent.click(getByRole('button', { name: 'Sign out' }))
    expect(services.auth.signedIn.value).toBe(false)
  })

  // Linked sign-ins asks the Axon management API, which needs the Axon session
  // and no Matrix account, so it works in first run. When it cannot load, the
  // failure stays inside its own panel and the rest of the page still works.
  it.each([
    [
      'lists linked sign-ins',
      HttpResponse.json({
        data: [
          {
            id: '11111111-0000-4000-8000-000000000002',
            provider: 'google',
            email: 'owner@example.org',
            linked_at: '2026-08-01T12:00:00Z',
            current: true,
            sign_in_available: true,
          },
        ],
      }),
      /owner@example\.org/,
    ],
    [
      'keeps a linked sign-ins failure inside its panel',
      HttpResponse.json(
        { error: { code: 'internal', message: 'database unavailable' } },
        { status: 500 },
      ),
      /Could not load linked sign-ins: database unavailable/,
    ],
  ])('first run %s', async (_name, response, shown) => {
    server.use(
      http.get(`${TEST_BASE_URL}/v1/management/oauth/identities`, () =>
        response.clone(),
      ),
    )
    const services = testServices()
    const { findByText, getByRole, queryByRole } = settingsAt(
      '/settings/accounts',
      services,
    )

    expect(await findByText('No accounts yet — add one below.')).toBeTruthy()
    expect(queryByRole('navigation', { name: 'Settings' })).toBeNull()
    expect(await findByText(shown)).toBeTruthy()
    expect(getByRole('heading', { name: 'Linked sign-ins' })).toBeTruthy()
    expect(getByRole('heading', { name: 'Add account' })).toBeTruthy()

    fireEvent.click(getByRole('button', { name: 'Sign out' }))
    expect(services.auth.signedIn.value).toBe(false)
  })
})

describe('SettingsPage', () => {
  it('keeps a native recovery entry in settings when the inbox is empty', () => {
    const services = testServices()
    services.incomingShares = createIncomingShareStore(
      { subscribe: () => () => {}, call: async () => [] as never },
      services.api,
      services.timelines,
    )
    const { getByRole } = settingsAt('/settings/general', services)
    expect(
      getByRole('link', { name: 'Pending shares' }).getAttribute('href'),
    ).toBe('/pending-shares')
  })
  it('reflects and updates the theme setting', () => {
    const services = testServices()
    const { getByLabelText } = settingsAt('/settings/general', services)

    expect((getByLabelText('System') as HTMLInputElement).checked).toBe(true)

    fireEvent.click(getByLabelText('Dark'))

    expect(services.settings.theme.value).toBe('dark')
    expect((getByLabelText('Dark') as HTMLInputElement).checked).toBe(true)
  })

  it('offers all three link-preview choices in the shell (ADR 0132 § 4)', () => {
    const services = testServices({
      platform: { linkPreview: vi.fn() },
    })
    services.settings.linkPreviews.value = 'device'
    const { getByRole } = settingsAt('/settings/general', services)
    const group = getByRole('radiogroup', { name: 'Link previews' })
    const device = within(group).getByRole('radio', {
      name: 'On this device',
    }) as HTMLInputElement
    expect(device.checked).toBe(true)
    expect(device.disabled).toBe(false)
    expect(device.getAttribute('aria-describedby')).toBe('link-previews-device')
    fireEvent.click(
      within(group).getByRole('radio', {
        name: 'On this device, or your homeserver when you ask',
      }),
    )
    expect(services.settings.linkPreviews.value).toBe('device+homeserver')
    fireEvent.click(within(group).getByRole('radio', { name: 'Off' }))
    expect(services.settings.linkPreviews.value).toBe('off')
  })

  it('offers Off and the homeserver on request in a browser', () => {
    const services = testServices()
    services.settings.linkPreviews.value = 'device'
    const { getByRole, getByText } = settingsAt('/settings/general', services)
    const group = getByRole('radiogroup', { name: 'Link previews' })
    const device = within(group).getByRole('radio', {
      name: 'On this device',
    }) as HTMLInputElement
    expect(device.disabled).toBe(true)
    // A stored `device` behaves as off here, and shows as Off.
    expect(
      (within(group).getByRole('radio', { name: 'Off' }) as HTMLInputElement)
        .checked,
    ).toBe(true)
    expect(getByText(/cannot read other sites/)).toBeTruthy()
    fireEvent.click(
      within(group).getByRole('radio', {
        name: 'Your homeserver, when you ask',
      }),
    )
    expect(services.settings.linkPreviews.value).toBe('device+homeserver')
    expect(getByText(/A card can offer Try homeserver/)).toBeTruthy()
    fireEvent.click(
      within(group).getByRole('radio', {
        name: 'Your homeserver, automatically',
      }),
    )
    expect(services.settings.linkPreviews.value).toBe('homeserver-auto')
    expect(
      getByText(/Every link you add is sent to your homeserver/),
    ).toBeTruthy()
  })

  it('offers the automatic homeserver only in a browser (ADR 0132 § 4)', () => {
    const services = testServices({
      platform: { linkPreview: vi.fn() },
    })
    const { getByRole } = settingsAt('/settings/general', services)
    const group = getByRole('radiogroup', { name: 'Link previews' })
    expect(
      within(group).queryByRole('radio', {
        name: 'Your homeserver, automatically',
      }),
    ).toBeNull()
  })

  it('picks a state-event tier, persisted rather than per-room', () => {
    const services = testServices()
    const { getByLabelText } = settingsAt('/settings/general', services)
    const important = getByLabelText(
      'Membership and profile changes',
    ) as HTMLInputElement
    expect(important.checked).toBe(true)

    fireEvent.click(getByLabelText('All state events'))
    expect(services.settings.stateEvents.value).toBe('all')

    fireEvent.click(getByLabelText('Hidden'))
    expect(services.settings.stateEvents.value).toBe('hidden')
  })

  it('turns sorting favorites by recent activity on and off', () => {
    const services = testServices()
    const { getByLabelText } = settingsAt('/settings/general', services)
    const box = getByLabelText(
      'Sort favorites by recent activity',
    ) as HTMLInputElement
    expect(box.checked).toBe(false)
    fireEvent.click(box)
    expect(services.settings.favoritesByActivity.value).toBe(true)
    fireEvent.click(box)
    expect(services.settings.favoritesByActivity.value).toBe(false)
  })

  it('turns asking before marking shown rooms read off and on', () => {
    const services = testServices()
    const { getByLabelText } = settingsAt('/settings/general', services)
    const box = getByLabelText(
      'Ask before marking shown rooms as read',
    ) as HTMLInputElement
    expect(box.checked).toBe(true)
    fireEvent.click(box)
    expect(services.settings.confirmMarkShownRead.value).toBe(false)
    fireEvent.click(box)
    expect(services.settings.confirmMarkShownRead.value).toBe(true)
  })

  it('toggles hidden deleted messages off by default', () => {
    const services = testServices()
    const { getByLabelText } = settingsAt('/settings/general', services)
    const box = getByLabelText('Hide deleted messages') as HTMLInputElement

    expect(box.checked).toBe(false)
    fireEvent.click(box)

    expect(services.settings.hideRedactedEvents.value).toBe(true)
    expect(box.checked).toBe(true)
  })

  it('restores and saves synchronized message gesture bindings', async () => {
    let body: unknown
    server.use(
      http.get(`${TEST_BASE_URL}/v1/preferences/message_gestures`, () =>
        HttpResponse.json({
          data: {
            key: 'message_gestures',
            updated_at: 'now',
            value: {
              schema_version: 1,
              bindings: {
                double_tap: 'edit',
                touch_and_hold: null,
                swipe_left: 'delete',
              },
              reaction_emoji: '🚀',
            },
          },
        }),
      ),
      http.put(
        `${TEST_BASE_URL}/v1/preferences/message_gestures`,
        async ({ request }) => {
          body = await request.json()
          return HttpResponse.json({ data: { updated_at: 'now' } })
        },
      ),
    )
    const services = testServices()
    const { getByLabelText, getByRole, getByText, queryByRole } = settingsAt(
      '/settings/general',
      services,
    )
    await waitFor(() =>
      expect((getByLabelText('Double tap') as HTMLSelectElement).value).toBe(
        'edit',
      ),
    )
    expect(
      getByText(/Native text selection and link previews are available/),
    ).toBeTruthy()
    const mobileGesturesHeading = getByRole('heading', {
      name: 'Gestures',
    })
    const stateEventsHeading = getByRole('heading', { name: 'State events' })
    expect(
      mobileGesturesHeading.compareDocumentPosition(stateEventsHeading) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).not.toBe(0)
    expect(queryByRole('button', { name: 'Choose emoji' })).toBeNull()
    expect(
      getByText(/Choosing an action already used by another gesture/),
    ).toBeTruthy()
    const help = getByRole('button', { name: 'About gestures' })
    expect(help.getAttribute('aria-expanded')).toBe('false')
    fireEvent.click(help)
    expect(help.getAttribute('aria-expanded')).toBe('true')
    expect(getByRole('note', { name: 'Gesture help' })).toBeTruthy()
    fireEvent.keyDown(help, { key: 'Escape' })
    expect(help.getAttribute('aria-expanded')).toBe('false')
    expect(document.activeElement).toBe(help)

    fireEvent.click(
      getByRole('button', {
        name: 'Choose reaction emoji, currently 🚀',
      }),
    )
    fireEvent.click(
      within(getByRole('group', { name: 'Choose gesture reaction' })).getByRole(
        'button',
        { name: '🎉' },
      ),
    )
    expect(
      getByRole('button', {
        name: 'Choose reaction emoji, currently 🎉',
      }),
    ).toBeTruthy()
    expect(queryByRole('button', { name: 'Save gestures' })).toBeNull()
    await waitFor(() =>
      expect(body).toEqual({
        device_id: services.deviceState.deviceId,
        value: {
          schema_version: 1,
          bindings: {
            double_tap: 'edit',
            touch_and_hold: null,
            swipe_left: 'delete',
          },
          reaction_emoji: '🎉',
        },
      }),
    )

    fireEvent.click(getByRole('button', { name: 'Restore defaults' }))
    await waitFor(() => getByText('Defaults restored'))

    expect(body).toEqual({
      device_id: services.deviceState.deviceId,
      value: {
        schema_version: 1,
        bindings: {
          double_tap: 'react',
          touch_and_hold: 'thread',
          swipe_left: 'reply',
        },
        reaction_emoji: '👍',
      },
    })
  })

  it('shows the Debug settings outright on Advanced, with no disclosure button', () => {
    const services = testServices()
    const { getByRole, queryByRole, queryByLabelText } = settingsAt(
      '/settings/advanced',
      services,
    )

    expect(getByRole('heading', { level: 2, name: 'Debug' })).toBeTruthy()
    expect(queryByRole('button', { name: 'Debug' })).toBeNull()
    expect(queryByLabelText('Developer mode')).not.toBeNull()
    expect(queryByLabelText('Performance instrumentation')).not.toBeNull()
    expect(queryByLabelText('Show the live readout on screen')).not.toBeNull()
    // Removed with the correction it controlled.
    expect(queryByLabelText('Correct iOS keyboard page drift')).toBeNull()
  })

  it('toggles developer mode from the Debug section', () => {
    const services = testServices()
    const { getByLabelText } = settingsAt('/settings/advanced', services)
    const box = getByLabelText('Developer mode') as HTMLInputElement

    expect(box.checked).toBe(false)
    fireEvent.click(box)

    expect(services.settings.developerMode.value).toBe(true)
    expect(box.checked).toBe(true)
  })

  it('registers the browser matrix protocol handler from the opt-in checkbox', () => {
    const registerProtocolHandler = vi.fn()
    const restore = mockNavigatorProperty(
      'registerProtocolHandler',
      registerProtocolHandler,
    )
    const services = testServices()
    const { getByLabelText, getByText } = settingsAt(
      '/settings/general',
      services,
    )
    const box = getByLabelText('Handle matrix: links') as HTMLInputElement

    expect(box.checked).toBe(false)
    fireEvent.click(box)

    expect(registerProtocolHandler).toHaveBeenCalledWith(
      'matrix',
      `${window.location.origin}/?matrixLink=%s`,
    )
    expect(services.settings.matrixProtocolHandler.value).toBe(true)
    expect(box.checked).toBe(true)
    expect(
      getByText('Matrix link handling registered for this browser.'),
    ).toBeTruthy()
    restore()
  })

  it('disables matrix protocol registration when unsupported', () => {
    const restore = mockNavigatorProperty('registerProtocolHandler', undefined)
    const services = testServices()
    const { getByLabelText, getByText } = settingsAt(
      '/settings/general',
      services,
    )

    expect(
      (getByLabelText('Handle matrix: links') as HTMLInputElement).disabled,
    ).toBe(true)
    expect(
      getByText('This browser does not support protocol-handler registration.'),
    ).toBeTruthy()
    restore()
  })

  it('prompts Android users to install when the browser exposes the install event', async () => {
    const restoreUserAgent = mockNavigatorProperty(
      'userAgent',
      'Mozilla/5.0 (Linux; Android 16; Pixel) AppleWebKit/537.36 Chrome/146 Mobile Safari/537.36',
    )
    cleanupPromptCapture = setupInstallPromptCapture(window)
    let prompted = false
    const event = new Event('beforeinstallprompt', {
      cancelable: true,
    }) as BeforeInstallPromptEvent
    Object.assign(event, {
      platforms: ['web'],
      prompt: vi.fn(async () => {
        prompted = true
      }),
      userChoice: Promise.resolve({ outcome: 'accepted', platform: 'web' }),
    })
    window.dispatchEvent(event)
    const services = testServices()
    const { findByRole, findByText } = settingsAt('/settings/general', services)

    fireEvent.click(await findByRole('button', { name: 'Add to home screen' }))

    await waitFor(() => expect(prompted).toBe(true))
    expect(await findByText('Install request accepted.')).toBeTruthy()
    restoreUserAgent()
  })

  it('uses Windows desktop install language when Chrome exposes the install event', async () => {
    const restoreUserAgent = mockNavigatorProperty(
      'userAgent',
      'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/146 Safari/537.36',
    )
    cleanupPromptCapture = setupInstallPromptCapture(window)
    let prompted = false
    const event = new Event('beforeinstallprompt', {
      cancelable: true,
    }) as BeforeInstallPromptEvent
    Object.assign(event, {
      platforms: ['web'],
      prompt: vi.fn(async () => {
        prompted = true
      }),
      userChoice: Promise.resolve({ outcome: 'accepted', platform: 'web' }),
    })
    window.dispatchEvent(event)
    const services = testServices()
    const { findByRole, findByText, getByRole } = settingsAt(
      '/settings/general',
      services,
    )

    expect(getByRole('heading', { name: 'Desktop app' })).toBeTruthy()
    fireEvent.click(await findByRole('button', { name: 'Add to Start Menu' }))

    await waitFor(() => expect(prompted).toBe(true))
    expect(await findByText('Install request accepted.')).toBeTruthy()
    restoreUserAgent()
  })

  it('shows iOS home-screen instructions when the install prompt is unavailable', () => {
    const restoreUserAgent = mockNavigatorProperty(
      'userAgent',
      'Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)',
    )
    const services = testServices()
    const { getByText, queryByRole } = settingsAt('/settings/general', services)

    expect(getByText('Tap the Share button in Safari.')).toBeTruthy()
    expect(getByText('Choose Add to Home Screen.')).toBeTruthy()
    expect(queryByRole('button', { name: 'Add to home screen' })).toBeNull()
    restoreUserAgent()
  })

  it('reveals the Android install button when the prompt arrives after Settings renders', async () => {
    const restoreUserAgent = mockNavigatorProperty(
      'userAgent',
      'Mozilla/5.0 (Linux; Android 16; Pixel) AppleWebKit/537.36 Chrome/146 Mobile Safari/537.36',
    )
    cleanupPromptCapture = setupInstallPromptCapture(window)
    const services = testServices()
    const { findByRole, getByText } = settingsAt('/settings/general', services)
    expect(getByText(/Open your browser menu/)).toBeTruthy()
    const event = new Event('beforeinstallprompt', {
      cancelable: true,
    }) as BeforeInstallPromptEvent
    Object.assign(event, {
      platforms: ['web'],
      prompt: vi.fn(async () => {}),
      userChoice: Promise.resolve({ outcome: 'dismissed', platform: 'web' }),
    })

    window.dispatchEvent(event)

    expect(
      await findByRole('button', { name: 'Add to home screen' }),
    ).toBeTruthy()
    restoreUserAgent()
  })

  describe('Mark all as read', () => {
    /** `Ops` has 7 unread and `Quiet` none; `answer` is the server's. */
    function unreadRooms(answer: () => Response) {
      const row = {
        account_id: ACCOUNT,
        account_user_id: '@me:hs',
        last_activity_ts: 200,
        last_event_id: '$latest',
        highlight_count: 0,
      }
      const sent: unknown[] = []
      server.use(
        http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
          HttpResponse.json({
            data: [
              { ...row, room_id: ROOM, name: 'Ops', notification_count: 7 },
              {
                ...row,
                room_id: '!quiet:hs',
                name: 'Quiet',
                notification_count: 0,
              },
            ],
          }),
        ),
        http.put(`${TEST_BASE_URL}/v1/devices/:deviceId/state/:namespace`, () =>
          HttpResponse.json({ data: { updated_at: '2026-07-20T12:00:00Z' } }),
        ),
        http.post(`${TEST_BASE_URL}/v1/rooms/read`, async ({ request }) => {
          sent.push(await request.json())
          return answer()
        }),
      )
      return sent
    }
    const ref = { account_id: ACCOUNT, room_id: ROOM }

    it('asks, then sends a receipt for the unread rooms only (#105)', async () => {
      const sent = unreadRooms(() =>
        HttpResponse.json({ data: [{ ...ref, event_id: '$latest' }] }),
      )
      const services = testServices()
      const { findByRole, findByText } = settingsAt(
        '/settings/general',
        services,
      )
      const button = await findByRole('button', { name: 'Mark all as read' })
      // Mounted before it has anything to say, or it is not announced.
      const status = button.parentElement!.querySelector('[role="status"]')!
      expect(status.textContent).toBe('')

      fireEvent.click(button)
      const dialog = await findByRole('dialog', {
        name: 'Mark 1 room as read?',
      })
      expect(sent).toEqual([])
      expect(services.rooms.unreadCount(`${ACCOUNT}/${ROOM}`)).toBe(7)

      fireEvent.click(
        within(dialog).getByRole('button', { name: 'Mark as read' }),
      )
      expect(await findByText('Marked 1 room as read')).toBeTruthy()
      expect(status.isConnected).toBe(true)
      expect(status.textContent).toBe('Marked 1 room as read')
      expect(sent).toEqual([{ rooms: [ref] }])
      expect(services.rooms.unreadCount(`${ACCOUNT}/${ROOM}`)).toBe(0)
      expect(services.deviceState.readMarker(ACCOUNT, ROOM)).toEqual({
        eventId: '$latest',
        originTs: 200,
      })
    })

    it('asks even when the room list does not, and offers no way out of it', async () => {
      const sent = unreadRooms(() => HttpResponse.json({ data: [] }))
      const services = testServices()
      services.settings.confirmMarkShownRead.value = false
      const { findByRole } = settingsAt('/settings/general', services)

      fireEvent.click(await findByRole('button', { name: 'Mark all as read' }))
      const dialog = await findByRole('dialog', {
        name: 'Mark 1 room as read?',
      })
      expect(within(dialog).queryByRole('checkbox')).toBeNull()
      expect(sent).toEqual([])
    })

    it('does not ask about a hidden pack room with an unread thread (ADR 0156)', async () => {
      const sent = unreadRooms(() => HttpResponse.json({ data: [] }))
      server.use(
        http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
          HttpResponse.json({
            data: [
              {
                ...ref,
                account_user_id: '@me:hs',
                room_type: 'com.beeper.image_pack',
                name: 'Packs',
                last_activity_ts: 200,
              },
            ],
          }),
        ),
      )
      const services = testServices()
      services.threadUnread.recordLiveEvent(
        {
          ...ref,
          event_id: '$reply',
          sender: '@alice:hs',
          origin_ts: 200,
          relates_to: { rel_type: 'm.thread', event_id: '$root' },
        } as unknown as Parameters<
          typeof services.threadUnread.recordLiveEvent
        >[0],
        { roomTitle: 'Packs' },
      )
      const { findByRole, findByText } = settingsAt(
        '/settings/general',
        services,
      )
      fireEvent.click(await findByRole('button', { name: 'Mark all as read' }))
      expect(await findByText('You have no unread rooms.')).toBeTruthy()
      expect(sent).toEqual([])
    })

    it('includes an unread space, which the app icon badge counts', async () => {
      const sent = unreadRooms(() =>
        HttpResponse.json({ data: [{ ...ref, event_id: '$latest' }] }),
      )
      server.use(
        http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
          HttpResponse.json({
            data: [
              {
                ...ref,
                account_user_id: '@me:hs',
                room_type: 'm.space',
                name: 'Space',
                last_activity_ts: 200,
                last_event_id: '$latest',
                notification_count: 1,
                highlight_count: 0,
              },
            ],
          }),
        ),
      )
      const services = testServices()
      const { findByRole } = settingsAt('/settings/general', services)

      fireEvent.click(await findByRole('button', { name: 'Mark all as read' }))
      fireEvent.click(await findByRole('button', { name: 'Mark as read' }))
      await waitFor(() => expect(sent).toEqual([{ rooms: [ref] }]))
      expect(services.rooms.unreadTotal.value).toBe(0)
    })

    it('includes a room whose only unread is a thread (#1671)', async () => {
      const quiet = { account_id: ACCOUNT, room_id: '!quiet:hs' }
      const sent = unreadRooms(() =>
        HttpResponse.json({
          data: [ref, quiet].map((room) => ({ ...room, event_id: '$new' })),
        }),
      )
      const services = testServices()
      services.threadUnread.recordLiveEvent(
        {
          ...quiet,
          event_id: '$reply',
          sender: '@bob:hs',
          origin_ts: 300,
          relates_to: { rel_type: 'm.thread', event_id: '$root' },
        } as unknown as Parameters<
          typeof services.threadUnread.recordLiveEvent
        >[0],
        { roomTitle: 'Quiet' },
      )
      const { findByRole, findByText } = settingsAt(
        '/settings/general',
        services,
      )

      fireEvent.click(await findByRole('button', { name: 'Mark all as read' }))
      const dialog = await findByRole('dialog', {
        name: 'Mark 2 rooms as read?',
      })
      fireEvent.click(
        within(dialog).getByRole('button', { name: 'Mark as read' }),
      )
      expect(await findByText('Marked 2 rooms as read')).toBeTruthy()
      expect(sent).toEqual([{ rooms: [ref, quiet] }])
      expect(services.threadUnread.count.value).toBe(0)
    })

    it('says so and keeps the badge when the room fails', async () => {
      const error = { code: 'bad_gateway', message: 'no' }
      unreadRooms(() => HttpResponse.json({ data: [{ ...ref, error }] }))
      const services = testServices()
      const { findByRole } = settingsAt('/settings/general', services)

      fireEvent.click(await findByRole('button', { name: 'Mark all as read' }))
      fireEvent.click(await findByRole('button', { name: 'Mark as read' }))

      expect((await findByRole('alert')).textContent).toBe(
        'Could not mark 1 room as read. Try again.',
      )
      expect(services.rooms.unreadCount(`${ACCOUNT}/${ROOM}`)).toBe(7)
      expect(services.deviceState.readMarker(ACCOUNT, ROOM)).toBeNull()
    })

    it('refuses a cached list the server has not confirmed', async () => {
      const sent = unreadRooms(() => HttpResponse.json({ data: [] }))
      server.use(
        http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
          HttpResponse.json(
            { error: { code: 'internal', message: 'no' } },
            { status: 500 },
          ),
        ),
      )
      const cache = createMemoryCacheStore()
      const key = await cacheNamespace(TEST_BASE_URL, 'tok-test')
      await cache.write('rooms', key!, {
        version: 2,
        savedAt: 1,
        rooms: [
          {
            account_id: ACCOUNT,
            account_user_id: '@me:hs',
            room_id: ROOM,
            name: 'Ops',
            last_activity_ts: 200,
            notification_count: 7,
            highlight_count: 0,
          },
        ],
      })
      const services = testServices({ cache })
      const { findByRole, queryByRole } = settingsAt(
        '/settings/general',
        services,
      )

      // The cache does hold an unread room to send.
      await waitFor(() =>
        expect(services.rooms.unreadCount(`${ACCOUNT}/${ROOM}`)).toBe(7),
      )
      fireEvent.click(await findByRole('button', { name: 'Mark all as read' }))
      expect((await findByRole('alert')).textContent).toBe(
        'Could not load your rooms. Try again.',
      )
      expect(queryByRole('dialog')).toBeNull()
      expect(sent).toEqual([])
    })
  })

  it('shows the web client build version', () => {
    const services = testServices()
    const { getByText } = settingsAt('/settings/general', services)

    expect(getByText(/Web client/)).toBeTruthy()
  })

  it('copies the web client version from the footer', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText },
    })
    const { getByRole, findByText } = settingsAt(
      '/settings/general',
      testServices(),
    )

    fireEvent.click(getByRole('button', { name: 'Copy web client version' }))
    await waitFor(() =>
      expect(writeText).toHaveBeenCalledWith(BUILD_INFO.displayVersion),
    )
    expect((await findByText('Copied')).getAttribute('role')).toBe('status')
  })

  it('shows and copies the install ID that device-state requests carry', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText },
    })
    const services = testServices()
    const { getByRole, getByText, findByText } = settingsAt(
      '/settings/general',
      services,
    )

    const id = services.deviceState.deviceId
    // The whole id, not a prefix: it is read off the screen and matched
    // against log lines when the clipboard is not an option.
    expect(getByText(id).textContent).toBe(id)
    fireEvent.click(getByRole('button', { name: 'Copy install ID' }))
    await waitFor(() => expect(writeText).toHaveBeenCalledWith(id))
    expect((await findByText('Copied')).getAttribute('role')).toBe('status')
  })

  it('hides the server panel in a browser, where the server is not a choice', () => {
    // `browserPlatform().defaultApiBaseUrl` is `'/'`, so offering to "change"
    // the server would be offering to break a same-origin deployment.
    const { queryByRole } = settingsAt('/settings/accounts', testServices())

    expect(queryByRole('button', { name: 'Change server' })).toBe(null)
  })

  it('says no server is configured rather than naming the browser default', () => {
    // The panel reads the base URL through the graph's platform, not a fresh
    // `browserPlatform()`. With nothing stored and nothing baked in, the shell
    // has no default at all — asking the browser instead answers `'/'`, and
    // the one build that can reach this panel would show "Server: /", which
    // is not an address and not where it is pointed.
    const services = testServices()
    const shell = {
      ...services,
      platform: { ...services.platform, defaultApiBaseUrl: null },
    }
    const { getByText, getByRole } = settingsAt('/settings/accounts', shell)

    expect(getByRole('button', { name: 'Change server' })).toBeTruthy()
    expect(getByText('No server configured.')).toBeTruthy()
  })

  it.each([
    ['Sign out', 'Sign out anyway'],
    ['Change server', 'Change server anyway'],
  ])(
    'can finish %s when push cleanup cannot reach Axon',
    async (action, fallback) => {
      const storage = memoryStorage({
        [serverUrl.SERVER_URL_KEY]: TEST_BASE_URL,
        'axon.settings': JSON.stringify({
          version: 1,
          messageNotifications: true,
        }),
      })
      let finishKeychainDelete!: () => void
      const keychainDelete = new Promise<void>((resolve) => {
        finishKeychainDelete = resolve
      })
      const secure = Object.assign(
        memoryStorage({ 'axon.token': 'old-token' }),
        {
          settled: vi.fn(() => keychainDelete),
        },
      )
      const session = memoryStorage()
      const deleted = vi.fn()
      server.use(
        http.get(`${TEST_BASE_URL}/v1/*`, () => HttpResponse.error()),
        http.put(`${TEST_BASE_URL}/v1/push/registrations`, () =>
          HttpResponse.json({ data: { id: ACCOUNT } }),
        ),
        http.delete(
          `${TEST_BASE_URL}/v1/push/registrations/${ACCOUNT}`,
          ({ request }) => {
            deleted(request.headers.get('Authorization'))
            return HttpResponse.error()
          },
        ),
      )
      const services = createServices(storage, session, {
        ...browserPlatform(),
        defaultApiBaseUrl: null,
        secureStorage: secure,
        notificationPermission: async () => 'granted',
        remotePush: {
          provider: 'apns',
          deviceToken: async () => ({
            token: 'test-device',
            environment: 'sandbox',
          }),
          deliveredEventIds: async () => [],
          onWake: () => () => {},
          postCollapsed: async () => {},
        },
      })
      const localBarrier = vi.fn()
      services.auth.onBeforeSignOut(localBarrier)
      const reload = vi.fn()
      const disconnect = serverUrl.disconnectFromServer
      vi.spyOn(serverUrl, 'disconnectFromServer').mockImplementation(
        (_storage, clear, _reload, _session, keychain) =>
          disconnect(storage, clear, reload, session, keychain),
      )

      const { getByRole, queryByRole, findByRole, getByText } = settingsAt(
        '/settings/accounts',
        services,
      )
      await waitFor(() =>
        expect(storage.getItem(PUSH_REGISTRATION_KEY)).toBe(
          JSON.stringify({ id: ACCOUNT }),
        ),
      )
      expect(queryByRole('button', { name: fallback })).toBeNull()
      fireEvent.click(getByRole('button', { name: action }))
      const confirm = await findByRole('button', { name: fallback })
      expect(getByText(/may still send notifications/)).toBeTruthy()
      expect(services.auth.signedIn.value).toBe(true)
      expect(storage.getItem(serverUrl.SERVER_URL_KEY)).toBe(TEST_BASE_URL)
      expect(reload).not.toHaveBeenCalled()

      fireEvent.click(confirm)
      await waitFor(() => expect(services.auth.signedIn.value).toBe(false))
      expect(deleted.mock.calls).toEqual([['Bearer old-token']])
      expect(localBarrier).toHaveBeenCalledTimes(2)
      expect(secure.getItem('axon.token')).toBeNull()
      expect(storage.getItem(PUSH_REGISTRATION_KEY)).toBeNull()
      if (action === 'Change server') {
        expect(secure.settled).toHaveBeenCalled()
        expect(storage.getItem(serverUrl.SERVER_URL_KEY)).toBe(TEST_BASE_URL)
        expect(reload).not.toHaveBeenCalled()
        finishKeychainDelete()
        await waitFor(() => expect(reload).toHaveBeenCalledWith('/'))
        expect(storage.getItem(serverUrl.SERVER_URL_KEY)).toBeNull()
      } else {
        expect(storage.getItem(serverUrl.SERVER_URL_KEY)).toBe(TEST_BASE_URL)
        expect(reload).not.toHaveBeenCalled()
      }
    },
  )
})

function mockNavigatorProperty(
  name: keyof Navigator,
  value: unknown,
): () => void {
  const original =
    Object.getOwnPropertyDescriptor(Navigator.prototype, name) ??
    Object.getOwnPropertyDescriptor(navigator, name)
  Object.defineProperty(navigator, name, {
    configurable: true,
    get: () => value,
  })
  return () => {
    if (original !== undefined) {
      Object.defineProperty(navigator, name, original)
    } else {
      delete (navigator as unknown as Record<string, unknown>)[name]
    }
  }
}

describe('the update control', () => {
  function renderWith(platform?: { updatesFromOrigin: boolean }) {
    const services = testServices(platform === undefined ? {} : { platform })
    return settingsAt('/settings/general', services)
  }

  it('offers a check in a browser, where a deploy can replace the bundle', () => {
    const { getByRole } = renderWith()
    expect(getByRole('button', { name: 'Check for updates' })).toBeTruthy()
  })

  it('says how updates arrive in a packaged build, and claims nothing else', () => {
    // The shell's bundle is its binary, so this control could only ever answer
    // "This is the latest version" — a currency claim it cannot establish,
    // and one that would be wrong the moment a newer release exists.
    const { queryByRole, getByText } = renderWith({ updatesFromOrigin: false })

    expect(queryByRole('button', { name: 'Check for updates' })).toBeNull()
    expect(getByText('Updates arrive by installing a new build.')).toBeTruthy()
    // The build id stays: it is what a bug report actually needs.
    expect(getByText(BUILD_INFO.displayVersion)).toBeTruthy()
  })
})

describe('the settings a browser grants', () => {
  function renderWith(platform?: { browserCanAdoptApp: boolean }) {
    const services = testServices(platform === undefined ? {} : { platform })
    return settingsAt('/settings/general', services)
  }

  it('offers the home screen and matrix: link settings in a browser', () => {
    const { getByText, getByLabelText } = renderWith()
    expect(getByText('Matrix links')).toBeTruthy()
    expect(getByLabelText('Handle matrix: links')).toBeTruthy()
  })

  it('offers neither in a packaged shell, rather than offering them dead', () => {
    // Both ask the *browser* for something: adopt this page onto a home
    // screen, register this origin as a scheme handler. In an installed app
    // there is no page to adopt and `matrix:` is claimed by the bundle, so the
    // controls would render disabled under an explanation about "this
    // browser" — in something that is not one.
    const { queryByText, queryByLabelText } = renderWith({
      browserCanAdoptApp: false,
    })

    expect(queryByText('Matrix links')).toBeNull()
    expect(queryByLabelText('Handle matrix: links')).toBeNull()
  })
})

describe('message notifications', () => {
  it('asks from the opt-in checkbox and then reports the grant', async () => {
    const requestNotificationPermission = vi.fn(() =>
      Promise.resolve('granted' as const),
    )
    const services = testServices({
      platform: {
        browserCanAdoptApp: false,
        notificationPermission: () => Promise.resolve('default'),
        requestNotificationPermission,
      },
    })
    const { findByRole, findByText, queryByText } = settingsAt(
      '/settings/notifications',
      services,
    )

    expect(queryByText('Matrix links')).toBeNull()
    expect(
      await findByText(
        'Off until you turn it on. A permission used for the app-icon badge does not turn this on, and a desktop app does not ask on its own.',
      ),
    ).toBeTruthy()
    const checkbox = await findByRole('checkbox', {
      name: 'Message notifications',
    })
    expect((checkbox as HTMLInputElement).checked).toBe(false)
    fireEvent.click(checkbox)
    expect(requestNotificationPermission).toHaveBeenCalledTimes(1)
    expect(services.settings.messageNotifications.value).toBe(true)
    expect(
      await findByText(
        'Notifications are allowed. Banners and sounds follow your system settings.',
      ),
    ).toBeTruthy()
  })

  it('offers notify-while-on-screen once message notifications are on', async () => {
    const services = testServices({
      platform: {
        notificationPermission: () => Promise.resolve('granted'),
      },
    })
    const { findByRole, findByText } = settingsAt(
      '/settings/notifications',
      services,
    )
    const checkbox = (await findByRole('checkbox', {
      name: 'Notify while Axon is on screen',
    })) as HTMLInputElement
    expect(checkbox.checked).toBe(true)
    expect(checkbox.disabled).toBe(true)

    act(() => {
      services.settings.messageNotifications.value = true
    })
    expect(checkbox.disabled).toBe(false)
    expect(
      await findByText(
        'Messages in other rooms notify while you are using Axon.',
      ),
    ).toBeTruthy()
    fireEvent.click(checkbox)
    expect(services.settings.notifyWhileVisible.value).toBe(false)
    expect(
      await findByText(
        'Notifications appear only while you are in another window or tab, or Axon is minimized.',
      ),
    ).toBeTruthy()
  })

  it('says a push device alerts only in the background when notify-while-on-screen is off', async () => {
    server.use(
      http.get(`${TEST_BASE_URL}/v1/status`, () =>
        HttpResponse.json({
          data: {
            backfill: { paused: false, free_bytes: 0, accounts: [] },
            push: { apns: true, fcm: true },
          },
        }),
      ),
    )
    const services = testServices({
      platform: {
        notificationPermission: () => Promise.resolve('granted'),
        remotePush: {
          provider: 'fcm',
          deviceToken: () =>
            Promise.resolve({ token: 'device', environment: 'production' }),
          deliveredEventIds: () => Promise.resolve([]),
          onWake: () => () => {},
          postCollapsed: () => Promise.resolve(),
        },
      },
    })
    services.settings.messageNotifications.value = true
    services.settings.notifyWhileVisible.value = false
    const { findByText } = settingsAt('/settings/notifications', services)
    expect(
      await findByText(
        'Notifications arrive only while Axon is in the background.',
      ),
    ).toBeTruthy()
  })

  it('does not promise background alerts when push registration failed', async () => {
    server.use(
      http.get(`${TEST_BASE_URL}/v1/status`, () =>
        HttpResponse.json({
          data: {
            backfill: { paused: false, free_bytes: 0, accounts: [] },
            push: { apns: true, fcm: true },
          },
        }),
      ),
    )
    const services = testServices({
      platform: {
        notificationPermission: () => Promise.resolve('granted'),
        remotePush: {
          provider: 'fcm',
          deviceToken: () =>
            Promise.resolve({ token: 'device', environment: 'production' }),
          deliveredEventIds: () => Promise.resolve([]),
          onWake: () => () => {},
          postCollapsed: () => Promise.resolve(),
        },
      },
    })
    services.settings.messageNotifications.value = true
    services.settings.notifyWhileVisible.value = false
    services.remotePushError.value =
      'Axon could not register this device for push.'
    const { findByText, queryByText } = settingsAt(
      '/settings/notifications',
      services,
    )
    expect(
      await findByText(
        "Push isn't working on this device, so Axon can't notify you while it's in the background.",
      ),
    ).toBeTruthy()
    expect(
      queryByText('Notifications arrive only while Axon is in the background.'),
    ).toBeNull()
  })

  it('does not describe a browser without notifications as blocked in system settings', async () => {
    const services = testServices({
      platform: {
        notificationPermission: () => Promise.resolve('unsupported'),
        requestNotificationPermission: () => Promise.resolve('unsupported'),
      },
    })
    const { findByText, queryByText } = settingsAt(
      '/settings/notifications',
      services,
    )
    expect(
      await findByText(
        "This browser can't show a message notification from the page.",
      ),
    ).toBeTruthy()
    expect(queryByText(/system settings/)).toBeNull()
  })

  it('leaves the opt-in off when the permission request fails', async () => {
    const services = testServices({
      platform: {
        notificationPermission: () => Promise.resolve('default'),
        requestNotificationPermission: () => Promise.reject(new Error('nope')),
      },
    })
    const { findByRole, findByText } = settingsAt(
      '/settings/notifications',
      services,
    )
    fireEvent.click(
      await findByRole('checkbox', { name: 'Message notifications' }),
    )
    expect(
      await findByText("Axon couldn't ask for permission. Try again."),
    ).toBeTruthy()
    expect(services.settings.messageNotifications.value).toBe(false)
  })

  it('offers a disclosure choice only when this device can register for push', async () => {
    const browser = testServices()
    const hidden = settingsAt('/settings/notifications', browser)
    expect(hidden.queryByRole('radio', { name: 'New activity' })).toBeNull()
    hidden.unmount()

    server.use(
      http.get(`${TEST_BASE_URL}/v1/status`, () =>
        HttpResponse.json({
          data: {
            backfill: { paused: false, free_bytes: 0, accounts: [] },
            push: { apns: false, fcm: true },
          },
        }),
      ),
    )
    const services = testServices({
      platform: {
        remotePush: {
          provider: 'apns',
          deviceToken: () =>
            Promise.resolve({ token: 'device', environment: 'sandbox' }),
          deliveredEventIds: () => Promise.resolve([]),
          onWake: () => () => {},
          postCollapsed: () => Promise.resolve(),
        },
      },
    })
    services.remotePushError.value =
      'Axon could not register this device for push.'
    const { findByRole, findByText } = settingsAt(
      '/settings/notifications',
      services,
    )
    expect(
      (
        (await findByRole('radio', {
          name: 'New activity',
        })) as HTMLInputElement
      ).checked,
    ).toBe(true)
    fireEvent.click(await findByRole('radio', { name: 'Preview' }))
    expect(services.settings.pushDisclosure.value).toBe('preview')
    expect(
      await findByText(
        'This server has not loaded the Apple push key. Axon still registers this device.',
      ),
    ).toBeTruthy()
    expect(
      await findByText('Axon could not register this device for push.'),
    ).toBeTruthy()
  })
})

describe('the app icon badge', () => {
  let restoreNavigator: (() => void) | null = null

  afterEach(() => {
    restoreNavigator?.()
    restoreNavigator = null
  })

  function asUserAgent(userAgent: string, touchPoints?: number): void {
    const restoreAgent = mockNavigatorProperty('userAgent', userAgent)
    const restoreTouch =
      touchPoints === undefined
        ? null
        : mockNavigatorProperty('maxTouchPoints', touchPoints)
    restoreNavigator = () => {
      restoreTouch?.()
      restoreAgent()
    }
  }

  it('says the Android launcher cannot show the count', () => {
    const { getByText, queryByText } = settingsAt(
      '/settings/notifications',
      testServices({
        platform: { browserCanAdoptApp: false, iconBadgeSupport: 'none' },
      }),
    )
    expect(
      getByText(
        'Not available on Android. The launcher does not show this count.',
      ),
    ).toBeTruthy()
    expect(queryByText(/Not available in this browser/)).toBeNull()
    expect(queryByText(/Unity unread count/)).toBeNull()
  })

  it('does not read notification permission for a badge note that ignores it', async () => {
    const notificationPermission = vi.fn(() =>
      Promise.resolve('default' as const),
    )
    settingsAt(
      '/settings/notifications',
      testServices({
        platform: {
          browserCanAdoptApp: false,
          iconBadgeSupport: 'launcher-dependent',
          notificationPermission,
        },
      }),
    )
    // Message notifications still read it once. The badge section must not
    // add a second call on a desktop shell.
    await waitFor(() => expect(notificationPermission).toHaveBeenCalledTimes(1))
  })

  it('says a Linux shell badges only through a Unity launcher', () => {
    const { getByText, queryByText } = settingsAt(
      '/settings/notifications',
      testServices({
        platform: {
          browserCanAdoptApp: false,
          iconBadgeSupport: 'launcher-dependent',
        },
      }),
    )
    expect(
      getByText(
        'Shown when the desktop launcher supports a Unity unread count. Other desktops leave the icon unchanged.',
      ),
    ).toBeTruthy()
    expect(queryByText(/Not available in this browser/)).toBeNull()
  })

  it('asks an iOS shell for notification permission without enabling message notifications', async () => {
    const requestNotificationPermission = vi.fn(() =>
      Promise.resolve('granted' as const),
    )
    const services = testServices({
      platform: {
        browserCanAdoptApp: false,
        iconBadgeSupport: 'permission',
        notificationPermission: () => Promise.resolve('default'),
        requestNotificationPermission,
      },
    })
    const { findByRole, findByText, queryByRole, queryByText } = settingsAt(
      '/settings/notifications',
      services,
    )
    expect(queryByText(/Safari only displays this badge/)).toBeNull()
    expect(
      await findByText(/does not turn on message notifications/),
    ).toBeTruthy()
    // No remote push here, so no server-kept badge to explain.
    expect(queryByText(/does not update while Axon is suspended/)).toBeNull()
    fireEvent.click(
      await findByRole('button', {
        name: 'Allow notifications to enable the badge',
      }),
    )
    expect(requestNotificationPermission).toHaveBeenCalledTimes(1)
    expect(services.settings.messageNotifications.value).toBe(false)
    await waitFor(() =>
      expect(
        queryByRole('button', {
          name: 'Allow notifications to enable the badge',
        }),
      ).toBeNull(),
    )
  })

  it('tells an APNs shell the suspended badge needs message notifications, only while that is the gap', async () => {
    const services = testServices({
      platform: {
        browserCanAdoptApp: false,
        iconBadgeSupport: 'permission',
        notificationPermission: () => Promise.resolve('granted'),
        remotePush: {
          provider: 'apns',
          deviceToken: () =>
            Promise.resolve({ token: 'device', environment: 'sandbox' }),
          deliveredEventIds: () => Promise.resolve([]),
          onWake: () => () => {},
          postCollapsed: () => Promise.resolve(),
        },
      },
    })
    const note =
      'Message notifications are off, so this count does not update while Axon is suspended.'
    const { findByText, queryByText } = settingsAt(
      '/settings/notifications',
      services,
    )
    // The defaults: badge on, message notifications off.
    expect(services.settings.appBadgeEnabled.value).toBe(true)
    expect(services.settings.messageNotifications.value).toBe(false)
    expect(await findByText(note)).toBeTruthy()

    act(() => {
      services.settings.messageNotifications.value = true
    })
    await waitFor(() => expect(queryByText(note)).toBeNull())

    act(() => {
      services.settings.messageNotifications.value = false
      services.settings.appBadgeEnabled.value = false
    })
    await waitFor(() => expect(queryByText(note)).toBeNull())
  })

  it('points a denied iOS shell at Settings', async () => {
    const { findByText, queryByRole } = settingsAt(
      '/settings/notifications',
      testServices({
        platform: {
          browserCanAdoptApp: false,
          iconBadgeSupport: 'permission',
          notificationPermission: () => Promise.resolve('denied'),
        },
      }),
    )
    expect(
      await findByText(
        'Enable notifications for Axon in Settings, then reopen Axon.',
      ),
    ).toBeTruthy()
    expect(
      queryByRole('button', {
        name: 'Allow notifications to enable the badge',
      }),
    ).toBeNull()
  })

  it('does not treat a touch-screen Mac user agent as an iOS shell', async () => {
    // An iPad webview can claim to be a Mac. The badge note follows the
    // capability the shell was built with, not that string.
    asUserAgent(
      'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Safari/605.1.15',
      5,
    )
    const notificationPermission = vi.fn(() =>
      Promise.resolve('default' as const),
    )
    const { queryByRole, queryByText } = settingsAt(
      '/settings/notifications',
      testServices({
        platform: {
          browserCanAdoptApp: false,
          iconBadgeSupport: 'native',
          notificationPermission,
        },
      }),
    )
    // Message notifications still read permission once. The badge section
    // must not add a second call, and must not offer the iOS button.
    await waitFor(() => expect(notificationPermission).toHaveBeenCalledTimes(1))
    expect(
      queryByRole('button', {
        name: 'Allow notifications to enable the badge',
      }),
    ).toBeNull()
    expect(queryByText(/Safari only displays this badge/)).toBeNull()
    expect(queryByText(/Not available in this browser/)).toBeNull()
  })

  it('explains a browser whose Badging API is absent', () => {
    const { getByText } = settingsAt('/settings/general', testServices())
    expect(getByText(/Not available in this browser right now/)).toBeTruthy()
  })
})
