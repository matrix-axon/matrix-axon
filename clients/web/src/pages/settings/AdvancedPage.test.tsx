import { cleanup, fireEvent, render, waitFor } from '@testing-library/preact'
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
import { ServicesContext } from '../../services'
import { TEST_BASE_URL, testServices } from '../../test/services'
import { AdvancedPage } from './AdvancedPage'
import { formatServerBuildLine } from './ServerStatus'

const ACCOUNT_ID = '6b53f7f0-0000-4000-8000-000000000001'

/** A backfill paused for disk space, part-way through one account. */
const STATUS = {
  backfill: {
    paused: true,
    reason: 'low_disk',
    free_bytes: 2 * 1024 ** 3,
    accounts: [
      {
        account_id: ACCOUNT_ID,
        events: 1234,
        rooms_total: 10,
        rooms_backfilled: 7,
        complete: false,
      },
    ],
  },
}

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  cleanup()
  server.resetHandlers()
})
afterAll(() => server.close())

function renderPage(status: unknown = STATUS) {
  server.use(
    http.get(`${TEST_BASE_URL}/v1/status`, () =>
      HttpResponse.json({ data: status }),
    ),
  )
  return render(
    <ServicesContext.Provider value={testServices()}>
      <AdvancedPage />
    </ServicesContext.Provider>,
  )
}

// Axon status moved here from the Accounts page (ADR 0148 § 2).
describe('Axon status on the Advanced page', () => {
  it('shows the backfill status including the paused warning', async () => {
    const { findByText, getByText } = renderPage()
    expect(await findByText('paused (low_disk)')).toBeTruthy()
    expect(getByText(/7\/10 rooms backfilled/)).toBeTruthy()
  })

  it('shows build and sync details from newer server status responses', async () => {
    const since = Date.UTC(2026, 6, 22, 12, 0, 0)
    const newerStatus = {
      backfill: { paused: false, free_bytes: 0, accounts: [] },
      build: {
        version: '0.15.0',
        git_hash: 'abcdef1234567890',
        profile: 'release',
        build_time: '2026-07-22T12:34:56Z',
        rustc_version: 'rustc 1.89.0',
      },
      sync: [
        {
          account_id: ACCOUNT_ID,
          state: 'running',
          since_ms: since,
        },
      ],
    }
    const { container, findByRole, findByText, getByText } =
      renderPage(newerStatus)

    expect(await findByText('0.15.0')).toBeTruthy()
    expect(getByText('abcdef123456')).toBeTruthy()
    expect(container.textContent).toContain('release')
    expect(getByText('rustc 1.89.0')).toBeTruthy()
    expect(await findByRole('heading', { name: 'Sync service' })).toBeTruthy()
    expect(getByText('running')).toBeTruthy()
    expect(getByText(ACCOUNT_ID.slice(0, 8))).toBeTruthy()
    expect(
      container.querySelector(
        `time[datetime="${new Date(since).toISOString()}"]`,
      ),
    ).toBeTruthy()
  })

  it('copies the axon server version from server status', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText },
    })
    const { findByRole } = renderPage({
      backfill: { paused: false, free_bytes: 0, accounts: [] },
      build: {
        version: '0.15.0',
        git_hash: 'abcdef1234567890',
        profile: 'release',
        build_time: '2026-07-22T12:34:56Z',
        rustc_version: 'rustc 1.89.0',
      },
    })

    fireEvent.click(await findByRole('button', { name: 'Copy server status' }))
    await waitFor(() =>
      expect(writeText).toHaveBeenCalledWith(
        formatServerBuildLine({
          version: '0.15.0',
          git_hash: 'abcdef1234567890',
          profile: 'release',
          build_time: '2026-07-22T12:34:56Z',
          rustc_version: 'rustc 1.89.0',
        }),
      ),
    )
  })
})
