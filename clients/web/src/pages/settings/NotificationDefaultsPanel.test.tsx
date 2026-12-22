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
import { afterAll, afterEach, beforeAll, expect, it } from 'vitest'
import { ServicesContext } from '../../services'
import type { NotificationDefaultsDto } from '../../stores/notification-defaults'
import { TEST_BASE_URL, testServices } from '../../test/services'
import { NotificationDefaultsPanel } from './NotificationDefaultsPanel'

const ALICE = '6b53f7f0-0000-4000-8000-000000000001'
const BOB = '6b53f7f0-0000-4000-8000-000000000002'
const PATH = `${TEST_BASE_URL}/v1/accounts/:account/notification-settings`

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  cleanup()
  server.resetHandlers()
})
afterAll(() => server.close())

const ALL: NotificationDefaultsDto = {
  group: { encrypted: 'all', unencrypted: 'all' },
  one_to_one: { encrypted: 'all', unencrypted: 'all' },
}

function account(id: string, userId: string, state = 'active') {
  return { account_id: id, user_id: userId, state, sync_state: 'live' }
}

/** The panel for these accounts, on a homeserver that keeps what is written. */
async function panel(
  accounts: unknown[],
  initial: NotificationDefaultsDto = ALL,
) {
  const kept = new Map<string, NotificationDefaultsDto>()
  const reads: string[] = []
  const answer = (id: string) =>
    HttpResponse.json({ data: { defaults: kept.get(id) ?? initial } })
  server.use(
    http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
      HttpResponse.json({ data: accounts }),
    ),
    http.get(PATH, ({ params }) => {
      reads.push(String(params.account))
      return answer(String(params.account))
    }),
    http.put(PATH, async ({ params, request }) => {
      const id = String(params.account)
      const body = (await request.json()) as {
        defaults: Partial<NotificationDefaultsDto>
      }
      kept.set(id, { ...(kept.get(id) ?? initial), ...body.defaults })
      return answer(id)
    }),
  )
  const services = testServices()
  await act(() => services.accounts.refresh())
  const view = render(
    <ServicesContext.Provider value={services}>
      <NotificationDefaultsPanel />
    </ServicesContext.Provider>,
  )
  return { ...view, kept, reads }
}

function radio(group: HTMLElement, name: string): HTMLInputElement {
  return within(group).getByRole('radio', { name }) as HTMLInputElement
}

it('changes one kind of room and leaves the other alone', async () => {
  const { findByRole, getByRole, queryByRole, kept } = await panel([
    account(ALICE, '@alice:hs'),
  ])
  const others = await findByRole('radiogroup', { name: 'All other rooms' })
  expect(radio(others, 'All messages').checked).toBe(true)
  // One account needs no heading of its own.
  expect(queryByRole('heading', { name: '@alice:hs' })).toBeNull()

  fireEvent.click(radio(others, 'Mentions and keywords'))
  await waitFor(() =>
    expect(kept.get(ALICE)?.group).toEqual({
      encrypted: 'mentions_and_keywords',
      unencrypted: 'mentions_and_keywords',
    }),
  )
  await waitFor(() =>
    expect(radio(others, 'Mentions and keywords').disabled).toBe(false),
  )
  expect(radio(others, 'Mentions and keywords').checked).toBe(true)
  const pairs = getByRole('radiogroup', { name: 'Rooms with two people' })
  expect(radio(pairs, 'All messages').checked).toBe(true)
})

it('gives each signed-in account its own group, and skips the others', async () => {
  const { findAllByRole, getByRole, kept, reads } = await panel([
    account(ALICE, '@alice:hs'),
    account(BOB, '@bob:hs'),
    account('6b53f7f0-0000-4000-8000-000000000003', '@out:hs', 'logged_out'),
  ])
  await waitFor(async () =>
    expect(await findAllByRole('radiogroup')).toHaveLength(4),
  )
  expect(getByRole('heading', { name: '@alice:hs' })).toBeTruthy()
  expect([...reads].sort()).toEqual([ALICE, BOB])

  const bob = getByRole('group', { name: 'Room defaults for @bob:hs' })
  fireEvent.click(
    radio(
      within(bob).getByRole('radiogroup', { name: 'Rooms with two people' }),
      'Mentions and keywords',
    ),
  )
  await waitFor(() => expect(kept.has(BOB)).toBe(true))
  expect(kept.has(ALICE)).toBe(false)
})

it('says so when encrypted and unencrypted rooms differ, and one choice sets both', async () => {
  const { findByRole, findByText, queryByText, kept } = await panel(
    [account(ALICE, '@alice:hs')],
    {
      ...ALL,
      group: { encrypted: 'all', unencrypted: 'mentions_and_keywords' },
    },
  )
  const others = await findByRole('radiogroup', { name: 'All other rooms' })
  expect(radio(others, 'All messages').checked).toBe(false)
  expect(radio(others, 'Mentions and keywords').checked).toBe(false)
  await findByText(
    /Encrypted rooms: All messages\. Unencrypted rooms: Mentions and keywords\./,
  )

  fireEvent.click(radio(others, 'All messages'))
  await waitFor(() => expect(kept.get(ALICE)?.group).toEqual(ALL.group))
  await waitFor(() =>
    expect(queryByText(/Set differently in another app/)).toBeNull(),
  )
})

it('says once that an old server cannot change the defaults', async () => {
  server.use(
    http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
      HttpResponse.json({
        data: [account(ALICE, '@alice:hs'), account(BOB, '@bob:hs')],
      }),
    ),
    http.get(PATH, () =>
      HttpResponse.json(
        { error: { code: 'not_found', message: 'route not found' } },
        { status: 404 },
      ),
    ),
  )
  const services = testServices()
  await act(() => services.accounts.refresh())
  const { findAllByText, queryByRole } = render(
    <ServicesContext.Provider value={services}>
      <NotificationDefaultsPanel />
    </ServicesContext.Provider>,
  )
  expect(
    await findAllByText(/This Axon server cannot change notification settings/),
  ).toHaveLength(1)
  expect(queryByRole('radiogroup')).toBeNull()
})
