import { cleanup, render, screen, waitFor } from '@testing-library/preact'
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
import { TEST_BASE_URL as BASE, testServices } from '../test/services'
import { SasModal } from './SasModal'
import { VerificationInboxPanel } from './VerificationInboxPanel'

const ALICE = '11111111-1111-1111-1111-111111111111'
const BOB = '22222222-2222-2222-2222-222222222222'
const PHONE = 'WqMU6xLcEtQOpZG2dEjfGd4GSwH8dSYi+ztAudgqenU'

const account = (account_id: string, user_id: string) => ({
  account_id,
  user_id,
  homeserver_url: 'http://hs',
  device_id: 'AXON',
  state: 'active',
})

let deviceReads = 0
let phoneName: string | null = 'Element X iOS'
const server = setupServer(
  http.get(`${BASE}/v1/accounts`, () =>
    HttpResponse.json({
      data: [account(ALICE, '@alice:hs'), account(BOB, '@bob:hs')],
    }),
  ),
  http.get(`${BASE}/v1/accounts/${ALICE}/devices`, () => {
    deviceReads += 1
    return HttpResponse.json({
      data: {
        user_id: '@alice:hs',
        devices: [
          {
            device_id: PHONE,
            display_name: phoneName,
            algorithms: [],
            is_verified: true,
            is_cross_signed_by_owner: true,
            local_trust_state: 'verified',
          },
        ],
      },
    })
  }),
)

beforeAll(() => server.listen({ onUnhandledRequest: 'bypass' }))
beforeEach(() => {
  deviceReads = 0
  phoneName = 'Element X iOS'
})
afterEach(() => {
  cleanup()
  server.resetHandlers()
})
afterAll(() => server.close())

const request = (flowId: string, userId: string, deviceId: string | null) => ({
  flowId,
  userId,
  deviceId,
  emoji: null,
  decimals: null,
  reason: null,
})

/** Alice verifies one of her own devices, and Bob is asked to verify Alice. */
async function twoFlows() {
  const services = testServices()
  await services.accounts.refresh()
  const { verification } = services
  verification.applyOwnUserMap(services.accounts.accounts.value)
  verification.noteFrame(
    ALICE,
    'requested',
    request('$own', '@alice:hs', PHONE),
  )
  verification.noteFrame(BOB, 'requested', request('$user', '@alice:hs', null))
  return services
}

describe('VerificationInboxPanel', () => {
  it('names the device and says which account each flow is for', async () => {
    const services = await twoFlows()
    render(
      <ServicesContext.Provider value={services}>
        <VerificationInboxPanel onClose={() => {}} />
      </ServicesContext.Provider>,
    )

    expect(
      await screen.findByRole('button', {
        name: /^Verify Element X iOS \(WqMU6x…\)\s*as @alice:hs/,
      }),
    ).toBeTruthy()
    expect(
      screen.getByRole('button', { name: /^Verify @alice:hs\s*as @bob:hs/ }),
    ).toBeTruthy()
  })

  it('falls back to the device id, and reads the devices once', async () => {
    phoneName = null
    const services = await twoFlows()
    render(
      <ServicesContext.Provider value={services}>
        <VerificationInboxPanel onClose={() => {}} />
      </ServicesContext.Provider>,
    )
    await waitFor(() =>
      expect(services.verification.devicesByAccount.value[ALICE]).toBeTruthy(),
    )
    services.verification.noteFrame(
      BOB,
      'requested',
      request('$other', '@carol:hs', null),
    )

    expect(await screen.findByText('Verify @carol:hs')).toBeTruthy()
    expect(screen.getByText(`Verify ${PHONE}`)).toBeTruthy()
    expect(deviceReads).toBe(1)
  })

  it('says in the emoji window which account is verifying', async () => {
    const services = await twoFlows()
    services.verification.open(`${BOB}\0$user`)
    const lookUp = vi.spyOn(services.verification, 'ensureDeviceName')
    render(
      <ServicesContext.Provider value={services}>
        <SasModal />
      </ServicesContext.Provider>,
    )

    expect(
      screen.getByRole('dialog', { name: 'Verify @alice:hs' }),
    ).toBeTruthy()
    expect(screen.getByText('Verifying as @bob:hs')).toBeTruthy()
    expect(lookUp.mock.calls.map(([flow]) => flow.flowId)).toEqual(['$user'])
  })
})
