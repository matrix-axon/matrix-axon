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
import { LocationProvider } from 'preact-iso'
import {
  afterAll,
  afterEach,
  beforeAll,
  describe,
  expect,
  it,
  vi,
} from 'vitest'
import { ServicesContext, type AppServices } from '../../services'
import type { BrowserQrAdapter } from '../../qr/browser-qr'
import {
  TEST_BASE_URL,
  UNKNOWN_BACKUP,
  testServices,
} from '../../test/services'
import { AccountsPage } from './AccountsPage'

const ENABLED_BACKUP = {
  exists_on_server: true,
  this_device_uploading: true,
  backup_state: 'enabled',
  recovery_state: 'enabled',
} as const

const ALICE = {
  account_id: '6b53f7f0-0000-4000-8000-000000000001',
  user_id: '@alice:example.org',
  homeserver_url: 'https://matrix.example.org',
  device_id: 'AXONDEV',
  state: 'active',
  verified: true,
  backup: ENABLED_BACKUP,
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
}
const BOB = {
  ...ALICE,
  account_id: '6b53f7f0-0000-4000-8000-000000000002',
  user_id: '@bob:example.org',
  device_id: null,
  state: 'deactivated',
  verified: null,
  backup: UNKNOWN_BACKUP,
}
const CAROL = {
  ...BOB,
  account_id: '6b53f7f0-0000-4000-8000-000000000003',
  user_id: '@carol:example.org',
}
const STATUS = {
  backfill: {
    paused: true,
    reason: 'low_disk',
    free_bytes: 2 * 1024 ** 3,
    accounts: [
      {
        account_id: ALICE.account_id,
        events: 1234,
        rooms_total: 10,
        rooms_backfilled: 7,
        complete: false,
      },
    ],
  },
}

// A structurally valid Matrix recovery key (see recovery-key.test.ts); the
// Recover button gates on this shape, so the form tests must use a real one.
const VALID_KEY = 'EsT1 t3bE JPZs Bz9H xApv jfQh PY9X gmGM bhbN Kz2L 2t9n aeKB'

let profileAccountIds: string[] = []

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  cleanup()
  server.resetHandlers()
  window.history.replaceState(null, '', '/')
  vi.unstubAllGlobals()
})
afterAll(() => server.close())

function renderPage(
  accounts: unknown[] | (() => unknown[]) = [ALICE, BOB],
  qr?: BrowserQrAdapter,
  status: unknown = STATUS,
) {
  profileAccountIds = []
  server.use(
    http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
      HttpResponse.json({
        data: typeof accounts === 'function' ? accounts() : accounts,
      }),
    ),
    http.get(`${TEST_BASE_URL}/v1/status`, () =>
      HttpResponse.json({ data: status }),
    ),
    http.get(
      `${TEST_BASE_URL}/v1/accounts/:accountId/users/:userId/profile`,
      ({ params }) => {
        const userId = String(params.userId)
        profileAccountIds.push(String(params.accountId))
        return HttpResponse.json({
          data: {
            user_id: userId,
            display_name: userId === ALICE.user_id ? 'Alice Example' : null,
            avatar_url: null,
          },
        })
      },
    ),
    http.get(
      `${TEST_BASE_URL}/v1/accounts/:accountId/devices`,
      ({ params }) => {
        const accountId = String(params.accountId)
        if (accountId !== ALICE.account_id) {
          return HttpResponse.json({
            data: { user_id: BOB.user_id, devices: [] },
          })
        }
        return HttpResponse.json({
          data: {
            user_id: ALICE.user_id,
            devices: [
              {
                device_id: 'AXONDEV',
                display_name: 'axon',
                is_verified: true,
                is_cross_signed_by_owner: true,
                local_trust_state: 'verified',
                algorithms: [],
              },
            ],
          },
        })
      },
    ),
  )
  const services: AppServices = testServices({ qr })
  const utils = render(
    <ServicesContext.Provider value={services}>
      <LocationProvider>
        <AccountsPage />
      </LocationProvider>
    </ServicesContext.Provider>,
  )
  return { services, ...utils }
}

it.each([
  ['enabled', 'reset'],
  ['incomplete', 'reset'],
  ['disabled', 'setup'],
  ['unknown', 'both'],
] as const)(
  'offers the applicable recovery action when recovery is %s',
  async (state, action) => {
    const otherActive = {
      ...CAROL,
      state: 'active',
      backup: { ...UNKNOWN_BACKUP, recovery_state: state },
    }
    const { findByText, services } = renderPage([ALICE, BOB, otherActive])
    const other = within(
      (await findByText(CAROL.user_id, { selector: 'li.card *' })).closest(
        'li',
      )!,
    )
    const inactive = within((await findByText(BOB.user_id)).closest('li')!)
    const setup = { name: 'Set up encryption recovery' }
    const reset = { name: 'Reset encryption recovery' }
    expect(inactive.queryByRole('button', setup)).toBeNull()
    expect(inactive.queryByRole('button', reset)).toBeNull()
    expect(other.queryByRole('button', setup) !== null).toBe(action !== 'reset')
    expect(other.queryByRole('button', reset) !== null).toBe(action !== 'setup')
    const mode = action === 'setup' ? 'setup' : 'reset'
    fireEvent.click(other.getByRole('button', mode === 'setup' ? setup : reset))
    expect(services.encryptionRecovery.value).toEqual({
      accountId: CAROL.account_id,
      userId: CAROL.user_id,
      homeserverUrl: CAROL.homeserver_url,
      mode,
    })
  },
)

describe('Exclude insecure devices', () => {
  const path = `${TEST_BASE_URL}/v1/accounts/${ALICE.account_id}/exclude_insecure_devices`

  it('reviews impact per account and requires a second confirmation for a stale token', async () => {
    let enabled = false
    const writes: unknown[] = []
    server.use(
      http.get(`${path}/impact`, () =>
        HttpResponse.json({
          data: {
            acknowledgement_token: 'before',
            rooms: [
              { room_id: '!old:hs', member_user_ids: ['@old-bridge:hs'] },
            ],
          },
        }),
      ),
      http.put(path, async ({ request }) => {
        const body = (await request.json()) as { enabled: boolean }
        writes.push(body)
        if (writes.length === 1)
          return HttpResponse.json(
            {
              error: {
                code: 'impact_acknowledgement_required',
                message: 'stale',
              },
              impact: {
                acknowledgement_token: 'after',
                rooms: [
                  { room_id: '!new:hs', member_user_ids: ['@new-bridge:hs'] },
                  { room_id: '!another:hs', member_user_ids: ['@member:hs'] },
                ],
              },
            },
            { status: 409 },
          )
        enabled = body.enabled
        return HttpResponse.json({ data: { enabled } })
      }),
    )
    const { findAllByRole, findByRole, queryByRole } = renderPage(() => [
      { ...ALICE, exclude_insecure_devices: enabled },
      { ...BOB, state: 'active', exclude_insecure_devices: false },
      CAROL,
    ])
    const [aliceButton, bobButton] = await findAllByRole('button', {
      name: 'Exclude insecure devices',
    })
    const cardStatus = (button: HTMLElement) =>
      within(button.closest('li')!).getByRole('status', {
        name: 'Exclude insecure devices status',
      })
    expect(cardStatus(aliceButton).textContent).toBe('Off')
    expect(cardStatus(bobButton).textContent).toBe('Off')
    expect(queryByRole('dialog')).toBeNull()
    fireEvent.click(aliceButton)
    const alice = within(
      await findByRole('dialog', { name: 'Exclude insecure devices' }),
    )
    const status = alice.getByRole('status', {
      name: 'Exclude insecure devices status',
    })
    expect(status.textContent).toBe('Off')
    expect(alice.getByText(ALICE.user_id)).toBeTruthy()
    expect(alice.getByRole('link', { name: 'MSC4153' })).toBeTruthy()
    expect(
      alice.getByText(
        'Messages decrypted before you enable this feature will stay visible.',
      ),
    ).toBeTruthy()
    expect(alice.queryByText(/members with affected devices/)).toBeNull()
    expect(alice.queryByRole('button', { name: 'Enable' })).toBeNull()
    fireEvent.click(alice.getByRole('button', { name: 'Review impact' }))
    const showRooms = await alice.findByRole('button', { name: 'Show rooms' })
    expect(
      alice.getByText(/1 room has members with affected devices/),
    ).toBeTruthy()
    expect(alice.queryByText('@old-bridge:hs')).toBeNull()
    fireEvent.click(showRooms)
    expect(await alice.findByText('@old-bridge:hs')).toBeTruthy()
    expect(writes).toEqual([])
    fireEvent.click(alice.getByRole('button', { name: 'Enable' }))
    expect(alice.getByText('Saving…')).toBeTruthy()
    expect(status.textContent).toBe('Off')
    expect(await alice.findByRole('alert')).toBeTruthy()
    expect(
      alice.getByText(/2 rooms have members with affected devices/),
    ).toBeTruthy()
    expect(alice.queryByText('@new-bridge:hs')).toBeNull()
    fireEvent.click(alice.getByRole('button', { name: 'Show rooms' }))
    expect(await alice.findByText('@new-bridge:hs')).toBeTruthy()
    expect(alice.getByRole('alert').textContent).toMatch(/impact changed/)
    expect(alice.queryByText('@old-bridge:hs')).toBeNull()
    expect(writes).toEqual([{ enabled: true, acknowledgement_token: 'before' }])

    fireEvent.click(alice.getByRole('button', { name: 'Enable' }))
    await waitFor(() => {
      expect(status.textContent).toBe('On')
      expect(alice.queryByText('Saving…')).toBeNull()
    })
    expect(alice.getByRole('link', { name: 'MSC4153' })).toBeTruthy()
    expect(cardStatus(aliceButton).textContent).toBe('On')
    expect(cardStatus(bobButton).textContent).toBe('Off')
    fireEvent.click(alice.getByRole('button', { name: 'Review impact' }))
    fireEvent.click(await alice.findByRole('button', { name: 'Show rooms' }))
    expect(alice.getByText('@old-bridge:hs')).toBeTruthy()
    expect(alice.queryByRole('button', { name: 'Enable' })).toBeNull()
    expect(writes).toHaveLength(2)
    fireEvent.click(alice.getByRole('button', { name: 'Turn off' }))
    await waitFor(() =>
      expect(writes).toEqual([
        { enabled: true, acknowledgement_token: 'before' },
        { enabled: true, acknowledgement_token: 'after' },
        { enabled: false },
      ]),
    )
    await waitFor(() => {
      expect(status.textContent).toBe('Off')
      expect(alice.queryByText('Saving…')).toBeNull()
    })
    expect(cardStatus(aliceButton).textContent).toBe('Off')
    fireEvent.click(alice.getByRole('button', { name: 'Close' }))
    expect(queryByRole('dialog')).toBeNull()
    fireEvent.click(bobButton)
    const bob = within(
      await findByRole('dialog', { name: 'Exclude insecure devices' }),
    )
    expect(bob.getByText(BOB.user_id)).toBeTruthy()
    expect(
      bob.getByRole('status', { name: 'Exclude insecure devices status' })
        .textContent,
    ).toBe('Off')
    expect(bob.queryByText('@new-bridge:hs')).toBeNull()
  })

  it.each([{ impact: null }, {}])(
    'requires a fresh review when the conflict provides no replacement impact (%j)',
    async (payload) => {
      let reads = 0
      let enabled = false
      const writes: unknown[] = []
      server.use(
        http.get(`${path}/impact`, () =>
          HttpResponse.json({
            data: {
              acknowledgement_token: `review-${++reads}`,
              rooms: [],
            },
          }),
        ),
        http.put(path, async ({ request }) => {
          writes.push(await request.json())
          if (writes.length === 1)
            return HttpResponse.json(
              {
                error: {
                  code: 'impact_acknowledgement_required',
                  message: 'stale',
                },
                ...payload,
              },
              { status: 409 },
            )
          enabled = true
          return HttpResponse.json({ data: { enabled } })
        }),
      )
      const { findByRole } = renderPage(() => [
        { ...ALICE, exclude_insecure_devices: enabled },
      ])
      fireEvent.click(
        await findByRole('button', { name: 'Exclude insecure devices' }),
      )
      const setting = within(
        await findByRole('dialog', { name: 'Exclude insecure devices' }),
      )
      fireEvent.click(setting.getByRole('button', { name: 'Review impact' }))
      fireEvent.click(await setting.findByRole('button', { name: 'Enable' }))

      expect((await setting.findByRole('alert')).textContent).toMatch(
        /Select Review impact again/,
      )
      expect(setting.queryByRole('button', { name: 'Enable' })).toBeNull()
      expect(setting.queryByRole('button', { name: 'Show rooms' })).toBeNull()
      expect(reads).toBe(1)
      fireEvent.click(setting.getByRole('button', { name: 'Review impact' }))
      fireEvent.click(await setting.findByRole('button', { name: 'Enable' }))

      await waitFor(() =>
        expect(
          setting.getByRole('status', {
            name: 'Exclude insecure devices status',
          }).textContent,
        ).toBe('On'),
      )
      expect(writes).toEqual([
        { enabled: true, acknowledgement_token: 'review-1' },
        { enabled: true, acknowledgement_token: 'review-2' },
      ])
    },
  )

  it.each(['own_device_not_cross_signed', 'own_identity_not_verified'])(
    'offers verification and recovery after %s with an empty impact',
    async (code) => {
      let requestBody: unknown
      server.use(
        http.get(`${path}/impact`, () =>
          HttpResponse.json({
            data: { acknowledgement_token: 'empty', rooms: [] },
          }),
        ),
        http.put(path, async ({ request }) => {
          requestBody = await request.json()
          return HttpResponse.json(
            {
              error: { code, message: 'Verify your account before enabling.' },
            },
            { status: 409 },
          )
        }),
      )
      const { findByRole, findByLabelText, queryByRole, services } = renderPage(
        [{ ...ALICE, exclude_insecure_devices: false }],
      )
      const opener = await findByRole('button', {
        name: 'Exclude insecure devices',
      })
      const open = async () => {
        fireEvent.click(opener)
        const setting = within(
          await findByRole('dialog', { name: 'Exclude insecure devices' }),
        )
        fireEvent.click(setting.getByRole('button', { name: 'Review impact' }))
        expect(
          await setting.findByText(
            /0 rooms have members with affected devices/,
          ),
        ).toBeTruthy()
        fireEvent.click(setting.getByRole('button', { name: 'Enable' }))
        expect(await setting.findByRole('alert')).toBeTruthy()
        return setting
      }
      const setting = await open()
      expect(requestBody).toEqual({
        enabled: true,
        acknowledgement_token: 'empty',
      })
      expect(
        setting.getByRole('status', { name: 'Exclude insecure devices status' })
          .textContent,
      ).toBe('Off')
      fireEvent.click(setting.getByRole('button', { name: 'Verify device' }))
      expect(services.verification.picker.value?.accountId).toBe(
        ALICE.account_id,
      )
      expect(queryByRole('dialog')).toBeNull()
      const reopened = await open()
      fireEvent.click(reopened.getByRole('button', { name: 'Recover keys' }))
      const recovery = await findByLabelText('Recovery key')
      expect(queryByRole('dialog')).toBeNull()
      await waitFor(() => expect(document.activeElement).toBe(recovery))
    },
  )
})

it('opens only the linked account’s recovery form and shows its own-identity warning', async () => {
  window.history.replaceState(
    null,
    '',
    `/settings/accounts?recover=${ALICE.account_id}`,
  )
  const { findByLabelText, getAllByLabelText, getByText } = renderPage([
    { ...ALICE, own_identity_changed: true, verified: false },
    { ...BOB, state: 'active' },
  ])

  const input = await findByLabelText('Recovery key')
  expect(getAllByLabelText('Recovery key')).toHaveLength(1)
  expect(input.closest('li')?.textContent).toContain(ALICE.user_id)
  expect(getByText(/Your Matrix identity changed/).closest('li')).toBe(
    input.closest('li'),
  )
  await waitFor(() => expect(document.activeElement).toBe(input))
})

describe('AccountsPage', () => {
  it('lists accounts with state and verification badges', async () => {
    const { findByText, getByText } = renderPage()

    expect(await findByText('@alice:example.org')).toBeTruthy()
    expect(getByText('@bob:example.org')).toBeTruthy()
    expect(getByText('verified')).toBeTruthy()
    expect(getByText('deactivated')).toBeTruthy()
  })

  it('offers Verify device on an active account', async () => {
    const { findByRole } = renderPage([{ ...ALICE, device_id: 'AXON' }])
    expect(await findByRole('button', { name: 'Verify device' })).toBeTruthy()
  })

  it('Verify device requests the shell picker instead of mounting one', async () => {
    const { findByRole, queryByRole, services } = renderPage()
    fireEvent.click(await findByRole('button', { name: 'Verify device' }))
    expect(
      queryByRole('dialog', { name: 'Verify with another device' }),
    ).toBeNull()
    expect(services.verification.picker.value).toEqual({
      accountId: ALICE.account_id,
      ownDeviceId: ALICE.device_id,
    })
  })

  it('shows a fetched display name below the Matrix user ID', async () => {
    const { findByText, getByText } = renderPage()

    expect(await findByText('Alice Example')).toBeTruthy()
    expect(getByText('@alice:example.org')).toBeTruthy()
    expect(getByText(ALICE.account_id)).toBeTruthy()
  })

  it('keeps the display name draft after a rejected account profile update', async () => {
    const { findByRole, findByText, getByText } = renderPage()
    const calls: { accountId: string; body: unknown }[] = []
    server.use(
      http.put(
        `${TEST_BASE_URL}/v1/accounts/:accountId/profile/display_name`,
        async ({ params, request }) => {
          calls.push({
            accountId: String(params.accountId),
            body: await request.json(),
          })
          return HttpResponse.json(
            {
              error: {
                code: 'upstream_error',
                message: 'Homeserver rejected the change',
              },
            },
            { status: 502 },
          )
        },
      ),
    )

    fireEvent.click(await findByRole('button', { name: 'Edit profile' }))
    const editor = within(
      await findByRole('form', { name: `Edit profile for ${ALICE.user_id}` }),
    )
    const name = editor.getByRole('textbox', {
      name: 'Display name',
    }) as HTMLInputElement
    fireEvent.input(name, { target: { value: 'Alice Updated' } })
    fireEvent.click(editor.getByRole('button', { name: 'Save profile' }))

    expect(await findByText(/Homeserver rejected the change/)).toBeTruthy()
    expect(name.value).toBe('Alice Updated')
    expect(getByText('Alice Example')).toBeTruthy()
    expect(calls).toEqual([
      { accountId: ALICE.account_id, body: { display_name: 'Alice Updated' } },
    ])
  })

  it('refreshes the card when a profile save outlives the editor', async () => {
    let state = 'active'
    let displayName = 'Alice Example'
    const writeStarted = vi.fn()
    let finishWrite!: () => void
    const writeBlocked = new Promise<void>((resolve) => {
      finishWrite = resolve
    })
    server.use(
      http.put(
        `${TEST_BASE_URL}/v1/accounts/:accountId/profile/display_name`,
        async () => {
          writeStarted()
          await writeBlocked
          displayName = 'Alice Updated'
          return HttpResponse.json({ data: {} })
        },
      ),
    )
    const { services, findByRole, findByText, queryByRole, queryByText } =
      renderPage(() => [{ ...ALICE, state }])
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/users/:userId/profile`,
        () =>
          HttpResponse.json({
            data: { user_id: ALICE.user_id, display_name: displayName },
          }),
      ),
    )

    try {
      fireEvent.click(await findByRole('button', { name: 'Edit profile' }))
      const form = { name: `Edit profile for ${ALICE.user_id}` }
      const editor = within(await findByRole('form', form))
      fireEvent.input(editor.getByRole('textbox', { name: 'Display name' }), {
        target: { value: 'Alice Updated' },
      })
      fireEvent.click(editor.getByRole('button', { name: 'Save profile' }))
      await waitFor(() => expect(writeStarted).toHaveBeenCalledOnce())

      state = 'deactivated'
      await services.accounts.refresh()
      await waitFor(() => expect(queryByRole('form', form)).toBeNull())
      await findByRole('button', { name: 'Sign in again' })

      state = 'active'
      await services.accounts.refresh()
      await findByText('Alice Example')
      finishWrite()

      expect(await findByText('Alice Updated')).toBeTruthy()
      expect(queryByRole('form', form)).toBeNull()
      expect(queryByText('Profile saved.')).toBeNull()
    } finally {
      finishWrite()
    }
  })

  it("shows this session's Matrix device id and display name", async () => {
    const { findByLabelText, findByText } = renderPage()

    expect(await findByLabelText('Copy device ID')).toBeTruthy()
    expect(await findByText('AXONDEV')).toBeTruthy()
    expect(await findByText(/axon ·/)).toBeTruthy()
  })

  it('does not fetch a display name for a deactivated account', async () => {
    const { findByText } = renderPage()

    expect(await findByText('Alice Example')).toBeTruthy()
    await waitFor(() => expect(profileAccountIds).toEqual([ALICE.account_id]))
  })

  it('gives each account-head badge an explanatory tooltip', async () => {
    const { findByText, getByLabelText } = renderPage([
      { ...ALICE, sync_state: 'syncing' },
    ])

    await findByText('@alice:example.org')
    expect(getByLabelText(/logged in to axon/i)).toBeTruthy()
    expect(
      getByLabelText(/cross-signed. this is independent of megolm key backup/i),
    ).toBeTruthy()
    expect(getByLabelText(/uploading megolm session keys/i)).toBeTruthy()
    expect(getByLabelText(/first sync has not finished/i)).toBeTruthy()
  })

  it('gives verify, recover, log out, and delete explanatory tooltips', async () => {
    const { findByRole, getByRole } = renderPage([ALICE])

    expect(
      (
        (await findByRole('button', {
          name: 'Verify device',
        })) as HTMLButtonElement
      ).title,
    ).toMatch(/emoji verification .*with one of your other Matrix sessions/i)
    expect(
      (
        (await findByRole('button', {
          name: 'Recover keys',
        })) as HTMLButtonElement
      ).title,
    ).toMatch(/unlocks megolm backup so stored encrypted messages can decrypt/i)
    expect(
      (getByRole('button', { name: 'Recover keys' }) as HTMLButtonElement)
        .title,
    ).toMatch(/never uploaded to backup/i)
    expect(
      (getByRole('button', { name: 'Log out' }) as HTMLButtonElement).title,
    ).toMatch(/keeping the local archive/i)
    expect(
      (getByRole('button', { name: 'Delete' }) as HTMLButtonElement).title,
    ).toMatch(/homeserver is not affected/i)
  })

  it('shows the megolm backup snapshot independently of verified', async () => {
    const { findByText, getAllByRole } = renderPage()

    expect(
      await findByText(
        'Megolm backup: on homeserver; this device uploading; state enabled',
      ),
    ).toBeTruthy()
    const [aliceStatus, bobStatus] = getAllByRole('status', {
      name: '4S status',
    })
    expect(aliceStatus.textContent).toBe('On')
    expect(aliceStatus.classList.contains('state-active')).toBe(true)
    expect(bobStatus.textContent).toBe('Unknown')
    expect(document.querySelector('.badge.backup-uploading')?.textContent).toBe(
      'backup',
    )
  })

  it('distinguishes disabled and incomplete 4S on account cards', async () => {
    const { findAllByRole } = renderPage([
      { ...ALICE, backup: { ...ENABLED_BACKUP, recovery_state: 'disabled' } },
      { ...BOB, backup: { ...UNKNOWN_BACKUP, recovery_state: 'incomplete' } },
    ])
    const badges = await findAllByRole('status', { name: '4S status' })
    expect(badges.map((badge) => badge.textContent)).toEqual([
      'Off',
      'Incomplete',
    ])
    expect(badges.every((badge) => badge.className === 'badge')).toBe(true)
  })

  it('does not treat 4S-enabled verified as keys recovered when backup is missing', async () => {
    const { findByText, getByText, getByRole, queryByText } = renderPage([
      {
        ...ALICE,
        backup: {
          exists_on_server: false,
          this_device_uploading: false,
          backup_state: 'unknown',
          recovery_state: 'enabled',
        },
      },
    ])

    expect(await findByText('verified')).toBeTruthy()
    expect(getByText('no backup')).toBeTruthy()
    expect(getByText(/none on homeserver/)).toBeTruthy()
    expect(getByRole('status', { name: '4S status' }).textContent).toBe('On')
    expect(queryByText(/keys recovered/i)).toBeNull()
  })

  it('does not show sync readiness for a deactivated account', async () => {
    const { findByText, queryByText } = renderPage([
      { ...BOB, sync_state: 'connecting' },
    ])

    expect(await findByText('deactivated')).toBeTruthy()
    expect(queryByText('connecting')).toBeNull()
  })

  it('says when the homeserver ended the session, and only then', async () => {
    const { findByText, queryAllByText } = renderPage([
      { ...BOB, session_rejected_at: '2026-12-26T18:00:00+00:00' },
      { ...CAROL, session_rejected_at: null },
    ])
    const notice = await findByText(
      /The homeserver ended this account’s session/,
    )
    expect(notice.closest('li')?.textContent).toContain(BOB.user_id)
    expect(
      queryAllByText(/The homeserver ended this account’s session/),
    ).toHaveLength(1)
  })

  it('opens the sign-in form a link names, once', async () => {
    window.history.replaceState(
      null,
      '',
      `/settings/accounts?signIn=${BOB.account_id}`,
    )
    const { findByRole, getByRole, queryByRole, services } = renderPage([
      BOB,
      CAROL,
    ])
    expect(
      await findByRole('heading', { name: 'Reactivate @bob:example.org' }),
    ).toBeTruthy()
    // A reload keeps the page, not the request to open the form.
    expect(window.location.search).toBe('')

    fireEvent.click(getByRole('button', { name: 'Cancel reactivation' }))
    await findByRole('heading', { name: 'Add account' })
    await act(() => services.accounts.refresh())
    expect(queryByRole('heading', { name: /^Reactivate/ })).toBeNull()
  })

  it('opens a focused, cancellable reactivation form from the account card', async () => {
    const { findByRole, getByLabelText, getByRole, queryByLabelText } =
      renderPage([BOB])

    fireEvent.click(await findByRole('button', { name: 'Sign in again' }))

    expect(
      getByRole('heading', { name: 'Reactivate @bob:example.org' }),
    ).toBeTruthy()
    const userId = getByLabelText(/Matrix user ID/) as HTMLInputElement
    const password = getByLabelText('Password') as HTMLInputElement
    expect(userId.value).toBe('@bob:example.org')
    expect(userId.readOnly).toBe(true)
    await waitFor(() => expect(document.activeElement).toBe(password))
    expect(queryByLabelText(/Homeserver URL/)).toBeNull()

    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))
    const expectedUserId = getByLabelText(
      'Expected Matrix user ID',
    ) as HTMLInputElement
    expect(expectedUserId.value).toBe('@bob:example.org')
    expect(expectedUserId.readOnly).toBe(true)

    fireEvent.click(getByRole('button', { name: 'Cancel reactivation' }))
    expect(getByRole('heading', { name: 'Add account' })).toBeTruthy()
    expect(
      (getByLabelText('Expected Matrix user ID') as HTMLInputElement).readOnly,
    ).toBe(false)
  })

  it('keeps the typed Matrix user ID across sign-in methods', async () => {
    const { findByRole, getByLabelText, getByRole } = renderPage([BOB])
    await findByRole('button', { name: 'Sign in again' })

    fireEvent.input(getByLabelText(/Matrix user ID/), {
      target: { value: '@carol:example.org' },
    })
    fireEvent.click(getByRole('tab', { name: 'Sign in with browser' }))
    expect((getByLabelText('Matrix user ID') as HTMLInputElement).value).toBe(
      '@carol:example.org',
    )

    fireEvent.input(getByLabelText('Matrix user ID'), {
      target: { value: '@dave:example.org' },
    })
    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))
    expect(
      (getByLabelText('Expected Matrix user ID') as HTMLInputElement).value,
    ).toBe('@dave:example.org')

    fireEvent.click(getByRole('tab', { name: 'Sign in with password' }))
    expect((getByLabelText(/Matrix user ID/) as HTMLInputElement).value).toBe(
      '@dave:example.org',
    )

    // Reactivation replaces the typed ID, and leaving it does not bring the
    // typed ID back.
    fireEvent.click(getByRole('button', { name: 'Sign in again' }))
    expect((getByLabelText(/Matrix user ID/) as HTMLInputElement).value).toBe(
      '@bob:example.org',
    )
    fireEvent.click(getByRole('button', { name: 'Cancel reactivation' }))
    expect((getByLabelText(/Matrix user ID/) as HTMLInputElement).value).toBe(
      '',
    )
  })

  it('cancels an active QR flow before leaving reactivation', async () => {
    let cancellations = 0
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login/qr`, () =>
        HttpResponse.json(
          {
            data: {
              flow_id: '10000000-0000-4000-8000-000000000001',
              expected_user_id: BOB.user_id,
              presentation: 'display',
              stage: 'waiting_for_authorization',
            },
          },
          { status: 201 },
        ),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/login/qr/:flowId`, () =>
        HttpResponse.json({
          data: {
            flow_id: '10000000-0000-4000-8000-000000000001',
            expected_user_id: BOB.user_id,
            presentation: 'display',
            stage: 'waiting_for_authorization',
          },
        }),
      ),
      http.delete(`${TEST_BASE_URL}/v1/accounts/login/qr/:flowId`, () => {
        cancellations += 1
        return new HttpResponse(null, { status: 204 })
      }),
    )
    const { findByRole, findByText, getByRole } = renderPage([BOB])

    fireEvent.click(await findByRole('button', { name: 'Sign in again' }))
    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))
    fireEvent.click(getByRole('button', { name: 'Start QR sign-in' }))
    await findByText(/Approve the Matrix device authorization request/)
    fireEvent.click(getByRole('tab', { name: 'Sign in with password' }))
    fireEvent.click(getByRole('button', { name: 'Cancel reactivation' }))

    await waitFor(() => expect(cancellations).toBe(1))
    expect(getByRole('heading', { name: 'Add account' })).toBeTruthy()
  })

  it('keeps reactivation open when QR cancellation is unconfirmed', async () => {
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login/qr`, () =>
        HttpResponse.json(
          {
            data: {
              flow_id: '10000000-0000-4000-8000-000000000001',
              expected_user_id: BOB.user_id,
              presentation: 'display',
              stage: 'waiting_for_authorization',
            },
          },
          { status: 201 },
        ),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/login/qr/:flowId`, () =>
        HttpResponse.json({
          data: {
            flow_id: '10000000-0000-4000-8000-000000000001',
            expected_user_id: BOB.user_id,
            presentation: 'display',
            stage: 'waiting_for_authorization',
          },
        }),
      ),
      http.delete(`${TEST_BASE_URL}/v1/accounts/login/qr/:flowId`, () =>
        HttpResponse.error(),
      ),
    )
    const { services, findByRole, findByText, getByRole } = renderPage([BOB])

    fireEvent.click(await findByRole('button', { name: 'Sign in again' }))
    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))
    fireEvent.click(getByRole('button', { name: 'Start QR sign-in' }))
    await findByText(/Approve the Matrix device authorization request/)
    fireEvent.click(getByRole('tab', { name: 'Sign in with password' }))
    fireEvent.click(getByRole('button', { name: 'Cancel reactivation' }))

    expect(await findByText(/Cancellation was not confirmed/)).toBeTruthy()
    expect(
      getByRole('heading', { name: 'Reactivate @bob:example.org' }),
    ).toBeTruthy()
    expect(
      getByRole('tab', { name: 'Sign in with QR code' }).getAttribute(
        'aria-selected',
      ),
    ).toBe('true')
    services.matrixOAuthQr.reset()
  })

  it('does not show one account QR flow under another account heading', async () => {
    let cancellations = 0
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login/qr`, () =>
        HttpResponse.json(
          {
            data: {
              flow_id: '10000000-0000-4000-8000-000000000001',
              expected_user_id: BOB.user_id,
              presentation: 'display',
              stage: 'waiting_for_authorization',
            },
          },
          { status: 201 },
        ),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/login/qr/:flowId`, () =>
        HttpResponse.json({
          data: {
            flow_id: '10000000-0000-4000-8000-000000000001',
            expected_user_id: BOB.user_id,
            presentation: 'display',
            stage: 'waiting_for_authorization',
          },
        }),
      ),
      http.delete(`${TEST_BASE_URL}/v1/accounts/login/qr/:flowId`, () => {
        cancellations += 1
        return new HttpResponse(null, { status: 204 })
      }),
    )
    const { services, findAllByRole, findByText, getByRole, queryByText } =
      renderPage([BOB, CAROL])

    const [reactivateBob, reactivateCarol] = await findAllByRole('button', {
      name: 'Sign in again',
    })
    fireEvent.click(reactivateBob)
    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))
    fireEvent.click(getByRole('button', { name: 'Start QR sign-in' }))
    await findByText(/Approve the Matrix device authorization request/)

    fireEvent.click(reactivateCarol)
    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))

    expect(
      await findByText(/QR sign-in for @bob:example.org is still active/),
    ).toBeTruthy()
    expect(
      queryByText(/Approve the Matrix device authorization request/),
    ).toBeNull()
    fireEvent.click(getByRole('button', { name: 'Cancel previous QR sign-in' }))
    await waitFor(() => expect(cancellations).toBe(1))
    expect(
      (
        getByRole('textbox', {
          name: 'Expected Matrix user ID',
        }) as HTMLInputElement
      ).value,
    ).toBe(CAROL.user_id)
    services.matrixOAuthQr.reset()
  })

  it('reactivates with the stored identity and routes the first active account', async () => {
    window.history.replaceState(null, '', '/settings/accounts')
    let reactivated = false
    let loginBody: unknown
    const { findByRole, getByLabelText, getByRole } = renderPage(() => [
      reactivated ? { ...BOB, state: 'active' } : BOB,
    ])
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login`, async ({ request }) => {
        loginBody = await request.json()
        reactivated = true
        return HttpResponse.json({ data: { ...BOB, state: 'active' } })
      }),
    )

    fireEvent.click(await findByRole('button', { name: 'Sign in again' }))
    fireEvent.input(getByLabelText('Password'), {
      target: { value: 'hunter2' },
    })
    fireEvent.click(getByRole('button', { name: 'Reactivate account' }))

    await waitFor(() =>
      expect(loginBody).toEqual({
        username: '@bob:example.org',
        password: 'hunter2',
        homeserver_url: null,
      }),
    )
    await waitFor(() => expect(window.location.pathname).toBe('/'))
  })

  it('copies user id, account id, and homeserver URL from a card', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText },
    })
    const { findAllByRole, getAllByRole } = renderPage()

    fireEvent.click(
      (await findAllByRole('button', { name: 'Copy user ID' }))[0],
    )
    await waitFor(() =>
      expect(writeText).toHaveBeenCalledWith('@alice:example.org'),
    )

    fireEvent.click(getAllByRole('button', { name: 'Copy account ID' })[0])
    await waitFor(() =>
      expect(writeText).toHaveBeenCalledWith(ALICE.account_id),
    )

    fireEvent.click(getAllByRole('button', { name: 'Copy homeserver URL' })[0])
    await waitFor(() =>
      expect(writeText).toHaveBeenCalledWith('https://matrix.example.org'),
    )

    fireEvent.click(getAllByRole('button', { name: 'Copy device ID' })[0])
    await waitFor(() => expect(writeText).toHaveBeenCalledWith('AXONDEV'))
  })

  it('logs in through the add-account form', async () => {
    let loginBody: unknown
    let recoverBody: unknown
    const { findByText, getByLabelText, getByRole } = renderPage([])
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login`, async ({ request }) => {
        loginBody = await request.json()
        return HttpResponse.json({ data: ALICE })
      }),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ALICE.account_id}/recover`,
        async ({ request }) => {
          recoverBody = await request.json()
          return HttpResponse.json({ data: { ...ALICE, verified: true } })
        },
      ),
    )
    await findByText('No accounts yet — add one below.')

    fireEvent.input(getByLabelText(/Matrix user ID/), {
      target: { value: '@alice:example.org' },
    })
    fireEvent.input(getByLabelText('Password'), {
      target: { value: 'hunter2' },
    })
    fireEvent.input(getByLabelText(/Matrix Recovery Key/), {
      target: { value: ` ${VALID_KEY} ` },
    })
    fireEvent.click(getByRole('button', { name: 'Log in' }))

    await waitFor(() =>
      expect(loginBody).toEqual({
        username: '@alice:example.org',
        password: 'hunter2',
        homeserver_url: null,
      }),
    )
    expect(recoverBody).toEqual({ recovery_key: VALID_KEY })
    await waitFor(() => expect(window.location.pathname).toBe('/'))
  })

  it('does not leave Accounts when adding another account later', async () => {
    window.history.replaceState(null, '', '/settings/accounts')
    let loginBody: unknown
    const { findByText, getByLabelText, getByRole } = renderPage([ALICE])
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login`, async ({ request }) => {
        loginBody = await request.json()
        return HttpResponse.json({
          data: { ...BOB, state: 'active', verified: true },
        })
      }),
    )

    await findByText('@alice:example.org')

    fireEvent.input(getByLabelText(/Matrix user ID/), {
      target: { value: '@bob:example.org' },
    })
    fireEvent.input(getByLabelText('Password'), {
      target: { value: 'hunter2' },
    })
    fireEvent.click(getByRole('button', { name: 'Log in' }))

    await waitFor(() =>
      expect(loginBody).toEqual({
        username: '@bob:example.org',
        password: 'hunter2',
        homeserver_url: null,
      }),
    )
    expect(window.location.pathname).toBe('/settings/accounts')
  })

  it('accepts login without a recovery key but blocks a malformed one', async () => {
    const { findByText, getByLabelText, getByRole, queryByText } = renderPage(
      [],
    )
    await findByText('No accounts yet — add one below.')

    fireEvent.input(getByLabelText(/Matrix user ID/), {
      target: { value: '@alice:example.org' },
    })
    fireEvent.input(getByLabelText('Password'), {
      target: { value: 'hunter2' },
    })
    const login = getByRole('button', { name: 'Log in' }) as HTMLButtonElement
    // Optional field left blank: login stays enabled.
    expect(login.disabled).toBe(false)
    expect(queryByText(/valid recovery key/i)).toBeNull()

    // A non-empty malformed key blocks submit and hints.
    fireEvent.input(getByLabelText(/Matrix Recovery Key/), {
      target: { value: 'not-a-real-key' },
    })
    expect(login.disabled).toBe(true)
    expect(queryByText(/valid recovery key/i)).toBeTruthy()

    // Clearing it again re-enables (still optional).
    fireEvent.input(getByLabelText(/Matrix Recovery Key/), {
      target: { value: '' },
    })
    expect(login.disabled).toBe(false)
    expect(queryByText(/valid recovery key/i)).toBeNull()
  })

  it('starts the display QR method and renders the decoded binary payload', async () => {
    let startBody: unknown
    const renderQr = vi.fn().mockResolvedValue(undefined)
    const qr: BrowserQrAdapter = {
      decodeBase64: vi.fn(() => Uint8Array.from([0, 1, 254, 255])),
      encodeBase64: vi.fn(),
      render: renderQr,
      scanImage: vi.fn(),
      listCameras: vi.fn().mockResolvedValue([]),
      watchCameras: vi.fn(() => () => {}),
      startCamera: vi.fn(),
    }
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/login/qr`,
        async ({ request }) => {
          startBody = await request.json()
          return HttpResponse.json(
            {
              data: {
                flow_id: '10000000-0000-4000-8000-000000000001',
                expected_user_id: '@alice:example.org',
                presentation: 'display',
                stage: 'qr_ready',
                qr_code_data: 'AAH-_w',
              },
            },
            { status: 201 },
          )
        },
      ),
    )
    const { services, findByRole, getByLabelText, getByRole } = renderPage(
      [],
      qr,
    )

    fireEvent.click(await findByRole('tab', { name: 'Sign in with QR code' }))
    fireEvent.input(getByLabelText('Expected Matrix user ID'), {
      target: { value: '@alice:example.org' },
    })
    fireEvent.click(getByRole('button', { name: 'Start QR sign-in' }))

    await waitFor(() =>
      expect(startBody).toEqual({
        expected_user_id: '@alice:example.org',
        presentation: 'display',
      }),
    )
    await waitFor(() =>
      expect(renderQr).toHaveBeenCalledWith(
        expect.any(HTMLCanvasElement),
        Uint8Array.from([0, 1, 254, 255]),
      ),
    )
    expect(getByRole('img', { name: 'Matrix sign-in QR code' })).toBeTruthy()
    services.matrixOAuthQr.reset()
  })

  it('shows malformed display QR data as a recoverable render error', async () => {
    const renderQr = vi.fn()
    const qr: BrowserQrAdapter = {
      decodeBase64: vi.fn(() => {
        throw new Error('QR data is not valid base64')
      }),
      encodeBase64: vi.fn(),
      render: renderQr,
      scanImage: vi.fn(),
      listCameras: vi.fn().mockResolvedValue([]),
      watchCameras: vi.fn(() => () => {}),
      startCamera: vi.fn(),
    }
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login/qr`, () =>
        HttpResponse.json(
          {
            data: {
              flow_id: '10000000-0000-4000-8000-000000000001',
              expected_user_id: '@alice:example.org',
              presentation: 'display',
              stage: 'qr_ready',
              qr_code_data: 'malformed',
            },
          },
          { status: 201 },
        ),
      ),
    )
    const { services, findByText, getByLabelText, getByRole } = renderPage(
      [],
      qr,
    )

    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))
    fireEvent.input(getByLabelText('Expected Matrix user ID'), {
      target: { value: '@alice:example.org' },
    })
    fireEvent.click(getByRole('button', { name: 'Start QR sign-in' }))

    expect(await findByText('QR data is not valid base64')).toBeTruthy()
    expect(renderQr).not.toHaveBeenCalled()
    services.matrixOAuthQr.reset()
  })

  it('falls back from camera failure to image scan and submits exact base64', async () => {
    let scanBody: unknown
    const qr: BrowserQrAdapter = {
      decodeBase64: vi.fn(),
      encodeBase64: vi.fn(() => 'AAH-_w'),
      render: vi.fn(),
      scanImage: vi.fn().mockResolvedValue(Uint8Array.from([0, 1, 254, 255])),
      listCameras: vi.fn().mockResolvedValue([]),
      watchCameras: vi.fn(() => () => {}),
      startCamera: vi.fn().mockRejectedValue(new Error('camera denied')),
    }
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login/qr`, () =>
        HttpResponse.json(
          {
            data: {
              flow_id: '10000000-0000-4000-8000-000000000001',
              expected_user_id: '@alice:example.org',
              presentation: 'scan',
              stage: 'starting',
            },
          },
          { status: 201 },
        ),
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/login/qr/:flowId/scan`,
        async ({ request }) => {
          scanBody = await request.json()
          return HttpResponse.json({
            data: {
              flow_id: '10000000-0000-4000-8000-000000000001',
              expected_user_id: '@alice:example.org',
              presentation: 'scan',
              stage: 'check_code_to_display',
              check_code: '42',
            },
          })
        },
      ),
    )
    const { services, findByText, getByLabelText, getByRole } = renderPage(
      [],
      qr,
    )

    await findByText('No accounts yet — add one below.')
    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))
    fireEvent.input(getByLabelText('Expected Matrix user ID'), {
      target: { value: '@alice:example.org' },
    })
    fireEvent.click(getByLabelText('Scan a QR code with this device'))
    fireEvent.click(getByRole('button', { name: 'Start QR sign-in' }))
    fireEvent.click(await findByText('Start camera'))
    expect(
      await findByText(/camera denied.*Choose an image instead/i),
    ).toBeTruthy()
    await waitFor(() =>
      expect(services.matrixOAuthQr.operation.value).toBe('idle'),
    )

    const imageInput = getByLabelText('Choose QR image') as HTMLInputElement
    const qrFile = new File(['qr'], 'qr.png', { type: 'image/png' })
    Object.defineProperty(imageInput, 'files', {
      configurable: true,
      value: [qrFile],
    })
    imageInput.dispatchEvent(new Event('input', { bubbles: true }))
    imageInput.dispatchEvent(new Event('change', { bubbles: true }))
    await waitFor(() => expect(scanBody).toEqual({ qr_code_data: 'AAH-_w' }))
    expect(await findByText('42')).toBeTruthy()
    services.matrixOAuthQr.reset()
  })

  it('lists available cameras and releases the old stream when switching', async () => {
    const stopRear = vi.fn()
    const stopUsb = vi.fn()
    const startCamera = vi
      .fn()
      .mockResolvedValueOnce({ deviceId: 'rear', stop: stopRear })
      .mockResolvedValueOnce({ deviceId: 'usb', stop: stopUsb })
    const qr: BrowserQrAdapter = {
      decodeBase64: vi.fn(),
      encodeBase64: vi.fn(),
      render: vi.fn(),
      scanImage: vi.fn(),
      listCameras: vi.fn().mockResolvedValue([
        { deviceId: 'rear', label: 'Built-in rear camera' },
        { deviceId: 'usb', label: 'USB document camera' },
      ]),
      watchCameras: vi.fn(() => () => {}),
      startCamera,
    }
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login/qr`, () =>
        HttpResponse.json(
          {
            data: {
              flow_id: '10000000-0000-4000-8000-000000000001',
              expected_user_id: '@alice:example.org',
              presentation: 'scan',
              stage: 'starting',
            },
          },
          { status: 201 },
        ),
      ),
    )
    const {
      services,
      findByLabelText,
      findByText,
      getByLabelText,
      getByRole,
      unmount,
    } = renderPage([], qr)

    await findByText('No accounts yet — add one below.')
    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))
    fireEvent.input(getByLabelText('Expected Matrix user ID'), {
      target: { value: '@alice:example.org' },
    })
    fireEvent.click(getByLabelText('Scan a QR code with this device'))
    fireEvent.click(getByRole('button', { name: 'Start QR sign-in' }))
    fireEvent.click(await findByText('Start camera'))

    const picker = (await findByLabelText('Camera')) as HTMLSelectElement
    expect(picker.value).toBe('rear')
    expect(getByRole('option', { name: 'Built-in rear camera' })).toBeTruthy()
    expect(getByRole('option', { name: 'USB document camera' })).toBeTruthy()
    expect(startCamera).toHaveBeenNthCalledWith(
      1,
      expect.any(HTMLVideoElement),
      expect.any(Function),
      expect.any(Function),
      undefined,
    )
    await waitFor(() =>
      expect(services.matrixOAuthQr.operation.value).toBe('idle'),
    )

    const livePicker = getByLabelText('Camera') as HTMLSelectElement
    expect(livePicker.isConnected).toBe(true)
    livePicker.value = 'usb'
    livePicker.dispatchEvent(new Event('input', { bubbles: true }))
    livePicker.dispatchEvent(new Event('change', { bubbles: true }))
    await waitFor(() =>
      expect(startCamera).toHaveBeenNthCalledWith(
        2,
        expect.any(HTMLVideoElement),
        expect.any(Function),
        expect.any(Function),
        'usb',
      ),
    )
    expect(stopRear).toHaveBeenCalledOnce()
    expect(picker.value).toBe('usb')

    unmount()
    expect(stopUsb).toHaveBeenCalledOnce()
  })

  it('offers no camera picker on a handheld device', async () => {
    // A phone: a coarse pointer, and cameras the platform describes by which
    // way they face. Both are required to suppress the picker, so this also
    // pins that a desktop webcam reporting a facing would not be enough.
    // Restored below: `vi.unstubAllGlobals()` in this file's `afterEach` does
    // not undo a `defineProperty`, and `src/test/setup.ts` only installs its
    // shim when `matchMedia` is missing — so leaving this in place would have
    // every later test in the environment see a coarse pointer.
    const original = Object.getOwnPropertyDescriptor(window, 'matchMedia')
    const matchMedia = vi.fn((query: string) => ({
      matches: query === '(pointer: coarse)',
      media: query,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    }))
    Object.defineProperty(window, 'matchMedia', {
      configurable: true,
      writable: true,
      value: matchMedia,
    })
    const restoreMatchMedia = () => {
      if (original === undefined) {
        delete (window as unknown as Record<string, unknown>).matchMedia
      } else {
        Object.defineProperty(window, 'matchMedia', original)
      }
    }
    const qr: BrowserQrAdapter = {
      decodeBase64: vi.fn(),
      encodeBase64: vi.fn(),
      render: vi.fn(),
      scanImage: vi.fn(),
      // What iOS enumerates for a single rear-facing choice.
      listCameras: vi.fn().mockResolvedValue([
        { deviceId: 'front', label: 'Front Camera' },
        { deviceId: 'back', label: 'Back Camera' },
        { deviceId: 'back-ultra', label: 'Back Ultra Wide Camera' },
      ]),
      watchCameras: vi.fn(() => () => {}),
      startCamera: vi.fn().mockResolvedValue({
        deviceId: 'back',
        facingMode: 'environment',
        stop: vi.fn(),
      }),
    }
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login/qr`, () =>
        HttpResponse.json(
          {
            data: {
              flow_id: '10000000-0000-4000-8000-000000000001',
              expected_user_id: '@alice:example.org',
              presentation: 'scan',
              stage: 'starting',
            },
          },
          { status: 201 },
        ),
      ),
    )
    const { findByText, getByLabelText, getByRole, queryByLabelText, unmount } =
      renderPage([], qr)

    await findByText('No accounts yet — add one below.')
    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))
    fireEvent.input(getByLabelText('Expected Matrix user ID'), {
      target: { value: '@alice:example.org' },
    })
    fireEvent.click(getByLabelText('Scan a QR code with this device'))
    fireEvent.click(getByRole('button', { name: 'Start QR sign-in' }))
    fireEvent.click(await findByText('Start camera'))

    // The camera is running — "Stop camera" only appears once it is — so the
    // list has been fetched and the picker's absence is a decision, not a race.
    await findByText('Stop camera')
    expect(queryByLabelText('Camera')).toBeNull()

    // And it stays gone once the camera stops. The facing that identifies this
    // as a phone is only readable from a running track, so clearing it on stop
    // brought the picker back — offering the rear ultra-wide and telephoto
    // that cannot focus on a QR code at arm's length.
    fireEvent.click(getByRole('button', { name: 'Stop camera' }))
    await findByText('Start camera')
    expect(queryByLabelText('Camera')).toBeNull()

    unmount()
    restoreMatchMedia()
  })

  it('accepts exactly two check-code digits and exposes only a safe approval link', async () => {
    let checkBody: unknown
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login/qr`, () =>
        HttpResponse.json(
          {
            data: {
              flow_id: '10000000-0000-4000-8000-000000000001',
              expected_user_id: '@alice:example.org',
              presentation: 'display',
              stage: 'check_code_required',
            },
          },
          { status: 201 },
        ),
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/login/qr/:flowId/check-code`,
        async ({ request }) => {
          checkBody = await request.json()
          return HttpResponse.json({
            data: {
              flow_id: '10000000-0000-4000-8000-000000000001',
              expected_user_id: '@alice:example.org',
              presentation: 'display',
              stage: 'waiting_for_authorization',
              authorization_user_code: 'ABCD-EFGH',
              verification_uri: 'https://auth.example.org/device',
            },
          })
        },
      ),
    )
    const {
      container,
      services,
      findByLabelText,
      findByRole,
      getAllByRole,
      getByLabelText,
      getByRole,
    } = renderPage([])

    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))
    fireEvent.input(getByLabelText('Expected Matrix user ID'), {
      target: { value: '@alice:example.org' },
    })
    fireEvent.click(getByRole('button', { name: 'Start QR sign-in' }))
    const input = await findByLabelText('Two-digit check code')
    expect(
      getAllByRole('textbox', { name: 'Two-digit check code' }),
    ).toHaveLength(1)
    const cells = container.querySelectorAll('.segmented-code-cell')
    expect(cells).toHaveLength(2)
    const confirm = getByRole('button', {
      name: 'Confirm code',
    }) as HTMLButtonElement
    fireEvent.input(input, { target: { value: '1a' } })
    expect(cells[0].textContent).toBe('1')
    expect(cells[1].textContent).toBe('')
    expect(confirm.disabled).toBe(true)
    fireEvent.input(input, { target: { value: '12' } })
    expect(cells[0].textContent).toBe('1')
    expect(cells[1].textContent).toBe('2')
    expect(confirm.disabled).toBe(false)
    fireEvent.click(confirm)

    await waitFor(() => expect(checkBody).toEqual({ check_code: '12' }))
    expect(
      await findByRole('button', { name: 'Copy authorization user code' }),
    ).toBeTruthy()
    expect(
      getByRole('link', { name: 'Open the secure verification page' }),
    ).toHaveProperty('protocol', 'https:')
    services.matrixOAuthQr.reset()
  })

  it('renders terminal QR failure and cancellation recovery controls', async () => {
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login/qr`, () =>
        HttpResponse.json(
          {
            data: {
              flow_id: '10000000-0000-4000-8000-000000000001',
              expected_user_id: '@alice:example.org',
              presentation: 'display',
              stage: 'failed',
              error_code: 'rendezvous_expired',
            },
          },
          { status: 201 },
        ),
      ),
    )
    const { findByText, getByLabelText, getByRole } = renderPage([])

    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))
    fireEvent.input(getByLabelText('Expected Matrix user ID'), {
      target: { value: '@alice:example.org' },
    })
    fireEvent.click(getByRole('button', { name: 'Start QR sign-in' }))

    expect(await findByText(/rendezvous expired/i)).toBeTruthy()
    fireEvent.click(getByRole('button', { name: 'Start again' }))
    expect(getByRole('button', { name: 'Start QR sign-in' })).toBeTruthy()
  })

  it('routes the first completed QR acquisition to the room index', async () => {
    window.history.replaceState(null, '', '/settings/accounts')
    let accountLoads = 0
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login/qr`, () =>
        HttpResponse.json(
          {
            data: {
              flow_id: '10000000-0000-4000-8000-000000000001',
              expected_user_id: '@alice:example.org',
              presentation: 'display',
              stage: 'done',
              account_id: ALICE.account_id,
            },
          },
          { status: 201 },
        ),
      ),
    )
    const { findByText, getByLabelText, getByRole } = renderPage(() =>
      accountLoads++ === 0 ? [] : [ALICE],
    )

    await findByText('No accounts yet — add one below.')
    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))
    fireEvent.input(getByLabelText('Expected Matrix user ID'), {
      target: { value: '@alice:example.org' },
    })
    fireEvent.click(getByRole('button', { name: 'Start QR sign-in' }))

    await waitFor(() => expect(window.location.pathname).toBe('/'))
  })

  it('waits for the completed QR account refresh before navigating', async () => {
    window.history.replaceState(null, '', '/settings/accounts')
    let refreshRequested = false
    let releaseRefresh: (() => void) | undefined
    const refreshBlocked = new Promise<void>((resolve) => {
      releaseRefresh = resolve
    })
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login/qr`, () =>
        HttpResponse.json(
          {
            data: {
              flow_id: '10000000-0000-4000-8000-000000000001',
              expected_user_id: '@alice:example.org',
              presentation: 'display',
              stage: 'done',
              account_id: ALICE.account_id,
            },
          },
          { status: 201 },
        ),
      ),
    )
    const { findByText, getByLabelText, getByRole } = renderPage([])
    await findByText('No accounts yet — add one below.')
    server.use(
      http.get(`${TEST_BASE_URL}/v1/accounts`, async () => {
        refreshRequested = true
        await refreshBlocked
        return HttpResponse.json({ data: [ALICE] })
      }),
    )

    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))
    fireEvent.input(getByLabelText('Expected Matrix user ID'), {
      target: { value: '@alice:example.org' },
    })
    fireEvent.click(getByRole('button', { name: 'Start QR sign-in' }))

    await waitFor(() => expect(refreshRequested).toBe(true))
    const pathWhileRefreshing = window.location.pathname
    releaseRefresh?.()
    await waitFor(() => expect(window.location.pathname).toBe('/'))
    expect(pathWhileRefreshing).toBe('/settings/accounts')
  })

  it('reactivates by QR and routes when only deactivated accounts existed', async () => {
    window.history.replaceState(null, '', '/settings/accounts')
    const carol = {
      ...BOB,
      account_id: '6b53f7f0-0000-4000-8000-000000000003',
      user_id: '@carol:example.org',
    }
    let reactivated = false
    let startBody: unknown
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/login/qr`,
        async ({ request }) => {
          startBody = await request.json()
          reactivated = true
          return HttpResponse.json(
            {
              data: {
                flow_id: '10000000-0000-4000-8000-000000000001',
                expected_user_id: BOB.user_id,
                presentation: 'display',
                stage: 'done',
                account_id: BOB.account_id,
              },
            },
            { status: 201 },
          )
        },
      ),
    )
    const { findAllByRole, getByRole } = renderPage(() => [
      reactivated ? { ...BOB, state: 'active' } : BOB,
      carol,
    ])

    const [reactivateBob] = await findAllByRole('button', {
      name: 'Sign in again',
    })
    fireEvent.click(reactivateBob)
    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))
    fireEvent.click(getByRole('button', { name: 'Start QR sign-in' }))

    await waitFor(() =>
      expect(startBody).toEqual({
        expected_user_id: '@bob:example.org',
        presentation: 'display',
      }),
    )
    await waitFor(() => expect(window.location.pathname).toBe('/'))
  })

  it('stays on Accounts after a subsequent completed QR acquisition', async () => {
    window.history.replaceState(null, '', '/settings/accounts')
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login/qr`, () =>
        HttpResponse.json(
          {
            data: {
              flow_id: '10000000-0000-4000-8000-000000000001',
              expected_user_id: '@bob:example.org',
              presentation: 'display',
              stage: 'done',
              account_id: BOB.account_id,
            },
          },
          { status: 201 },
        ),
      ),
    )
    const { findByText, getByLabelText, getByRole } = renderPage([ALICE, BOB])

    await findByText('@alice:example.org')
    fireEvent.click(getByRole('tab', { name: 'Sign in with QR code' }))
    fireEvent.input(getByLabelText('Expected Matrix user ID'), {
      target: { value: '@bob:example.org' },
    })
    fireEvent.click(getByRole('button', { name: 'Start QR sign-in' }))

    expect(await findByText(/Account signed in.*verified/i)).toBeTruthy()
    expect(window.location.pathname).toBe('/settings/accounts')
    fireEvent.click(getByRole('button', { name: 'Add another account' }))
    expect(getByRole('button', { name: 'Start QR sign-in' })).toBeTruthy()
  })

  it('delete requires a confirmation step', async () => {
    let deleted = false
    const { findAllByRole, getByRole, queryByRole } = renderPage([ALICE])
    server.use(
      http.delete(`${TEST_BASE_URL}/v1/accounts/${ALICE.account_id}`, () => {
        deleted = true
        return new HttpResponse(null, { status: 204 })
      }),
    )

    const [deleteButton] = await findAllByRole('button', { name: 'Delete' })
    fireEvent.click(deleteButton)
    expect(deleted).toBe(false)

    // Cancel first: nothing happens.
    fireEvent.click(getByRole('button', { name: 'Cancel' }))
    expect(queryByRole('button', { name: 'Confirm delete' })).toBeNull()

    fireEvent.click(getByRole('button', { name: 'Delete' }))
    fireEvent.click(getByRole('button', { name: 'Confirm delete' }))
    await waitFor(() => expect(deleted).toBe(true))
  })

  it('logout posts to the account-scoped route', async () => {
    let loggedOut = false
    const { findByRole } = renderPage([ALICE])
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ALICE.account_id}/logout`,
        () => {
          loggedOut = true
          return HttpResponse.json({ data: { ...ALICE, state: 'deactivated' } })
        },
      ),
    )

    fireEvent.click(await findByRole('button', { name: 'Log out' }))
    await waitFor(() => expect(loggedOut).toBe(true))
  })

  it('recover reveals the form, submits a valid key, and reports success', async () => {
    let recoverBody: unknown
    const { findByRole, getByLabelText, getByRole, findByText, queryByText } =
      renderPage([ALICE])
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ALICE.account_id}/recover`,
        async ({ request }) => {
          recoverBody = await request.json()
          return HttpResponse.json({
            data: {
              ...ALICE,
              verified: true,
              backup_action: 'enabled',
            },
          })
        },
      ),
    )

    fireEvent.click(await findByRole('button', { name: 'Recover keys' }))
    fireEvent.input(getByLabelText('Recovery key'), {
      target: { value: VALID_KEY },
    })
    fireEvent.click(getByRole('button', { name: 'Recover' }))

    await waitFor(() =>
      expect(recoverBody).toEqual({ recovery_key: VALID_KEY }),
    )
    // Success surfaces an inline notice; the form input is gone.
    expect(await findByText(/this device is now verified/i)).toBeTruthy()
    expect(await findByText(/enabled megolm backup/i)).toBeTruthy()
    expect(queryByText(/keys recovered/i)).toBeNull()
  })

  it('shows recovering progress while the recover request is in flight', async () => {
    let release!: () => void
    const gate = new Promise<void>((resolve) => {
      release = resolve
    })
    const { findByRole, getByLabelText, getByRole, findByText, queryByText } =
      renderPage([ALICE])
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ALICE.account_id}/recover`,
        async () => {
          await gate
          return HttpResponse.json({
            data: {
              ...ALICE,
              verified: true,
              backup_action: 'enabled',
            },
          })
        },
      ),
    )

    fireEvent.click(await findByRole('button', { name: 'Recover keys' }))
    fireEvent.input(getByLabelText('Recovery key'), {
      target: { value: VALID_KEY },
    })
    fireEvent.click(getByRole('button', { name: 'Recover' }))

    expect(await findByRole('button', { name: 'Recovering…' })).toBeTruthy()
    expect(
      await findByText(/importing matrix server-side secret storage \(4s\)/i),
    ).toBeTruthy()
    expect(queryByText(/keys recovered/i)).toBeNull()

    release()
    expect(await findByText(/this device is now verified/i)).toBeTruthy()
    expect(
      queryByText(/importing matrix server-side secret storage \(4s\)/i),
    ).toBeNull()
  })

  it('reports keys imported but device still unverified', async () => {
    const { findByRole, getByLabelText, getByRole, findByText } = renderPage([
      ALICE,
    ])
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ALICE.account_id}/recover`,
        () => HttpResponse.json({ data: { ...ALICE, verified: false } }),
      ),
    )

    fireEvent.click(await findByRole('button', { name: 'Recover keys' }))
    fireEvent.input(getByLabelText('Recovery key'), {
      target: { value: VALID_KEY },
    })
    fireEvent.click(getByRole('button', { name: 'Recover' }))

    expect(await findByText(/still unverified/i)).toBeTruthy()
    expect(
      await findByText(/server-side secret storage \(4s\) imported/i),
    ).toBeTruthy()
  })

  it('gates the Recover button and hints on a malformed key', async () => {
    const { findByRole, getByLabelText, getByRole, queryByText } = renderPage([
      ALICE,
    ])

    fireEvent.click(await findByRole('button', { name: 'Recover keys' }))
    const recover = getByRole('button', {
      name: 'Recover',
    }) as HTMLButtonElement
    // Empty: disabled, no hint yet (an untouched field is not an error).
    expect(recover.disabled).toBe(true)
    expect(queryByText(/valid recovery key/i)).toBeNull()

    fireEvent.input(getByLabelText('Recovery key'), {
      target: { value: 'not-a-real-key' },
    })
    expect(recover.disabled).toBe(true)
    expect(queryByText(/valid recovery key/i)).toBeTruthy()

    fireEvent.input(getByLabelText('Recovery key'), {
      target: { value: VALID_KEY },
    })
    expect(recover.disabled).toBe(false)
    expect(queryByText(/valid recovery key/i)).toBeNull()
  })

  it('hides Enable backup until the account is verified', async () => {
    const { findByRole, queryByRole } = renderPage([
      { ...ALICE, verified: false },
    ])

    await findByRole('button', { name: 'Recover keys' })
    expect(queryByRole('button', { name: 'Enable backup' })).toBeNull()
  })

  it('mutes Enable backup when this device is already uploading, but still opens the form', async () => {
    const { findByRole, getByLabelText } = renderPage([ALICE])

    const enable = (await findByRole('button', {
      name: 'Enable backup',
    })) as HTMLButtonElement
    expect(enable.disabled).toBe(false)
    expect(enable.classList.contains('quiet')).toBe(true)
    expect(enable.title).toMatch(/already enabled/i)

    fireEvent.click(enable)
    expect(getByLabelText('Recovery key')).toBeTruthy()
  })

  it('does not mute Enable backup when this device is not uploading', async () => {
    const { findByRole } = renderPage([
      {
        ...ALICE,
        backup: {
          exists_on_server: false,
          this_device_uploading: false,
          backup_state: 'unknown',
          recovery_state: 'enabled',
        },
      },
    ])

    const enable = (await findByRole('button', {
      name: 'Enable backup',
    })) as HTMLButtonElement
    expect(enable.classList.contains('quiet')).toBe(false)
    expect(enable.title).toBe('')
  })

  it('enable backup empty submit omits the key (kick-upload)', async () => {
    let enableBody: unknown
    const { findByRole, getByRole, findByText } = renderPage([ALICE])
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ALICE.account_id}/backup/enable`,
        async ({ request }) => {
          enableBody = await request.json()
          return HttpResponse.json({
            data: { ...ALICE, backup_action: 'already_uploading' },
          })
        },
      ),
    )

    fireEvent.click(await findByRole('button', { name: 'Enable backup' }))
    fireEvent.click(getByRole('button', { name: 'Enable' }))

    await waitFor(() => expect(enableBody).toEqual({}))
    expect(await findByText(/already uploading megolm keys/i)).toBeTruthy()
  })

  it('enable backup sends a valid key and cancel closes without submitting', async () => {
    let enableBody: unknown
    const { findByRole, getByLabelText, getByRole, queryByLabelText } =
      renderPage([ALICE])
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ALICE.account_id}/backup/enable`,
        async ({ request }) => {
          enableBody = await request.json()
          return HttpResponse.json({
            data: { ...ALICE, backup_action: 'enabled' },
          })
        },
      ),
    )

    fireEvent.click(await findByRole('button', { name: 'Enable backup' }))
    expect(getByLabelText('Recovery key')).toBeTruthy()
    fireEvent.click(getByRole('button', { name: 'Cancel' }))
    expect(queryByLabelText('Recovery key')).toBeNull()
    expect(enableBody).toBeUndefined()

    fireEvent.click(getByRole('button', { name: 'Enable backup' }))
    fireEvent.input(getByLabelText('Recovery key'), {
      target: { value: VALID_KEY },
    })
    fireEvent.click(getByRole('button', { name: 'Enable' }))

    await waitFor(() => expect(enableBody).toEqual({ recovery_key: VALID_KEY }))
  })

  it('gates Enable on a malformed key but allows an empty one', async () => {
    const { findByRole, getByLabelText, getByRole, queryByText } = renderPage([
      ALICE,
    ])

    fireEvent.click(await findByRole('button', { name: 'Enable backup' }))
    const enable = getByRole('button', { name: 'Enable' }) as HTMLButtonElement
    expect(enable.disabled).toBe(false)
    expect(queryByText(/leave blank/i)).toBeTruthy()

    fireEvent.input(getByLabelText('Recovery key'), {
      target: { value: 'not-a-real-key' },
    })
    expect(enable.disabled).toBe(true)
    expect(queryByText(/valid recovery key/i)).toBeTruthy()

    fireEvent.input(getByLabelText('Recovery key'), {
      target: { value: '' },
    })
    expect(enable.disabled).toBe(false)
    expect(queryByText(/valid recovery key/i)).toBeNull()
  })

  it('login with a recovery key reports backup honesty when staying on Accounts', async () => {
    window.history.replaceState(null, '', '/settings/accounts')
    const { findByText, getByLabelText, getByRole, queryByText } = renderPage([
      ALICE,
    ])
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/login`, () =>
        HttpResponse.json({
          data: { ...BOB, state: 'active', verified: true },
        }),
      ),
      http.post(`${TEST_BASE_URL}/v1/accounts/${BOB.account_id}/recover`, () =>
        HttpResponse.json({
          data: {
            ...BOB,
            state: 'active',
            verified: true,
            backup_action: 'joined',
          },
        }),
      ),
    )

    await findByText('@alice:example.org')
    fireEvent.input(getByLabelText(/Matrix user ID/), {
      target: { value: '@bob:example.org' },
    })
    fireEvent.input(getByLabelText('Password'), {
      target: { value: 'hunter2' },
    })
    fireEvent.input(getByLabelText(/Matrix Recovery Key/), {
      target: { value: VALID_KEY },
    })
    fireEvent.click(getByRole('button', { name: 'Log in' }))

    expect(
      await findByText(/server-side secret storage \(4s\) imported/i),
    ).toBeTruthy()
    expect(await findByText(/joined the existing megolm backup/i)).toBeTruthy()
    expect(queryByText(/keys recovered/i)).toBeNull()
    expect(window.location.pathname).toBe('/settings/accounts')
  })

  it('sets or clears a default from the signed-in accounts', async () => {
    const { services, findByRole, queryByRole } = renderPage([
      ALICE,
      { ...BOB, state: 'active' },
      CAROL,
    ])
    const picker = (await findByRole('combobox', {
      name: 'Default account',
    })) as HTMLSelectElement

    expect(picker.value).toBe('')
    expect(queryByRole('option', { name: CAROL.user_id })).toBeNull()
    picker.value = BOB.account_id
    picker.dispatchEvent(new Event('input', { bubbles: true }))
    picker.dispatchEvent(new Event('change', { bubbles: true }))
    expect(services.settings.activeAccountId.value).toBe(BOB.account_id)
    picker.value = ''
    picker.dispatchEvent(new Event('input', { bubbles: true }))
    picker.dispatchEvent(new Event('change', { bubbles: true }))
    expect(services.settings.activeAccountId.value).toBeNull()
  })

  it('hides the default picker when only one account is signed in', async () => {
    const { findByText, queryByRole } = renderPage([ALICE, BOB])
    await findByText(ALICE.user_id)
    expect(queryByRole('combobox', { name: 'Default account' })).toBeNull()
  })

  it('surfaces and dismisses a load error', async () => {
    server.use(
      http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
        HttpResponse.json(
          { error: { code: 'internal', message: 'database unavailable' } },
          { status: 500 },
        ),
      ),
      http.get(`${TEST_BASE_URL}/v1/status`, () =>
        HttpResponse.json({ data: STATUS }),
      ),
    )
    const services = testServices()
    const { findByRole, getByRole, queryByRole } = render(
      <ServicesContext.Provider value={services}>
        <LocationProvider>
          <AccountsPage />
        </LocationProvider>
      </ServicesContext.Provider>,
    )

    expect((await findByRole('alert')).textContent).toContain(
      'database unavailable',
    )
    fireEvent.click(getByRole('button', { name: 'Dismiss' }))
    expect(queryByRole('alert')).toBeNull()
  })
})
