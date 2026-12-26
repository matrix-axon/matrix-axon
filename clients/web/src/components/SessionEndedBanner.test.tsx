import { cleanup, fireEvent, render } from '@testing-library/preact'
import { LocationProvider } from 'preact-iso'
import { http, HttpResponse } from 'msw'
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
import { ServicesContext } from '../services'
import { memoryStorage } from '../test/memory-storage'
import { TEST_BASE_URL, testServices } from '../test/services'
import { SessionEndedBanner } from './SessionEndedBanner'

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
beforeEach(() => {
  vi.stubGlobal('localStorage', memoryStorage())
  window.history.replaceState(null, '', '/')
})
afterEach(() => {
  cleanup()
  server.resetHandlers()
})
afterAll(() => {
  server.close()
  vi.unstubAllGlobals()
})

const ACTIVE = {
  account_id: 'a1',
  user_id: '@alice:hs',
  homeserver_url: 'https://hs',
  state: 'active',
  session_rejected_at: null,
}
const ENDED = {
  ...ACTIVE,
  state: 'deactivated',
  session_rejected_at: '2026-12-26T18:00:00+00:00',
}
const ENDED_BOB = { ...ENDED, account_id: 'b1', user_id: '@bob:hs' }

async function setup(accounts: unknown[]) {
  server.use(
    http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
      HttpResponse.json({ data: accounts }),
    ),
  )
  const services = testServices()
  await services.accounts.refresh()
  return render(
    <LocationProvider>
      <ServicesContext.Provider value={services}>
        <SessionEndedBanner />
      </ServicesContext.Provider>
    </LocationProvider>,
  )
}

describe('SessionEndedBanner', () => {
  it.each([
    ['an active account', ACTIVE],
    ['an ordinary logout', { ...ENDED, session_rejected_at: null }],
    [
      'an older server that does not say',
      { ...ENDED, session_rejected_at: undefined },
    ],
  ])('shows nothing for %s', async (_case, account) => {
    const { queryByRole } = await setup([account])
    expect(queryByRole('status')).toBeNull()
  })

  it('names the account and links to signing it in again', async () => {
    const { getByRole } = await setup([ENDED, { ...ACTIVE, account_id: 'c1' }])
    expect(getByRole('status').textContent).toContain(
      'The homeserver signed @alice:hs out.',
    )
    expect(
      getByRole('link', { name: 'Sign in again' }).getAttribute('href'),
    ).toBe('/settings/accounts?signIn=a1')
  })

  it('names several accounts in one notice', async () => {
    const { getAllByRole, getByRole } = await setup([ENDED, ENDED_BOB])
    expect(getAllByRole('status')).toHaveLength(1)
    expect(getByRole('status').textContent).toContain(
      'signed out @alice:hs and @bob:hs.',
    )
    expect(
      getByRole('link', { name: 'Sign in again' }).getAttribute('href'),
    ).toBe('/settings/accounts')
  })

  it('stays dismissed after a reload, until the next sign-out', async () => {
    const first = await setup([ENDED])
    fireEvent.click(first.getByLabelText('Dismiss signed-out notice'))
    expect(first.queryByRole('status')).toBeNull()
    cleanup()

    const reloaded = await setup([ENDED, ENDED_BOB])
    expect(reloaded.getByRole('status').textContent).toContain(
      'signed @bob:hs out.',
    )
    cleanup()

    const again = await setup([
      { ...ENDED, session_rejected_at: '2026-12-27T09:00:00+00:00' },
    ])
    expect(again.getByRole('status').textContent).toContain('@alice:hs')
  })

  it('leaves it to the account card on the Accounts page', async () => {
    window.history.replaceState(null, '', '/settings/accounts')
    const { queryByRole } = await setup([ENDED])
    expect(queryByRole('status')).toBeNull()
  })
})
