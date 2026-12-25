import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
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
  {
    switchable = true,
    unreachable = () => false,
    keywords,
    refuses = () => false,
  }: {
    switchable?: boolean
    unreachable?: (id: string) => boolean
    /** Each account's keywords, or left out for a server without them. */
    keywords?: Record<string, string[]>
    /** Whether an account's keyword write is refused. */
    refuses?: (id: string) => boolean
  } = {},
) {
  const kept = new Map<string, NotificationDefaultsDto>()
  const reads: string[] = []
  const disabled = new Map<string, boolean>()
  const answer = (id: string) =>
    HttpResponse.json({
      data: {
        defaults: kept.get(id) ?? initial,
        ...(switchable ? { all_disabled: disabled.get(id) ?? false } : {}),
        ...(keywords === undefined ? {} : { keywords: keywords[id] ?? [] }),
      },
    })
  server.use(
    http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
      HttpResponse.json({ data: accounts }),
    ),
    http.get(PATH, ({ params }) => {
      reads.push(String(params.account))
      if (unreachable(String(params.account))) {
        return HttpResponse.json(
          { error: { code: 'unavailable', message: 'account offline' } },
          { status: 503 },
        )
      }
      return answer(String(params.account))
    }),
    http.put(PATH, async ({ params, request }) => {
      const id = String(params.account)
      const body = (await request.json()) as {
        defaults?: Partial<NotificationDefaultsDto>
        all_disabled?: boolean
        add_keyword?: string
        remove_keyword?: string
      }
      const { add_keyword: added, remove_keyword: removed } = body
      if (keywords !== undefined && (added ?? removed) !== undefined) {
        if (refuses(id)) {
          return HttpResponse.json(
            { error: { code: 'bad_request', message: 'not that keyword' } },
            { status: 400 },
          )
        }
        const others = (keywords[id] ?? []).filter(
          (keyword) => keyword !== added && keyword !== removed,
        )
        keywords[id] = added === undefined ? others : [...others, added]
      }
      if (body.all_disabled !== undefined) disabled.set(id, body.all_disabled)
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
  return { ...view, kept, disabled, reads }
}

function choice(scope: HTMLElement, name: string): HTMLSelectElement {
  return within(scope).getByRole('combobox', { name }) as HTMLSelectElement
}

it('changes one kind of room and leaves the other alone', async () => {
  const { findByRole, getByRole, queryByRole, kept } = await panel([
    account(ALICE, '@alice:hs'),
  ])
  const others = (await findByRole('combobox', {
    name: 'All other rooms',
  })) as HTMLSelectElement
  expect(others.value).toBe('all')
  // One account needs no heading of its own.
  expect(queryByRole('heading', { name: '@alice:hs' })).toBeNull()

  fireEvent.change(others, { target: { value: 'mentions_and_keywords' } })
  await waitFor(() =>
    expect(kept.get(ALICE)?.group).toEqual({
      encrypted: 'mentions_and_keywords',
      unencrypted: 'mentions_and_keywords',
    }),
  )
  await waitFor(() => expect(others.disabled).toBe(false))
  expect(others.value).toBe('mentions_and_keywords')
  const pairs = getByRole('combobox', { name: 'Rooms with two people' })
  expect((pairs as HTMLSelectElement).value).toBe('all')
})

it('gives each signed-in account its own group, and skips the others', async () => {
  const { findAllByRole, getByRole, kept, reads } = await panel([
    account(ALICE, '@alice:hs'),
    account(BOB, '@bob:hs'),
    account('6b53f7f0-0000-4000-8000-000000000003', '@out:hs', 'logged_out'),
  ])
  await waitFor(async () =>
    expect(await findAllByRole('combobox')).toHaveLength(6),
  )
  expect(getByRole('heading', { name: '@alice:hs' })).toBeTruthy()
  expect([...reads].sort()).toEqual([ALICE, BOB])

  const bob = getByRole('group', { name: 'Notifications for @bob:hs' })
  fireEvent.change(choice(bob, 'Rooms with two people'), {
    target: { value: 'mentions_and_keywords' },
  })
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
  const others = (await findByRole('combobox', {
    name: 'All other rooms',
  })) as HTMLSelectElement
  expect(others.selectedOptions[0].textContent).toBe('Mixed')
  await findByText(
    /Encrypted rooms: All messages\. Unencrypted rooms: Mentions and keywords\./,
  )

  fireEvent.change(others, { target: { value: 'all' } })
  await waitFor(() => expect(kept.get(ALICE)?.group).toEqual(ALL.group))
  await waitFor(() =>
    expect(queryByText(/Encrypted and unencrypted rooms differ/)).toBeNull(),
  )
})

it('disables all notifications for one account only', async () => {
  const { findAllByRole, getByRole, disabled } = await panel([
    account(ALICE, '@alice:hs'),
    account(BOB, '@bob:hs'),
  ])
  await waitFor(async () =>
    expect(
      await findAllByRole('checkbox', { name: 'Disable all notifications' }),
    ).toHaveLength(3),
  )
  const bob = getByRole('group', { name: 'Notifications for @bob:hs' })
  const box = within(bob).getByRole('checkbox') as HTMLInputElement
  fireEvent.click(box)
  await waitFor(() => expect(disabled.get(BOB)).toBe(true))
  await waitFor(() => expect(box.disabled).toBe(false))
  expect(box.checked).toBe(true)
  expect(disabled.has(ALICE)).toBe(false)
})

it('sets every account from one choice, then lets one differ', async () => {
  const { findByRole, getByRole, kept, disabled } = await panel([
    account(ALICE, '@alice:hs'),
    account(BOB, '@bob:hs'),
  ])
  const all = await findByRole('group', { name: 'All accounts' })
  const others = (await waitFor(() =>
    choice(all, 'All other rooms'),
  )) as HTMLSelectElement
  const bob = getByRole('group', { name: 'Notifications for @bob:hs' })

  fireEvent.change(others, { target: { value: 'mentions_and_keywords' } })
  await waitFor(() => expect(others.disabled).toBe(false))
  for (const id of [ALICE, BOB]) {
    expect(kept.get(id)?.group.encrypted).toBe('mentions_and_keywords')
  }

  fireEvent.change(choice(bob, 'All other rooms'), {
    target: { value: 'all' },
  })
  await waitFor(() => expect(others.selectedOptions[0].text).toBe('Mixed'))
  expect(kept.get(ALICE)?.group.encrypted).toBe('mentions_and_keywords')

  // The switch is mixed once one account differs, and one click turns all on.
  const master = within(all).getByRole('checkbox') as HTMLInputElement
  fireEvent.click(within(bob).getByRole('checkbox'))
  await waitFor(() => expect(master.indeterminate).toBe(true))
  await waitFor(() => expect(master.disabled).toBe(false))
  fireEvent.click(master)
  await waitFor(() => expect(disabled.get(ALICE)).toBe(true))
  await waitFor(() => expect(master.indeterminate).toBe(false))
  expect(master.checked).toBe(true)
  expect(disabled.get(BOB)).toBe(true)
})

it('leaves an account that could not be loaded out of the all-accounts values', async () => {
  let unreachable = [BOB]
  const { findByRole, kept } = await panel(
    [account(ALICE, '@alice:hs'), account(BOB, '@bob:hs')],
    ALL,
    { unreachable: (id) => unreachable.includes(id) },
  )
  const all = await findByRole('group', { name: 'All accounts' })
  const others = await waitFor(() => choice(all, 'All other rooms'))
  expect(others.value).toBe('all')
  expect(within(all).queryByText(/differ/)).toBeNull()

  // A choice still goes to every account.
  unreachable = []
  fireEvent.change(others, { target: { value: 'mentions_and_keywords' } })
  await waitFor(() => expect(kept.has(BOB)).toBe(true))
  expect(kept.has(ALICE)).toBe(true)
  await waitFor(() => expect(others.disabled).toBe(false))
})

it('offers no all-accounts choice when no account could be loaded', async () => {
  const { findByText, queryAllByRole } = await panel(
    [account(ALICE, '@alice:hs'), account(BOB, '@bob:hs')],
    ALL,
    { unreachable: () => true },
  )
  await findByText('None of the accounts below could be loaded.')
  expect(queryAllByRole('combobox')).toHaveLength(0)
})

it('blames the all-accounts choice only for its own failures', async () => {
  const { findByRole, getByRole, queryByText } = await panel([
    account(ALICE, '@alice:hs'),
    account(BOB, '@bob:hs'),
  ])
  const all = await findByRole('group', { name: 'All accounts' })
  const others = await waitFor(() => choice(all, 'All other rooms'))
  const banner = /Not every account could be changed/
  const refuse = (id: string) =>
    server.use(
      http.put(PATH, ({ params }) =>
        String(params.account) === id
          ? HttpResponse.json(
              { error: { code: 'upstream', message: 'refused' } },
              { status: 502 },
            )
          : undefined,
      ),
    )
  const bob = getByRole('group', { name: 'Notifications for @bob:hs' })

  refuse(BOB)
  fireEvent.change(others, { target: { value: 'mentions_and_keywords' } })
  await waitFor(() => expect(queryByText(banner)).toBeTruthy())
  await waitFor(() => expect(others.disabled).toBe(false))

  // The same account then fails on its own.
  fireEvent.change(choice(bob, 'Rooms with two people'), {
    target: { value: 'mentions_and_keywords' },
  })
  await waitFor(() => expect(queryByText(banner)).toBeNull())
  await within(bob).findByText(/refused/)
  expect(queryByText(banner)).toBeNull()
})

it("does not show one account's pending write as every account's", async () => {
  const { findByRole, getByRole } = await panel([
    account(ALICE, '@alice:hs'),
    account(BOB, '@bob:hs'),
  ])
  const all = await findByRole('group', { name: 'All accounts' })
  const others = await waitFor(() => choice(all, 'All other rooms'))
  const master = within(all).getByRole('checkbox') as HTMLInputElement
  const bob = getByRole('group', { name: 'Notifications for @bob:hs' })
  const bobMaster = within(bob).getByRole('checkbox') as HTMLInputElement
  let answer = () => {}
  server.use(
    http.put(PATH, async () => {
      await new Promise<void>((resolve) => {
        answer = resolve
      })
      return HttpResponse.json({ data: { defaults: ALL, all_disabled: false } })
    }),
  )

  fireEvent.click(bobMaster)
  await waitFor(() => expect(master.disabled).toBe(true))
  expect(bobMaster.checked).toBe(true)
  expect(master.checked).toBe(false)
  expect(within(all).queryAllByRole('combobox')).toHaveLength(2)
  answer()
  await waitFor(() => expect(master.disabled).toBe(false))

  fireEvent.change(choice(bob, 'All other rooms'), {
    target: { value: 'mentions_and_keywords' },
  })
  await waitFor(() => expect(others.disabled).toBe(true))
  expect(choice(bob, 'All other rooms').value).toBe('mentions_and_keywords')
  expect(others.value).toBe('all')
  answer()
  await waitFor(() => expect(others.disabled).toBe(false))
})

it('shows an all-accounts choice until its last write is answered', async () => {
  const { findByRole, getByRole } = await panel([
    account(ALICE, '@alice:hs'),
    account(BOB, '@bob:hs'),
  ])
  const all = await findByRole('group', { name: 'All accounts' })
  const others = await waitFor(() => choice(all, 'All other rooms'))
  const alice = getByRole('group', { name: 'Notifications for @alice:hs' })
  const both = {
    encrypted: 'mentions_and_keywords',
    unencrypted: 'mentions_and_keywords',
  }
  let answerBob = () => {}
  server.use(
    http.put(PATH, async ({ params }) => {
      if (String(params.account) === BOB) {
        await new Promise<void>((resolve) => {
          answerBob = resolve
        })
      }
      return HttpResponse.json({
        data: { defaults: { ...ALL, group: both }, all_disabled: false },
      })
    }),
  )
  fireEvent.change(others, { target: { value: 'mentions_and_keywords' } })
  await waitFor(() =>
    expect(choice(alice, 'All other rooms').disabled).toBe(false),
  )
  // One account has it and the other does not yet, which is not Mixed.
  expect(others.value).toBe('mentions_and_keywords')
  expect(others.disabled).toBe(true)
  answerBob()
  await waitFor(() => expect(others.disabled).toBe(false))
  expect(others.value).toBe('mentions_and_keywords')
})

it('offers no all-accounts group for a single account', async () => {
  const { findAllByRole, queryByRole } = await panel([
    account(ALICE, '@alice:hs'),
  ])
  await findAllByRole('combobox')
  expect(queryByRole('group', { name: 'All accounts' })).toBeNull()
})

it('hides the dropdowns while everything is off, and brings them back', async () => {
  const { findByRole, getByRole, queryAllByRole, kept } = await panel(
    [account(ALICE, '@alice:hs')],
    {
      ...ALL,
      group: {
        encrypted: 'mentions_and_keywords',
        unencrypted: 'mentions_and_keywords',
      },
    },
  )
  const box = (await findByRole('checkbox')) as HTMLInputElement
  expect(queryAllByRole('combobox')).toHaveLength(2)

  fireEvent.click(box)
  await waitFor(() => expect(box.disabled).toBe(false))
  expect(box.checked).toBe(true)
  expect(queryAllByRole('combobox')).toHaveLength(0)

  fireEvent.click(box)
  await waitFor(() => expect(box.disabled).toBe(false))
  const others = getByRole('combobox', { name: 'All other rooms' })
  expect((others as HTMLSelectElement).value).toBe('mentions_and_keywords')
  expect(getByRole('combobox', { name: 'Rooms with two people' })).toBeTruthy()
  // Hiding them wrote nothing to the defaults.
  expect(kept.get(ALICE)).toMatchObject({
    group: { encrypted: 'mentions_and_keywords' },
  })
})

it('brings the dropdowns back when turning everything off fails', async () => {
  const { findByRole, findByText, queryAllByRole } = await panel([
    account(ALICE, '@alice:hs'),
  ])
  const box = (await findByRole('checkbox')) as HTMLInputElement
  server.use(
    http.put(PATH, () =>
      HttpResponse.json(
        { error: { code: 'upstream', message: 'refused' } },
        { status: 502 },
      ),
    ),
  )
  fireEvent.click(box)
  await findByText(/Could not change notification settings: refused/)
  expect(box.checked).toBe(false)
  expect(queryAllByRole('combobox')).toHaveLength(2)
})

it('keeps the all-accounts dropdowns until every account is off', async () => {
  const { findByRole, getByRole } = await panel([
    account(ALICE, '@alice:hs'),
    account(BOB, '@bob:hs'),
  ])
  const all = await findByRole('group', { name: 'All accounts' })
  await waitFor(() => choice(all, 'All other rooms'))
  const bob = getByRole('group', { name: 'Notifications for @bob:hs' })
  const master = within(all).getByRole('checkbox') as HTMLInputElement

  fireEvent.click(within(bob).getByRole('checkbox'))
  await waitFor(() => expect(master.indeterminate).toBe(true))
  await waitFor(() => expect(master.disabled).toBe(false))
  expect(within(bob).queryAllByRole('combobox')).toHaveLength(0)
  expect(within(all).queryAllByRole('combobox')).toHaveLength(2)

  fireEvent.click(master)
  await waitFor(() => expect(master.indeterminate).toBe(false))
  await waitFor(() => expect(master.disabled).toBe(false))
  expect(within(all).queryAllByRole('combobox')).toHaveLength(0)
})

it('keeps what the switch does behind an info button', async () => {
  const { findByRole, getByRole, queryByRole, queryByText } = await panel([
    account(ALICE, '@alice:hs'),
  ])
  const info = await findByRole('button', {
    name: 'About turning off notifications',
  })
  expect(queryByText(/mentions included/)).toBeNull()

  fireEvent.click(info)
  const note = getByRole('note', { name: 'Turning off notifications' })
  expect(note.textContent).toMatch(/mentions included/)
  // Reading about the switch does not flip it.
  const box = getByRole('checkbox') as HTMLInputElement
  expect(box.checked).toBe(false)

  fireEvent.pointerDown(box)
  expect(queryByRole('note')).toBeNull()

  fireEvent.click(info)
  fireEvent.keyDown(info, { key: 'Escape' })
  expect(queryByRole('note')).toBeNull()
  expect(document.activeElement).toBe(info)
})

it('offers no switch on a server that does not report one', async () => {
  const { findAllByRole, queryByRole } = await panel(
    [account(ALICE, '@alice:hs')],
    ALL,
    { switchable: false },
  )
  await findAllByRole('combobox')
  expect(queryByRole('checkbox')).toBeNull()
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
  expect(queryByRole('combobox')).toBeNull()
})

function group(name: string): HTMLElement {
  return screen.getByRole('group', { name })
}

function field(scope: HTMLElement, name = 'Add a keyword'): HTMLInputElement {
  return within(scope).getByRole('textbox', { name }) as HTMLInputElement
}

function listed(scope: HTMLElement): string[] {
  return within(scope)
    .queryAllByRole('button', { name: /^Remove (?!all$)/ })
    .map((button) => button.getAttribute('aria-label')!.slice('Remove '.length))
}

function add(scope: HTMLElement, text: string, name?: string) {
  const input = field(scope, name)
  fireEvent.input(input, { target: { value: text } })
  fireEvent.submit(input.form!)
}

it('adds and removes one keyword and keeps the others', async () => {
  const keywords = { [ALICE]: ['axon'] }
  const { findByText } = await panel([account(ALICE, '@alice:hs')], ALL, {
    keywords,
  })
  await findByText('axon')
  const alice = group('Notifications for @alice:hs')

  add(alice, '  release notes ')
  await waitFor(() => expect(listed(alice)).toEqual(['axon', 'release notes']))
  await waitFor(() => expect(field(alice).value).toBe(''))

  fireEvent.click(within(alice).getByRole('button', { name: 'Remove axon' }))
  await waitFor(() => expect(listed(alice)).toEqual(['release notes']))
  expect(keywords[ALICE]).toEqual(['release notes'])
  // Focus would otherwise go to the page with the button that had it.
  expect(alice.contains(document.activeElement)).toBe(true)
})

it('keeps a refused keyword in the field until it is edited and added', async () => {
  let refusing = true
  const { findByRole } = await panel([account(ALICE, '@alice:hs')], ALL, {
    keywords: {},
    refuses: () => refusing,
  })
  await findByRole('textbox', { name: 'Add a keyword' })
  const alice = group('Notifications for @alice:hs')
  add(alice, '.net')
  expect((await findByRole('alert')).textContent).toContain('not that keyword')
  await waitFor(() => expect(field(alice).readOnly).toBe(false))
  expect(field(alice).value).toBe('.net')

  refusing = false
  add(alice, 'dotnet')
  await waitFor(() => expect(listed(alice)).toEqual(['dotnet']))
  await waitFor(() => expect(field(alice).value).toBe(''))
  expect(screen.queryByRole('alert')).toBeNull()
})

it('keeps a refused keyword in the field while another is removed', async () => {
  const keywords: Record<string, string[]> = { [ALICE]: ['axon', 'release'] }
  let refusing = true
  await panel([account(ALICE, '@alice:hs')], ALL, {
    keywords,
    refuses: () => refusing,
  })
  await screen.findByText('axon')
  const alice = group('Notifications for @alice:hs')
  add(alice, 'deploy')
  await screen.findByRole('alert')
  await waitFor(() => expect(field(alice).readOnly).toBe(false))

  // What the server asks for when the account has as many as it can.
  refusing = false
  fireEvent.click(within(alice).getByRole('button', { name: 'Remove axon' }))
  await waitFor(() => expect(listed(alice)).toEqual(['release']))
  await waitFor(() => expect(field(alice).readOnly).toBe(false))
  expect(field(alice).value).toBe('deploy')

  fireEvent.submit(field(alice).form!)
  await waitFor(() => expect(field(alice).value).toBe(''))
  expect(keywords[ALICE]).toEqual(['release', 'deploy'])
})

it('keeps a keyword one account refused while that account changes', async () => {
  const keywords: Record<string, string[]> = { [ALICE]: [], [BOB]: ['axon'] }
  let refusing = true
  await panel([account(ALICE, '@alice:hs'), account(BOB, '@bob:hs')], ALL, {
    keywords,
    refuses: (id) => refusing && id === BOB,
  })
  const name = 'Add a keyword to every account'
  await screen.findByRole('textbox', { name })
  const all = group('All accounts')
  add(all, 'deploy', name)
  await within(all).findByRole('alert')
  await waitFor(() => expect(field(all, name).readOnly).toBe(false))

  refusing = false
  const bob = group('Notifications for @bob:hs')
  fireEvent.click(within(bob).getByRole('button', { name: 'Remove axon' }))
  await waitFor(() => expect(listed(bob)).toEqual([]))
  await waitFor(() => expect(field(all, name).readOnly).toBe(false))
  expect(field(all, name).value).toBe('deploy')

  // Added on that account alone, it is now on every account.
  add(bob, 'Deploy')
  await waitFor(() => expect(field(all, name).value).toBe(''))
  expect(keywords).toEqual({ [ALICE]: ['deploy'], [BOB]: ['Deploy'] })
})

it('lists a keyword spelled differently once and removes every spelling', async () => {
  const keywords = { [ALICE]: ['Axon', 'deploy'], [BOB]: ['axon', 'release'] }
  await panel([account(ALICE, '@alice:hs'), account(BOB, '@bob:hs')], ALL, {
    keywords,
  })
  const name = 'Add a keyword to every account'
  await screen.findByRole('textbox', { name })
  const all = group('All accounts')
  expect(listed(all)).toEqual([
    'axon from every account',
    'deploy from every account',
    'release from every account',
  ])
  fireEvent.click(within(all).getByRole('button', { name: 'Remove all' }))
  within(all).getByText('Remove all 3 keywords from every account?')
  fireEvent.click(within(all).getByRole('button', { name: 'Cancel' }))

  fireEvent.click(
    within(all).getByRole('button', { name: 'Remove axon from every account' }),
  )
  await waitFor(() =>
    expect(keywords).toEqual({ [ALICE]: ['deploy'], [BOB]: ['release'] }),
  )
  await waitFor(() =>
    expect(listed(all)).toEqual([
      'deploy from every account',
      'release from every account',
    ]),
  )
})

it('returns focus to the field when the button adds a keyword', async () => {
  await panel([account(ALICE, '@alice:hs')], ALL, { keywords: {} })
  await screen.findByRole('textbox', { name: 'Add a keyword' })
  const alice = group('Notifications for @alice:hs')
  fireEvent.input(field(alice), { target: { value: 'axon' } })
  const button = within(alice).getByRole('button', { name: 'Add' })
  button.focus()
  expect(document.activeElement).toBe(button)
  fireEvent.click(button)
  await waitFor(() => expect(field(alice).value).toBe(''))
  expect(document.activeElement).toBe(field(alice))
})

it('says when an account that could not be loaded may keep keywords', async () => {
  const keywords = { [ALICE]: ['x', 'y'], [BOB]: ['x', 'mine'] }
  let unreachable = true
  await panel([account(ALICE, '@alice:hs'), account(BOB, '@bob:hs')], ALL, {
    keywords,
    unreachable: (id) => unreachable && id === BOB,
  })
  await screen.findByRole('textbox', { name: 'Add a keyword to every account' })
  const all = within(group('All accounts'))
  all.getByText(/An account below could not be loaded/)

  unreachable = false
  fireEvent.click(screen.getByRole('button', { name: 'Retry' }))
  await all.findByText('mine')
  expect(all.queryByText(/could not be loaded/)).toBeNull()
})

it('adds a keyword to every account and replaces none', async () => {
  const keywords: Record<string, string[]> = { [ALICE]: ['axon'], [BOB]: [] }
  let refusing = true
  await panel([account(ALICE, '@alice:hs'), account(BOB, '@bob:hs')], ALL, {
    keywords,
    refuses: (id) => refusing && id === BOB,
  })
  const name = 'Add a keyword to every account'
  await screen.findByRole('textbox', { name })
  const all = group('All accounts')
  expect(listed(all)).toEqual(['axon from every account'])

  add(all, 'deploy', name)
  await within(all).findByRole('alert')
  expect(keywords).toEqual({ [ALICE]: ['axon', 'deploy'], [BOB]: [] })
  // One account still lacks it, so it can be sent again.
  await waitFor(() => expect(field(all, name).readOnly).toBe(false))
  expect(field(all, name).value).toBe('deploy')

  refusing = false
  fireEvent.submit(field(all, name).form!)
  await waitFor(() => expect(field(all, name).value).toBe(''))
  expect(keywords).toEqual({ [ALICE]: ['axon', 'deploy'], [BOB]: ['deploy'] })
})

it('removes a keyword from every account, one with everything off included', async () => {
  const keywords: Record<string, string[]> = {
    [ALICE]: ['axon'],
    [BOB]: ['bob only'],
  }
  await panel([account(ALICE, '@alice:hs'), account(BOB, '@bob:hs')], ALL, {
    keywords,
  })
  const name = 'Add a keyword to every account'
  await screen.findByRole('textbox', { name })
  const all = group('All accounts')
  const bob = group('Notifications for @bob:hs')
  fireEvent.click(within(bob).getByLabelText('Disable all notifications'))
  await waitFor(() => expect(listed(bob)).toEqual([]))
  await waitFor(() => expect(field(all, name).readOnly).toBe(false))

  add(all, 'deploy', name)
  await waitFor(() => expect(keywords[BOB]).toEqual(['bob only', 'deploy']))
  // Bob's own list is hidden, so this is the only place that shows both.
  await waitFor(() =>
    expect(listed(all)).toEqual([
      'axon from every account',
      'bob only from every account',
      'deploy from every account',
    ]),
  )
  const remove = async (keyword: string) => {
    const button = within(all).getByRole('button', {
      name: `Remove ${keyword} from every account`,
    }) as HTMLButtonElement
    await waitFor(() => expect(button.disabled).toBe(false))
    fireEvent.click(button)
    await waitFor(() => expect(button.isConnected).toBe(false))
  }
  await remove('deploy')
  await remove('bob only')
  expect(keywords).toEqual({ [ALICE]: ['axon'], [BOB]: [] })
})

it("removes all of an account's keywords only after asking", async () => {
  const keywords = { [ALICE]: ['axon', 'deploy'], [BOB]: ['axon'] }
  await panel([account(ALICE, '@alice:hs'), account(BOB, '@bob:hs')], ALL, {
    keywords,
  })
  await screen.findByRole('textbox', { name: 'Add a keyword to every account' })
  const alice = within(group('Notifications for @alice:hs'))
  // One keyword has its own button already.
  const bob = within(group('Notifications for @bob:hs'))
  expect(bob.queryByRole('button', { name: 'Remove all' })).toBeNull()

  fireEvent.click(alice.getByRole('button', { name: 'Remove all' }))
  alice.getByText('Remove all 2 keywords?')
  const cancel = alice.getByRole('button', { name: 'Cancel' })
  expect(document.activeElement).toBe(cancel)
  fireEvent.click(cancel)
  expect(keywords[ALICE]).toEqual(['axon', 'deploy'])

  fireEvent.click(await alice.findByRole('button', { name: 'Remove all' }))
  fireEvent.click(alice.getByRole('button', { name: 'Confirm remove all' }))
  await alice.findByText('No keywords.')
  expect(keywords).toEqual({ [ALICE]: [], [BOB]: ['axon'] })
})

it('removes all keywords from every account, one with everything off included', async () => {
  const keywords = { [ALICE]: ['axon', 'alice only'], [BOB]: ['axon', 'bob'] }
  await panel([account(ALICE, '@alice:hs'), account(BOB, '@bob:hs')], ALL, {
    keywords,
  })
  const name = 'Add a keyword to every account'
  await screen.findByRole('textbox', { name })
  const all = group('All accounts')
  const bob = within(group('Notifications for @bob:hs'))
  fireEvent.click(bob.getByLabelText('Disable all notifications'))
  await waitFor(() => expect(bob.queryByText('Keywords')).toBeNull())
  await waitFor(() => expect(field(all, name).readOnly).toBe(false))

  fireEvent.click(within(all).getByRole('button', { name: 'Remove all' }))
  within(all).getByText('Remove all 3 keywords from every account?')
  fireEvent.click(
    within(all).getByRole('button', { name: 'Confirm remove all' }),
  )
  await within(all).findByText('No keywords.')
  expect(keywords).toEqual({ [ALICE]: [], [BOB]: [] })
})

it('hides the keywords while everything is off', async () => {
  const { findByText } = await panel([account(ALICE, '@alice:hs')], ALL, {
    keywords: { [ALICE]: ['axon'] },
  })
  await findByText('axon')
  fireEvent.click(screen.getByLabelText('Disable all notifications'))
  await waitFor(() => expect(screen.queryByText('axon')).toBeNull())
  expect(screen.queryByRole('textbox')).toBeNull()
})

it('offers no keywords on a server that does not list them', async () => {
  const { findAllByRole } = await panel([
    account(ALICE, '@alice:hs'),
    account(BOB, '@bob:hs'),
  ])
  await waitFor(async () =>
    expect(await findAllByRole('combobox')).toHaveLength(6),
  )
  expect(screen.queryByRole('textbox')).toBeNull()
})
