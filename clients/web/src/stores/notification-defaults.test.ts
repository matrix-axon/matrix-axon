import { signal } from '@preact/signals'
import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import { afterAll, afterEach, beforeAll, expect, it, vi } from 'vitest'
import { createApiClient } from '../api/client'
import { NOTIFICATION_SETTINGS_CHANGED, type LiveFrame } from '../api/frames'
import type { LiveConnection } from './live-connection'
import {
  createNotificationDefaultsStore,
  defaultModeOf,
  type DefaultNotificationMode,
  type NotificationDefaultsDto,
} from './notification-defaults'

const BASE_URL = 'http://axon.test'
const PATH = `${BASE_URL}/v1/accounts/:account/notification-settings`
const ACCOUNT = '6b53f7f0-0000-4000-8000-000000000001'
const OTHER = '6b53f7f0-0000-4000-8000-000000000002'

const server = setupServer()
const disposers: Array<() => void> = []
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  for (const dispose of disposers.splice(0)) dispose()
  server.resetHandlers()
})
afterAll(() => server.close())

function defaults(
  group: DefaultNotificationMode,
  oneToOne: DefaultNotificationMode = 'all',
): NotificationDefaultsDto {
  return {
    group: { encrypted: group, unencrypted: group },
    one_to_one: { encrypted: oneToOne, unencrypted: oneToOne },
  }
}

/** The route's answer for an account with these defaults. */
function settings(value: NotificationDefaultsDto, all_disabled = false) {
  return { defaults: value, all_disabled }
}

/**
 * A homeserver that keeps each account's defaults. Answers can be held, and
 * each is computed when its request arrives, so a test decides both what a
 * read saw and the order in which answers land.
 */
function harness() {
  const kept = new Map<string, NotificationDefaultsDto>()
  const disabled = new Set<string>()
  /** Left out of the answers until a test sets it, as by an older server. */
  const listed: { keywords?: string[] } = {}
  const calls: Array<{ method: 'GET' | 'PUT'; account: string }> = []
  const bodies: unknown[] = []
  const held: Array<() => void> = []
  let holding = false
  let failWrite: { status: number; code: string; landed: boolean } | null = null
  const later = (body: Response): Response | Promise<Response> =>
    holding
      ? new Promise<Response>((resolve) => held.push(() => resolve(body)))
      : body
  const answer = (account: string) =>
    HttpResponse.json({
      data: {
        ...settings(
          kept.get(account) ?? defaults('all'),
          disabled.has(account),
        ),
        ...listed,
      },
    })
  server.use(
    http.get(PATH, ({ params }) => {
      const account = String(params.account)
      calls.push({ method: 'GET', account })
      return later(answer(account))
    }),
    http.put(PATH, async ({ params, request }) => {
      const account = String(params.account)
      const body = (await request.json()) as {
        defaults?: Partial<NotificationDefaultsDto>
        all_disabled?: boolean
        add_keyword?: string
        remove_keyword?: string
      }
      calls.push({ method: 'PUT', account })
      bodies.push(body)
      if (failWrite === null || failWrite.landed) {
        kept.set(account, {
          ...(kept.get(account) ?? defaults('all')),
          ...body.defaults,
        })
        const { add_keyword: added, remove_keyword: removed } = body
        if (added !== undefined) {
          listed.keywords = [...(listed.keywords ?? []), added]
        }
        if (removed !== undefined) {
          listed.keywords = listed.keywords?.filter((word) => word !== removed)
        }
        if (body.all_disabled === true) disabled.add(account)
        if (body.all_disabled === false) disabled.delete(account)
      }
      return later(
        failWrite === null
          ? answer(account)
          : HttpResponse.json(
              {
                error: {
                  code: failWrite.code,
                  message: `${failWrite.code} happened`,
                },
              },
              { status: failWrite.status },
            ),
      )
    }),
  )
  const listeners = new Set<(frame: LiveFrame) => void>()
  const reconnects = signal(0)
  const live = {
    reconnects,
    subscribe(listener: (frame: LiveFrame) => void) {
      listeners.add(listener)
      return () => listeners.delete(listener)
    },
  } as unknown as LiveConnection
  const api = createApiClient(
    {
      getToken: () => 'tok-test',
      onAuthFailure: () => {},
      LoginBootstrap: () => null,
    },
    BASE_URL,
  )
  const store = createNotificationDefaultsStore(api, live)
  disposers.push(() => store.dispose())
  return {
    store,
    kept,
    listed,
    bodies,
    of: (account = ACCOUNT) => store.state.value.get(account),
    reads: (account = ACCOUNT) =>
      calls.filter((call) => call.method === 'GET' && call.account === account)
        .length,
    writes: () => calls.filter((call) => call.method === 'PUT').length,
    frame: (accountId = ACCOUNT) => {
      for (const listener of listeners) {
        listener({
          type: NOTIFICATION_SETTINGS_CHANGED,
          accountId,
          payload: {},
        })
      }
    },
    reconnects,
    hold: () => {
      holding = true
    },
    release: () => {
      holding = false
      for (const resolve of held.splice(0)) resolve()
    },
    releaseOne: (index: number) => {
      const [resolve] = held.splice(index, 1)
      resolve()
    },
    heldCount: () => held.length,
    failWrites: (status: number, code: string, landed = false) => {
      failWrite = { status, code, landed }
    },
  }
}

async function shown() {
  const h = harness()
  h.store.show([ACCOUNT])
  await vi.waitFor(() =>
    expect(h.of()?.value).toEqual(settings(defaults('all'))),
  )
  return h
}

it('names a kind only when its encrypted and unencrypted halves agree', () => {
  const mixed: NotificationDefaultsDto = {
    group: { encrypted: 'all', unencrypted: 'mentions_and_keywords' },
    one_to_one: { encrypted: 'all', unencrypted: 'all' },
  }
  expect(defaultModeOf(mixed, 'group')).toBeNull()
  expect(defaultModeOf(mixed, 'one_to_one')).toBe('all')
})

it('reads each account once while it stays shown', async () => {
  const h = await shown()
  h.kept.set(OTHER, defaults('mentions_and_keywords'))
  h.store.show([ACCOUNT, OTHER])
  await vi.waitFor(() =>
    expect(h.of(OTHER)?.value).toEqual(
      settings(defaults('mentions_and_keywords')),
    ),
  )
  expect(h.of()?.value).toEqual(settings(defaults('all')))
  expect(h.reads()).toBe(1)

  h.store.show([OTHER])
  expect(h.of()).toBeUndefined()
})

it('writes both halves of one kind and leaves the other kind out', async () => {
  const h = await shown()
  await h.store.set(ACCOUNT, { kind: 'group', mode: 'mentions_and_keywords' })
  expect(h.bodies).toEqual([
    {
      defaults: {
        group: {
          encrypted: 'mentions_and_keywords',
          unencrypted: 'mentions_and_keywords',
        },
      },
    },
  ])
  expect(h.of()).toMatchObject({
    value: settings(defaults('mentions_and_keywords')),
    saving: null,
    failure: null,
  })
  // The write's own answer is enough.
  expect(h.reads()).toBe(1)
})

it('ignores a second choice while the account is saving', async () => {
  const h = await shown()
  h.hold()
  const write = h.store.set(ACCOUNT, { kind: 'group', mode: 'all' })
  expect(h.of()?.saving).toEqual({ kind: 'group', mode: 'all' })
  await h.store.set(ACCOUNT, {
    kind: 'one_to_one',
    mode: 'mentions_and_keywords',
  })
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  h.release()
  await write
  expect(h.writes()).toBe(1)
})

it("re-reads on the account's own frame and on a reconnect", async () => {
  const h = await shown()
  h.frame(OTHER)
  h.kept.set(ACCOUNT, defaults('mentions_and_keywords'))
  h.frame()
  await vi.waitFor(() =>
    expect(h.of()?.value).toEqual(settings(defaults('mentions_and_keywords'))),
  )
  expect(h.reads()).toBe(2)
  expect(h.reads(OTHER)).toBe(0)

  h.kept.set(ACCOUNT, defaults('all', 'mentions_and_keywords'))
  h.reconnects.value += 1
  await vi.waitFor(() =>
    expect(h.of()?.value).toEqual(
      settings(defaults('all', 'mentions_and_keywords')),
    ),
  )
})

it('keeps the newest read when an older one answers last', async () => {
  const h = await shown()
  h.hold()
  h.frame()
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  h.kept.set(ACCOUNT, defaults('mentions_and_keywords'))
  h.frame()
  await vi.waitFor(() => expect(h.heldCount()).toBe(2))
  h.releaseOne(1)
  await vi.waitFor(() =>
    expect(h.of()?.value).toEqual(settings(defaults('mentions_and_keywords'))),
  )
  h.release()
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(h.of()?.value).toEqual(settings(defaults('mentions_and_keywords')))
})

it('reads once more after a write that a read overtook', async () => {
  const h = await shown()
  h.hold()
  const write = h.store.set(ACCOUNT, {
    kind: 'group',
    mode: 'mentions_and_keywords',
  })
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  // The newer request, so the write's answer is dropped.
  h.frame()
  await vi.waitFor(() => expect(h.heldCount()).toBe(2))
  h.releaseOne(0)
  await write
  expect(h.of()?.saving).toBeNull()
  await vi.waitFor(() => expect(h.reads()).toBe(3))
  h.release()
  await vi.waitFor(() =>
    expect(h.of()?.value).toEqual(settings(defaults('mentions_and_keywords'))),
  )
})

it('shows a landed write at once when a read overtook it', async () => {
  const h = await shown()
  h.hold()
  const write = h.store.set(ACCOUNT, {
    kind: 'group',
    mode: 'mentions_and_keywords',
  })
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  h.reconnects.value += 1
  await vi.waitFor(() => expect(h.heldCount()).toBe(2))
  h.releaseOne(0)
  await write
  // The read that follows is still out.
  expect(h.of()).toMatchObject({
    saving: null,
    value: settings(defaults('mentions_and_keywords')),
  })
})

it("drops a hidden account's late answers after it is shown again", async () => {
  const h = await shown()
  h.hold()
  const write = h.store.set(ACCOUNT, {
    kind: 'group',
    mode: 'mentions_and_keywords',
  })
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  h.store.show([])
  h.store.show([ACCOUNT])
  expect(h.of()?.saving).toBeNull()
  await vi.waitFor(() => expect(h.heldCount()).toBe(2))
  h.releaseOne(0)
  await write
  expect(h.of()?.value).toBeNull()
  h.release()
  await vi.waitFor(() =>
    expect(h.of()?.value).toEqual(settings(defaults('mentions_and_keywords'))),
  )
})

it('keeps the error when the read back finds the old default', async () => {
  const h = await shown()
  h.failWrites(502, 'upstream')
  await h.store.set(ACCOUNT, { kind: 'group', mode: 'mentions_and_keywords' })
  await vi.waitFor(() => expect(h.reads()).toBe(2))
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(h.of()).toMatchObject({
    value: settings(defaults('all')),
    saving: null,
    failure: {
      choice: { kind: 'group', mode: 'mentions_and_keywords' },
      message: 'Could not change notification settings: upstream happened',
    },
  })

  // The next choice replaces it.
  void h.store.set(ACCOUNT, { kind: 'one_to_one', mode: 'all' })
  expect(h.of()?.failure).toBeNull()
})

it('keeps the error when the echo of a half-landed write arrives', async () => {
  const h = await shown()
  h.failWrites(502, 'upstream')
  const choice = { kind: 'group', mode: 'mentions_and_keywords' } as const
  await h.store.set(ACCOUNT, choice)
  await vi.waitFor(() => expect(h.reads()).toBe(2))

  // The first of the two halves landed, and the server says so.
  const half = {
    ...defaults('all'),
    group: { encrypted: 'mentions_and_keywords', unencrypted: 'all' },
  } as const
  h.kept.set(ACCOUNT, half)
  h.frame()
  await vi.waitFor(() => expect(h.of()?.value).toEqual(settings(half)))
  expect(h.of()?.failure?.choice).toBe(choice)

  // A reconnect proves no more than a frame does.
  h.reconnects.value += 1
  await vi.waitFor(() => expect(h.reads()).toBe(4))
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(h.of()?.failure?.choice).toBe(choice)

  // The other half landing too, late or from another app, settles it.
  h.kept.set(ACCOUNT, defaults('mentions_and_keywords'))
  h.frame()
  await vi.waitFor(() => expect(h.of()?.failure).toBeNull())
})

it('clears the error when the read back finds the write landed', async () => {
  const h = await shown()
  h.failWrites(409, 'push_rules_changed', true)
  h.hold()
  const write = h.store.set(ACCOUNT, {
    kind: 'group',
    mode: 'mentions_and_keywords',
  })
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  h.releaseOne(0)
  await write
  expect(h.of()?.failure?.message).toMatch(/changed while saving/)
  h.release()
  await vi.waitFor(() =>
    expect(h.of()?.value).toEqual(settings(defaults('mentions_and_keywords'))),
  )
  expect(h.of()?.failure).toBeNull()
})

it('tells a server without the route from an account it does not know', async () => {
  const h = harness()
  let message = 'route not found'
  server.use(
    http.get(PATH, () =>
      HttpResponse.json(
        { error: { code: 'not_found', message } },
        { status: 404 },
      ),
    ),
  )
  h.store.show([ACCOUNT])
  await vi.waitFor(() => expect(h.of()?.unsupported).toBe(true))
  expect(h.of()?.error).toBeNull()

  message = 'account not found'
  h.store.show([OTHER])
  await vi.waitFor(() => expect(h.of(OTHER)?.error).toBe('account not found'))
  expect(h.of(OTHER)?.unsupported).toBe(false)
})

it('offers a retry after a failed read', async () => {
  const h = harness()
  server.use(http.get(PATH, () => HttpResponse.error(), { once: true }))
  h.store.show([ACCOUNT])
  await vi.waitFor(() => expect(h.of()?.error).not.toBeNull(), 5000)
  h.store.retry(ACCOUNT)
  await vi.waitFor(() =>
    expect(h.of()?.value).toEqual(settings(defaults('all'))),
  )
  expect(h.of()?.error).toBeNull()
})

it('turns everything off and on without touching the defaults', async () => {
  const h = await shown()
  await h.store.set(ACCOUNT, { allDisabled: true })
  expect(h.of()?.value).toEqual(settings(defaults('all'), true))
  await h.store.set(ACCOUNT, { allDisabled: false })
  expect(h.of()?.value).toEqual(settings(defaults('all')))
  expect(h.bodies).toEqual([{ all_disabled: true }, { all_disabled: false }])
})

it('clears the error when a failed switch is found to have landed', async () => {
  const h = await shown()
  h.failWrites(504, 'timeout', true)
  await h.store.set(ACCOUNT, { allDisabled: true })
  await vi.waitFor(() =>
    expect(h.of()?.value).toEqual(settings(defaults('all'), true)),
  )
  expect(h.of()?.failure).toBeNull()
})

it('sends one keyword at a time, never the list it holds', async () => {
  const h = await shown()
  h.listed.keywords = ['added elsewhere']
  await h.store.set(ACCOUNT, { addKeyword: 'axon' })
  expect(h.of()?.value?.keywords).toEqual(['added elsewhere', 'axon'])
  await h.store.set(ACCOUNT, { removeKeywords: ['axon'] })
  expect(h.of()?.value?.keywords).toEqual(['added elsewhere'])
  expect(h.bodies).toEqual([
    { add_keyword: 'axon' },
    { remove_keyword: 'axon' },
  ])
})

it('removes several keywords in turn, and only those the account lists', async () => {
  const h = await shown()
  h.listed.keywords = ['axon', 'Deploy', 'kept']
  h.frame()
  await vi.waitFor(() => expect(h.of()?.value?.keywords).toHaveLength(3))
  await h.store.set(ACCOUNT, {
    removeKeywords: ['axon', 'elsewhere', 'Deploy'],
  })
  expect(h.of()).toMatchObject({ value: { keywords: ['kept'] }, saving: null })
  expect(h.bodies).toEqual([
    { remove_keyword: 'axon' },
    { remove_keyword: 'Deploy' },
  ])

  // Nothing here to remove, so nothing is sent.
  await h.store.set(ACCOUNT, { removeKeywords: ['elsewhere'] })
  expect(h.bodies).toHaveLength(2)
  expect(h.of()?.saving).toBeNull()
})

it('stops removing keywords once the account is no longer shown', async () => {
  const h = await shown()
  h.listed.keywords = ['a', 'b', 'c']
  h.frame()
  await vi.waitFor(() => expect(h.of()?.value?.keywords).toHaveLength(3))
  h.hold()
  const write = h.store.set(ACCOUNT, { removeKeywords: ['a', 'b', 'c'] })
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  h.store.show([])
  h.store.show([ACCOUNT])
  h.release()
  await write
  await vi.waitFor(() => expect(h.of()?.value?.keywords).toEqual(['b', 'c']))
  expect(h.bodies).toEqual([{ remove_keyword: 'a' }])
})

it('stops removing keywords at the first that fails', async () => {
  const h = await shown()
  h.listed.keywords = ['a', 'b', 'c']
  h.frame()
  await vi.waitFor(() => expect(h.of()?.value?.keywords).toHaveLength(3))
  h.hold()
  const choice = { removeKeywords: ['a', 'b', 'c'] }
  const write = h.store.set(ACCOUNT, choice)
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  // The first has been made, so this fails the second.
  h.failWrites(502, 'upstream')
  h.releaseOne(0)
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  // The first is gone from the list while the second is still out.
  expect(h.of()?.value?.keywords).toEqual(['b', 'c'])
  expect(h.of()?.saving).toBe(choice)
  h.release()
  await write
  expect(h.of()).toMatchObject({
    value: { keywords: ['b', 'c'] },
    saving: null,
    failure: { choice },
  })
  expect(h.bodies).not.toContainEqual({ remove_keyword: 'c' })
})

it.each([
  // The account may hold the keyword in another case, which matches the same.
  { choice: { addKeyword: 'AXON' }, before: [], after: ['axon'] },
  { choice: { removeKeywords: ['axon'] }, before: ['axon'], after: [] },
])(
  'tells whether a failed keyword write landed: $choice',
  async ({ choice, before, after }) => {
    const h = await shown()
    h.listed.keywords = before
    h.frame()
    await vi.waitFor(() => expect(h.of()?.value?.keywords).toEqual(before))
    h.failWrites(504, 'timeout')
    await h.store.set(ACCOUNT, choice)
    await vi.waitFor(() => expect(h.of()?.value?.keywords).toEqual(before))
    expect(h.of()?.failure?.choice).toBe(choice)

    h.listed.keywords = after
    h.frame()
    await vi.waitFor(() => expect(h.of()?.failure).toBeNull())
  },
)

it('reports a failed write that a read overtook', async () => {
  const h = await shown()
  h.failWrites(502, 'upstream')
  h.hold()
  const choice = { kind: 'group', mode: 'mentions_and_keywords' } as const
  const write = h.store.set(ACCOUNT, choice)
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  // The connection comes back while the write is still out.
  h.reconnects.value += 1
  await vi.waitFor(() => expect(h.heldCount()).toBe(2))
  h.releaseOne(1)
  await new Promise((resolve) => setTimeout(resolve, 20))
  h.release()
  await write
  await vi.waitFor(() => expect(h.reads()).toBe(3))
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(h.of()?.value).toEqual(settings(defaults('all')))
  expect(h.of()?.failure?.choice).toBe(choice)
})

it('reports no failure when the overtaking read found the write landed', async () => {
  const h = await shown()
  h.failWrites(504, 'timeout', true)
  h.hold()
  const failures: unknown[] = []
  disposers.push(
    h.store.state.subscribe((state) =>
      failures.push(state.get(ACCOUNT)?.failure ?? null),
    ),
  )
  const write = h.store.set(ACCOUNT, { allDisabled: true })
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  h.frame()
  await vi.waitFor(() => expect(h.heldCount()).toBe(2))
  h.releaseOne(1)
  await vi.waitFor(() => expect(h.of()?.value?.all_disabled).toBe(true))
  h.release()
  await write
  await vi.waitFor(() => expect(h.reads()).toBe(3))
  expect(failures.every((failure) => failure === null)).toBe(true)
})

it("does not let a write's late missing-route answer hide a newer read", async () => {
  const h = await shown()
  let answer = () => {}
  server.use(
    http.put(PATH, async () => {
      await new Promise<void>((resolve) => {
        answer = resolve
      })
      return HttpResponse.json(
        { error: { code: 'not_found', message: 'route not found' } },
        { status: 404 },
      )
    }),
  )
  const unsupported: unknown[] = []
  disposers.push(
    h.store.state.subscribe((state) =>
      unsupported.push(state.get(ACCOUNT)?.unsupported),
    ),
  )
  const write = h.store.set(ACCOUNT, { allDisabled: true })
  // The server is upgraded, and the reconnect reads the new route.
  h.reconnects.value += 1
  await vi.waitFor(() => expect(h.reads()).toBe(2))
  await new Promise((resolve) => setTimeout(resolve, 20))
  answer()
  await write
  await vi.waitFor(() => expect(h.reads()).toBe(3))
  expect(unsupported).not.toContain(true)
  expect(h.of()?.failure).not.toBeNull()
})
