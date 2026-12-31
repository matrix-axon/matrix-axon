import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/preact'
import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import { afterAll, afterEach, beforeAll, expect, it, vi } from 'vitest'
import type {
  BackupCoverage,
  EncryptionRecoveryRequest,
  EncryptionRecoveryResponse,
} from '../../../api/encryption-recovery'
import { NativeSignInCancelled, type Platform } from '../../../platform'
import {
  ServicesContext,
  type EncryptionRecoveryTarget,
} from '../../../services'
import type { RoomDto } from '../../../stores/room-list'
import { TEST_BASE_URL, testServices } from '../../../test/services'
import { EncryptionRecoveryDialog } from './EncryptionRecoveryDialog'

const target: EncryptionRecoveryTarget = {
  accountId: '77bdfd55-cf8d-44e5-b34c-3e04198ec8eb',
  userId: '@alice:example.org',
  homeserverUrl: 'https://matrix.example.org',
  mode: 'setup',
}
const flowId = '3eee54da-1677-4f09-98e1-216f9d526cca'
const flow = { flow_id: flowId }
const key = 'EsT1 t3bE JPZs Bz9H xApv jfQh PY9X gmGM bhbN Kz2L 2t9n aeKB'
const accountsUrl = `${TEST_BASE_URL}/v1/accounts`
const recoveryUrl = `${accountsUrl}/${target.accountId}/encryption/recovery`
const coverageUrl = `${accountsUrl}/${target.accountId}/backup/coverage`
const importUrl = `${accountsUrl}/${target.accountId}/backup/import`
const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  cleanup()
  server.resetHandlers()
})
afterAll(() => server.close())

const result = (data: EncryptionRecoveryResponse) => HttpResponse.json({ data })
const refusal = (status: number, code: string, message: string) =>
  HttpResponse.json({ error: { code, message } }, { status })

function openDialog(
  handle: (request: EncryptionRecoveryRequest) => Response | Promise<Response>,
  mode: EncryptionRecoveryTarget['mode'] = 'setup',
  intent: Partial<EncryptionRecoveryTarget> = {},
  platform: Partial<Platform> = {},
) {
  const base = testServices()
  const services = { ...base, platform: { ...base.platform, ...platform } }
  const requests: EncryptionRecoveryRequest[] = []
  services.encryptionRecovery.value = { ...target, mode, ...intent }
  server.use(
    // Axon servers before the backup check; its tests override this.
    http.get(coverageUrl, () => refusal(404, 'not_found', 'route not found')),
    http.get(accountsUrl, () => HttpResponse.json({ data: [] })),
    http.post(recoveryUrl, async ({ request }) => {
      const body = (await request.json()) as EncryptionRecoveryRequest
      requests.push(body)
      return handle(body)
    }),
  )
  function Host() {
    const intent = services.encryptionRecovery.value
    return intent === null ? null : <EncryptionRecoveryDialog target={intent} />
  }
  render(
    <ServicesContext.Provider value={services}>
      <Host />
    </ServicesContext.Provider>,
  )
  return { requests, services }
}

it('presents the key before account refresh and accepts a matching input event', async () => {
  const { requests, services } = openDialog(() =>
    result({ status: 'complete', recovery_key: key }),
  )
  const refresh = vi.spyOn(services.accounts, 'refresh')
  server.use(http.get(accountsUrl, () => HttpResponse.error()))
  fireEvent.click(screen.getByRole('button', { name: 'Set up', exact: true }))
  expect(await screen.findByText(key)).toBeTruthy()
  expect(screen.queryByRole('button', { name: 'Cancel' })).toBeNull()
  fireEvent.keyDown(document.activeElement!, { key: 'Escape' })
  expect(screen.getByText(key)).toBeTruthy()

  fireEvent.click(screen.getByRole('button', { name: 'Verify saved key' }))
  expect(screen.queryByText(key)).toBeNull()
  const saved = screen.getByLabelText('Saved recovery key')
  expect(saved.getAttribute('type')).toBe('password')
  const done = screen.getByRole('button', { name: 'Done' })
  fireEvent.input(saved, { target: { value: key.toLowerCase() } })
  expect((done as HTMLButtonElement).disabled).toBe(true)
  expect(screen.getByText(/does not match/)).toBeTruthy()
  fireEvent.input(saved, { target: { value: key } })
  expect((done as HTMLButtonElement).disabled).toBe(false)
  fireEvent.click(done)
  expect(screen.queryByRole('dialog')).toBeNull()
  expect(requests).toEqual([{ action: 'setup' }])
  expect(refresh).toHaveBeenCalledTimes(2)
  await Promise.all(refresh.mock.results.map((call) => call.value))
})

it.each(['prepare_reset', 'confirm_reset', 'authenticate'] as const)(
  'explains an unavailable signing identity during %s',
  async (action) => {
    openDialog((request) => {
      if (request.action === action)
        return refusal(
          409,
          'conflict',
          'the required cross-signing identity is unavailable',
        )
      if (request.action === 'prepare_reset')
        return result({ status: 'confirm_reset', ...flow })
      return result({ status: 'password', ...flow })
    }, 'reset')
    fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
    if (action !== 'prepare_reset') {
      fireEvent.click(
        await screen.findByRole('button', {
          name: 'Reset encryption recovery',
        }),
      )
    }
    if (action === 'authenticate') {
      fireEvent.input(await screen.findByLabelText('Matrix password'), {
        target: { value: 'test-password' },
      })
      fireEvent.submit(
        screen
          .getByRole('button', { name: 'Authorize with Matrix password' })
          .closest('form')!,
      )
    }
    expect((await screen.findByRole('alert')).textContent).toMatch(
      action === 'prepare_reset'
        ? /no usable signing identity to reset/
        : /may already have replaced your signing identity/,
    )
  },
)

it('offers reset review after setup finds an unusable existing identity', async () => {
  const { requests } = openDialog((request) =>
    request.action === 'setup'
      ? refusal(
          409,
          'conflict',
          'the required cross-signing identity is unavailable',
        )
      : result({ status: 'confirm_reset', ...flow }),
  )
  fireEvent.click(screen.getByRole('button', { name: 'Set up', exact: true }))
  fireEvent.click(
    await screen.findByRole('button', { name: 'Reset encryption recovery' }),
  )
  expect(requests).toEqual([{ action: 'setup' }])
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  expect(await screen.findByText(/deletes its room-key backups/)).toBeTruthy()
  expect(requests).toEqual([{ action: 'setup' }, { action: 'prepare_reset' }])
})

it('explicitly confirms reset, submits the exact Matrix password once, and consumes a refusal', async () => {
  let respond: (value: Response) => void = () => {}
  const auth = new Promise<Response>((resolve) => {
    respond = resolve
  })
  const { requests } = openDialog((request) => {
    if (request.action === 'prepare_reset')
      return result({ status: 'confirm_reset', ...flow })
    if (request.action === 'confirm_reset')
      return result({ status: 'password', ...flow })
    return auth
  }, 'reset')
  expect(screen.getByText(target.userId)).toBeTruthy()
  expect(requests).toHaveLength(0)
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  expect(await screen.findByText(/deletes its room-key backups/)).toBeTruthy()
  expect(requests).toEqual([{ action: 'prepare_reset' }])
  fireEvent.click(
    screen.getByRole('button', { name: 'Reset encryption recovery' }),
  )
  const password = await screen.findByLabelText('Matrix password')
  const submit = screen.getByRole('button', {
    name: 'Authorize with Matrix password',
  })
  fireEvent.input(password, { target: { value: ' test password ' } })
  fireEvent.submit(submit.closest('form')!)
  expect((password as HTMLInputElement).value).toBe('')
  fireEvent.submit(submit.closest('form')!)
  fireEvent.click(screen.getByRole('button', { name: 'Cancel' }))
  await waitFor(() =>
    expect(requests).toEqual([
      { action: 'prepare_reset' },
      { action: 'confirm_reset', ...flow },
      { action: 'authenticate', ...flow, password: ' test password ' },
    ]),
  )
  respond(refusal(403, 'forbidden', 'Matrix authentication failed'))
  expect((await screen.findByRole('alert')).textContent).toMatch(
    'Matrix authorization failed',
  )
  expect(screen.queryByLabelText('Matrix password')).toBeNull()
})

it('opens a separate OAuth approval page and resumes without a password', async () => {
  const url = 'https://login.example.org/approve?state=fixture'
  const { requests } = openDialog((request) =>
    request.action === 'setup'
      ? result({ status: 'oauth', approval_url: url, ...flow })
      : result({ status: 'complete', recovery_key: key }),
  )
  fireEvent.click(screen.getByRole('button', { name: 'Set up', exact: true }))
  const approval = await screen.findByRole('link', {
    name: 'Open approval page',
  })
  expect(approval.getAttribute('href')).toBe(url)
  expect(approval.getAttribute('rel')).toBe('noopener noreferrer')
  expect(approval.getAttribute('target')).toBe('_blank')
  expect(requests).toHaveLength(1)
  fireEvent.click(
    screen.getByRole('button', { name: 'Continue after approval' }),
  )
  expect(await screen.findByText(key)).toBeTruthy()
  expect(requests[1]).toEqual({ action: 'authenticate', ...flow })
})

it('names the account to approve as, and says when its approval has not arrived', async () => {
  let refuse!: (response: Response) => void
  const { requests } = openDialog((request) =>
    request.action === 'setup'
      ? result({
          status: 'oauth',
          approval_url: 'https://login.example.org/approve',
          ...flow,
        })
      : new Promise<Response>((resolve) => (refuse = resolve)),
  )
  fireEvent.click(screen.getByRole('button', { name: 'Set up', exact: true }))
  const resume = await screen.findByRole('button', {
    name: 'Continue after approval',
  })
  expect(
    screen.getByText(/approve the operation as/, { selector: 'p' }).textContent,
  ).toContain(target.userId)

  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
  try {
    fireEvent.click(resume)
    await act(async () => {
      await vi.advanceTimersByTimeAsync(7_900)
    })
    expect(screen.queryByText(/taking longer than usual/)).toBeNull()
    await act(async () => {
      await vi.advanceTimersByTimeAsync(200)
    })
  } finally {
    vi.useRealTimers()
  }
  const notice = screen.getByText(/taking longer than usual/).textContent
  expect(notice).toContain(target.userId)
  // The approval may have been right, with Axon still finishing.
  expect(notice).toContain('Axon may still be finishing')
  // The link stays usable, because a late approval still counts.
  expect(screen.getByRole('link', { name: 'Open approval page' })).toBeTruthy()

  await waitFor(() => expect(requests).toHaveLength(2))
  refuse(refusal(403, 'approval_not_received', 'fixture'))
  const alert = await screen.findByRole('alert')
  expect(alert.textContent).toMatch('nothing was changed')
  expect(alert.textContent).toContain(target.userId)
  expect(screen.queryByText(/taking longer than usual/)).toBeNull()
  expect(screen.queryByRole('link')).toBeNull()
})

it('opens the approval page again from a packaged app while Axon waits', async () => {
  const openExternal = vi.fn(() => Promise.resolve())
  const approvalUrl = 'https://login.example.org/approve'
  let finish!: (response: Response) => void
  const { requests } = openDialog(
    (request) =>
      request.action === 'setup'
        ? result({ status: 'oauth', approval_url: approvalUrl, ...flow })
        : new Promise<Response>((resolve) => (finish = resolve)),
    'setup',
    {},
    { openExternal },
  )
  fireEvent.click(screen.getByRole('button', { name: 'Set up', exact: true }))
  const open = await screen.findByRole('button', { name: 'Open approval page' })
  fireEvent.click(open)
  expect(openExternal).toHaveBeenCalledTimes(1)
  fireEvent.click(
    screen.getByRole('button', { name: 'Continue after approval' }),
  )
  await waitFor(() => expect(requests).toHaveLength(2))
  expect(screen.getByText(/^Working/)).toBeTruthy()
  fireEvent.click(open)
  expect(openExternal.mock.calls).toEqual([[approvalUrl], [approvalUrl]])
  finish(result({ status: 'complete', recovery_key: key }))
  expect(await screen.findByText(key)).toBeTruthy()
})

it('does not blame an approval while a password is checked', async () => {
  let finish!: (response: Response) => void
  const { requests } = openDialog((request) =>
    request.action === 'setup'
      ? result({ status: 'password', ...flow })
      : new Promise<Response>((resolve) => (finish = resolve)),
  )
  fireEvent.click(screen.getByRole('button', { name: 'Set up', exact: true }))
  const password = await screen.findByLabelText('Matrix password')
  fireEvent.input(password, { target: { value: 'fixture' } })
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
  try {
    fireEvent.submit(password.closest('form')!)
    await act(async () => {
      await vi.advanceTimersByTimeAsync(20_000)
    })
  } finally {
    vi.useRealTimers()
  }
  expect(screen.getByText(/^Working/)).toBeTruthy()
  expect(screen.queryByText(/taking longer than usual/)).toBeNull()
  await waitFor(() => expect(requests).toHaveLength(2))
  finish(result({ status: 'complete', recovery_key: key }))
  expect(await screen.findByText(key)).toBeTruthy()
})

it('rejects an approval URL with embedded credentials and cancels the waiting step', async () => {
  const { requests } = openDialog((request) =>
    request.action === 'setup'
      ? result({
          status: 'oauth',
          approval_url: 'https://user:secret@login.example.org/',
          ...flow,
        })
      : result({ status: 'cancelled' }),
  )
  fireEvent.click(screen.getByRole('button', { name: 'Set up', exact: true }))
  expect((await screen.findByRole('alert')).textContent).toMatch(
    'unsafe approval link',
  )
  expect(screen.queryByRole('link')).toBeNull()
  fireEvent.click(screen.getByRole('button', { name: 'Cancel' }))
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  expect(requests[1]).toEqual({ action: 'cancel', ...flow })
})

function renewal(
  services: ReturnType<typeof testServices>,
  outcome: 'handed-off' | 'signed-in',
) {
  const oauth = services.auth.oauth
  // Provider discovery and handoff are tested by the Axon sign-in suite.
  Object.defineProperty(oauth.sessionProvider, 'value', {
    value: 'google',
    configurable: true,
  })
  const discover = vi
    .spyOn(oauth, 'discoverProviders')
    .mockResolvedValue(undefined)
  Object.defineProperty(oauth.providers, 'value', {
    value: [{ provider: 'google' }],
    configurable: true,
  })
  const start = vi.spyOn(oauth, 'startSignIn').mockResolvedValue(outcome)
  return { discover, start }
}

it('starts a fresh Axon sign-in without replaying the reset', async () => {
  const { requests, services } = openDialog(
    () => refusal(403, 'recent_sign_in_required', 'recent sign-in is required'),
    'reset',
  )
  const { discover, start } = renewal(services, 'handed-off')
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  fireEvent.click(
    await screen.findByRole('button', { name: 'Sign in to Axon again' }),
  )
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  expect(discover).toHaveBeenCalledOnce()
  expect(start).toHaveBeenCalledWith('google', {
    returnTo: `/settings/accounts?resetRecovery=${target.accountId}`,
  })
  expect(requests).toEqual([{ action: 'prepare_reset' }])
})

it('keeps recovery open without an error when native sign-in is cancelled', async () => {
  let needsSignIn = true
  const { requests, services } = openDialog(
    () =>
      needsSignIn
        ? refusal(403, 'recent_sign_in_required', 'recent sign-in is required')
        : result({ status: 'confirm_reset', ...flow }),
    'reset',
  )
  const { start } = renewal(services, 'signed-in')
  start.mockRejectedValueOnce(new NativeSignInCancelled('cancelled'))
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  const signIn = await screen.findByRole('button', {
    name: 'Sign in to Axon again',
  })
  fireEvent.click(signIn)
  await waitFor(() => expect(start).toHaveBeenCalledOnce())
  await waitFor(() =>
    expect(signIn.getAttribute('aria-disabled')).toBe('false'),
  )
  expect(screen.queryByRole('alert')).toBeNull()
  expect(requests).toEqual([{ action: 'prepare_reset' }])
  needsSignIn = false
  fireEvent.click(signIn)
  expect(await screen.findByText(/deletes its room-key backups/)).toBeTruthy()
  expect(requests).toEqual([
    { action: 'prepare_reset' },
    { action: 'prepare_reset' },
  ])
})

it.each([404, 405])(
  'recognizes a missing endpoint on an older Axon server (%s)',
  async (status) => {
    openDialog(() =>
      status === 404
        ? refusal(404, 'not_found', 'route not found')
        : new HttpResponse(null, { status }),
    )
    fireEvent.click(screen.getByRole('button', { name: 'Set up', exact: true }))
    expect((await screen.findByRole('alert')).textContent).toMatch(
      'server needs an update',
    )
  },
)

it('tells a missing waiting step apart from a missing endpoint', async () => {
  openDialog((request) =>
    request.action === 'setup'
      ? result({ status: 'password', ...flow })
      : refusal(404, 'not_found', 'pending encryption recovery step not found'),
  )
  fireEvent.click(screen.getByRole('button', { name: 'Set up', exact: true }))
  const password = await screen.findByLabelText('Matrix password')
  fireEvent.input(password, { target: { value: 'test password' } })
  fireEvent.submit(password.closest('form')!)
  expect((await screen.findByRole('alert')).textContent).toMatch(/step expired/)
})

it('honors a pending conflict and does not replay an ambiguous submission', async () => {
  let attempts = 0
  const { requests } = openDialog(() =>
    ++attempts === 1
      ? HttpResponse.json(
          { error: { code: 'conflict', message: 'waiting for input' } },
          { status: 409, headers: { 'Retry-After': '1' } },
        )
      : HttpResponse.error(),
  )
  const start = screen.getByRole('button', { name: 'Set up', exact: true })
  fireEvent.click(start)
  expect((await screen.findByRole('alert')).textContent).toMatch(
    'already waiting for input',
  )
  expect(screen.getByText('Try again in 1 second.')).toBeTruthy()
  expect(start.getAttribute('aria-disabled')).toBe('true')
  fireEvent.click(start)
  expect(requests).toHaveLength(1)
  await waitFor(
    () => expect(start.getAttribute('aria-disabled')).toBe('false'),
    {
      timeout: 2000,
    },
  )
  fireEvent.click(start)
  expect((await screen.findByRole('alert')).textContent).toMatch(
    'The change may have completed',
  )
  expect(requests).toHaveLength(2)
})

it('lets Cancel discard a pending step during a busy wait', async () => {
  const { requests } = openDialog((request) => {
    if (request.action === 'prepare_reset')
      return result({ status: 'confirm_reset', ...flow })
    if (request.action === 'cancel') return result({ status: 'cancelled' })
    return HttpResponse.json(
      { error: { code: 'service_unavailable', message: 'busy' } },
      {
        status: 503,
        headers: { 'Retry-After': '5' },
      },
    )
  }, 'reset')
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  fireEvent.click(
    await screen.findByRole('button', { name: 'Reset encryption recovery' }),
  )
  expect(await screen.findByText('Try again in 5 seconds.')).toBeTruthy()
  fireEvent.keyDown(document.activeElement!, { key: 'Escape' })
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  expect(requests).toEqual([
    { action: 'prepare_reset' },
    { action: 'confirm_reset', ...flow },
    { action: 'cancel', ...flow },
  ])
})

it('keeps a stale step reserved until expiry and starts native sign-in without replaying it', async () => {
  const { requests, services } = openDialog(
    (request) =>
      request.action === 'prepare_reset'
        ? result({ status: 'confirm_reset', ...flow })
        : refusal(403, 'recent_sign_in_required', 'recent sign-in is required'),
    'reset',
  )
  const { start } = renewal(services, 'signed-in')
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  fireEvent.click(
    await screen.findByRole('button', { name: 'Reset encryption recovery' }),
  )
  const renew = await screen.findByRole('button', {
    name: 'Sign in to Axon again',
  })
  expect(renew.getAttribute('aria-disabled')).toBe('true')
  expect(screen.getByRole('timer').textContent).toMatch(/recovery step expires/)
  fireEvent.click(renew)
  expect(start).not.toHaveBeenCalled()
  expect(requests).toEqual([
    { action: 'prepare_reset' },
    { action: 'confirm_reset', ...flow },
  ])
  const clock = vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 301_000)
  try {
    await waitFor(
      () => expect(renew.getAttribute('aria-disabled')).toBe('false'),
      { timeout: 2000 },
    )
    fireEvent.click(renew)
    expect(await screen.findByText(/deletes its room-key backups/)).toBeTruthy()
    expect(start).toHaveBeenCalledOnce()
    expect(requests).toEqual([
      { action: 'prepare_reset' },
      { action: 'confirm_reset', ...flow },
      { action: 'prepare_reset' },
    ])
  } finally {
    clock.mockRestore()
  }
})

it('resumes only preparation after a first-request step-up finishes natively', async () => {
  let requestsCount = 0
  const { requests, services } = openDialog(
    () =>
      ++requestsCount === 1
        ? refusal(403, 'recent_sign_in_required', 'recent sign-in is required')
        : result({ status: 'confirm_reset', ...flow }),
    'reset',
  )
  renewal(services, 'signed-in')
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  fireEvent.click(
    await screen.findByRole('button', { name: 'Sign in to Axon again' }),
  )
  expect(await screen.findByText(/deletes its room-key backups/)).toBeTruthy()
  expect(requests).toEqual([
    { action: 'prepare_reset' },
    { action: 'prepare_reset' },
  ])
})

it('lets the user leave key display only after a separate warning if paste is unavailable', async () => {
  openDialog(() => result({ status: 'complete', recovery_key: key }))
  fireEvent.click(screen.getByRole('button', { name: 'Set up', exact: true }))
  fireEvent.click(
    await screen.findByRole('button', { name: 'Verify saved key' }),
  )
  fireEvent.click(
    screen.getByRole('button', { name: 'Close without confirming' }),
  )
  expect(
    screen.getByText(/may have to reset encryption recovery again/),
  ).toBeTruthy()
  fireEvent.click(
    screen.getByRole('button', { name: 'Keep recovery key open' }),
  )
  expect(
    (screen.getByRole('button', { name: 'Done' }) as HTMLButtonElement)
      .disabled,
  ).toBe(true)
  fireEvent.click(
    screen.getByRole('button', { name: 'Close without confirming' }),
  )
  fireEvent.click(
    screen.getByRole('button', { name: 'Leave without confirming' }),
  )
  expect(screen.queryByRole('dialog')).toBeNull()
})

const atRisk: BackupCoverage = {
  revision: 'first',
  outcome: 'keys_at_risk',
  complete: true,
  versions_complete: true,
  can_import: true,
  versions: [
    {
      version: '2',
      total: 5,
      comparison: 'decrypted',
      covered: 2,
      missing: 2,
      narrower: 1,
      unverified: 0,
      importable: true,
      rooms: [{ room_id: '!lost:example.org', missing: 2, narrower: 1 }],
    },
  ],
}
const covered: BackupCoverage = {
  ...atRisk,
  revision: 'second',
  outcome: 'covered',
  can_import: false,
  versions: [
    {
      ...atRisk.versions[0]!,
      covered: 5,
      missing: 0,
      narrower: 0,
      importable: false,
      rooms: [],
    },
  ],
}

/** Answers each backup check with the next report, repeating the last. */
function reports(...queue: BackupCoverage[]) {
  const reads = vi.fn(() =>
    HttpResponse.json({ data: queue.length > 1 ? queue.shift()! : queue[0]! }),
  )
  server.use(http.get(coverageUrl, reads))
  return reads
}

it('reports keys at risk, imports them separately, and ties the reset to the report', async () => {
  const { requests } = openDialog(
    () => result({ status: 'confirm_reset', ...flow }),
    'reset',
  )
  reports(atRisk)
  const imports = vi.fn(() =>
    HttpResponse.json({ data: { imported: 2, failed: 1, coverage: covered } }),
  )
  server.use(http.post(importUrl, imports))
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  expect(
    await screen.findByText(/hold room keys that Axon does not fully have/),
  ).toBeTruthy()
  expect(
    screen.getByText(
      /Backup 2: Axon has 2 of 5 keys, 2 missing, 1 that Axon can only use/,
    ),
  ).toBeTruthy()
  expect(screen.getByText('!lost:example.org')).toBeTruthy()
  expect(screen.getByText(/devices and exported key files/)).toBeTruthy()
  expect(imports).not.toHaveBeenCalled()

  fireEvent.click(screen.getByRole('button', { name: 'Import keys to Axon' }))
  expect(
    await screen.findByText('Imported 2 keys. Axon could not import 1.'),
  ).toBeTruthy()
  expect(screen.getByText(/Axon has every room key/)).toBeTruthy()
  expect(imports).toHaveBeenCalledOnce()
  // Neither the check nor the import starts the reset.
  expect(requests).toEqual([])

  fireEvent.click(screen.getByRole('button', { name: 'Continue to reset' }))
  expect(await screen.findByText(/deletes its room-key backups/)).toBeTruthy()
  expect(screen.getByText(/Axon has every room key/)).toBeTruthy()
  expect(requests).toEqual([
    { action: 'prepare_reset', backup_revision: 'second' },
  ])
})

it('never presents an unreadable backup as safe', async () => {
  openDialog(() => result({ status: 'cancelled' }), 'reset')
  reports({
    revision: 'first',
    outcome: 'uncertain',
    complete: false,
    versions_complete: false,
    can_import: false,
    versions: [
      {
        ...covered.versions[0]!,
        comparison: 'metadata',
      },
      {
        ...covered.versions[0]!,
        version: '1',
        comparison: 'none',
        unreadable_reason: 'too_large',
        covered: 0,
        unverified: 5,
      },
    ],
  })
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  expect(await screen.findByText(/could not fully check/)).toBeTruthy()
  expect(screen.getByText(/these counts are unconfirmed/)).toBeTruthy()
  expect(
    screen.getByText(
      /Backup 1: not checked, because there is too much backup data/,
    ),
  ).toBeTruthy()
  expect(screen.getByText(/other backup versions/)).toBeTruthy()
  expect(screen.queryByText(/has every room key/)).toBeNull()
  expect(
    screen.queryByRole('button', { name: 'Import keys to Axon' }),
  ).toBeNull()
})

it('checks again when the backups change before the reset', async () => {
  const { requests } = openDialog(
    (request) =>
      request.action === 'prepare_reset'
        ? result({ status: 'confirm_reset', ...flow })
        : refusal(409, 'backup_changed', 'the room-key backups changed'),
    'reset',
  )
  const reads = reports(covered, { ...atRisk, revision: 'third' })
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  fireEvent.click(
    await screen.findByRole('button', { name: 'Continue to reset' }),
  )
  fireEvent.click(
    await screen.findByRole('button', { name: 'Reset encryption recovery' }),
  )
  expect(
    await screen.findByText(/hold room keys that Axon does not fully have/),
  ).toBeTruthy()
  expect(screen.getByRole('alert').textContent).toMatch(
    /stopped before resetting anything/,
  )
  expect(reads).toHaveBeenCalledTimes(2)
  fireEvent.click(screen.getByRole('button', { name: 'Continue to reset' }))
  await waitFor(() =>
    expect(requests).toEqual([
      { action: 'prepare_reset', backup_revision: 'second' },
      { action: 'confirm_reset', ...flow },
      { action: 'prepare_reset', backup_revision: 'third' },
    ]),
  )
})

it('does not promise a new check that then fails', async () => {
  openDialog(() => refusal(409, 'backup_changed', 'changed'), 'reset')
  server.use(
    http.get(coverageUrl, () => HttpResponse.json({ data: covered }), {
      once: true,
    }),
    http.get(coverageUrl, () => refusal(503, 'unavailable', 'busy')),
  )
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  fireEvent.click(
    await screen.findByRole('button', { name: 'Continue to reset' }),
  )
  expect(await screen.findByText(/Axon is busy with this account/)).toBeTruthy()
  const alerts = screen.getAllByRole('alert').map((node) => node.textContent)
  expect(alerts).toHaveLength(2)
  expect(alerts[0]).toMatch(/stopped before resetting anything\.$/)
})

it('keeps the report and its revision when an import fails', async () => {
  const { requests } = openDialog(
    () => result({ status: 'confirm_reset', ...flow }),
    'reset',
  )
  const reads = reports(atRisk)
  server.use(http.post(importUrl, () => refusal(503, 'unavailable', 'busy')))
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  fireEvent.click(
    await screen.findByRole('button', { name: 'Import keys to Axon' }),
  )
  expect((await screen.findByRole('alert')).textContent).toMatch(
    /Axon is busy with this account/,
  )
  expect(screen.getByText(/keys that Axon does not fully have/)).toBeTruthy()
  expect(
    screen.queryByRole('button', { name: 'Continue without a check' }),
  ).toBeNull()

  fireEvent.click(screen.getByRole('button', { name: 'Check again' }))
  await waitFor(() => expect(reads).toHaveBeenCalledTimes(2))
  fireEvent.click(
    await screen.findByRole('button', { name: 'Import keys to Axon' }),
  )
  await screen.findByRole('alert')
  fireEvent.click(screen.getByRole('button', { name: 'Continue to reset' }))
  expect(await screen.findByText(/deletes its room-key backups/)).toBeTruthy()
  expect(screen.getByText(/keys that Axon does not fully have/)).toBeTruthy()
  expect(requests).toEqual([
    { action: 'prepare_reset', backup_revision: 'first' },
  ])
})

it('remembers a sign-in while the report is read, but not once it is old', async () => {
  openDialog(
    () => refusal(403, 'recent_sign_in_required', 'recent sign-in is required'),
    'reset',
    { resumeAfterSignIn: true },
  )
  reports(covered)
  const proceed = await screen.findByRole('button', {
    name: 'Continue to reset',
  })
  fireEvent.click(proceed)
  expect((await screen.findByRole('alert')).textContent).toMatch(
    /Sign out and sign back in/,
  )
  expect(
    screen.queryByRole('button', { name: 'Sign in to Axon again' }),
  ).toBeNull()

  const clock = vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 601_000)
  try {
    fireEvent.click(proceed)
    expect(
      await screen.findByRole('button', { name: 'Sign in to Axon again' }),
    ).toBeTruthy()
  } finally {
    clock.mockRestore()
  }
})

it('says when the check fails, and resets without one only if asked', async () => {
  const { requests } = openDialog(
    () => result({ status: 'confirm_reset', ...flow }),
    'reset',
  )
  server.use(
    http.get(coverageUrl, () => refusal(502, 'bad_gateway', 'unavailable')),
  )
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  expect((await screen.findByRole('alert')).textContent).toMatch(
    'cannot tell whether a reset would lose room keys',
  )
  expect(requests).toEqual([])
  fireEvent.click(
    screen.getByRole('button', { name: 'Continue without a check' }),
  )
  expect(await screen.findByText(/deletes its room-key backups/)).toBeTruthy()
  expect(requests).toEqual([{ action: 'prepare_reset' }])
})

it('drops a running check when the dialog closes', async () => {
  const { requests } = openDialog(
    () => result({ status: 'confirm_reset', ...flow }),
    'reset',
  )
  let aborted = false
  server.use(
    http.get(coverageUrl, async ({ request }) => {
      await new Promise<void>((resolve) =>
        request.signal.addEventListener('abort', () => resolve()),
      )
      aborted = true
      return HttpResponse.error()
    }),
  )
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  expect(await screen.findByText(/Comparing the room-key backups/)).toBeTruthy()
  fireEvent.click(screen.getByRole('button', { name: 'Cancel' }))
  await waitFor(() => expect(aborted).toBe(true))
  expect(screen.queryByRole('dialog')).toBeNull()
  expect(requests).toEqual([])
})

it('does not start a check while an unchecked reset is being prepared', async () => {
  let respond: (value: Response) => void = () => {}
  const prepared = new Promise<Response>((resolve) => {
    respond = resolve
  })
  const { requests } = openDialog(() => prepared, 'reset')
  server.use(
    http.get(coverageUrl, () => refusal(502, 'bad_gateway', 'unavailable'), {
      once: true,
    }),
  )
  const reads = vi.fn(() => HttpResponse.json({ data: covered }))
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  const again = await screen.findByRole('button', { name: 'Check again' })
  server.use(http.get(coverageUrl, reads))
  fireEvent.click(
    screen.getByRole('button', { name: 'Continue without a check' }),
  )
  await waitFor(() => expect(requests).toEqual([{ action: 'prepare_reset' }]))
  expect(again.getAttribute('aria-disabled')).toBe('true')
  fireEvent.click(again)
  respond(result({ status: 'confirm_reset', ...flow }))
  expect(await screen.findByText(/deletes its room-key backups/)).toBeTruthy()
  expect(screen.queryByText(/Axon has every room key/)).toBeNull()
  expect(reads).not.toHaveBeenCalled()
})

it('offers a reset without a check when the backups cannot be rechecked', async () => {
  const { requests } = openDialog(
    (request) =>
      request.action === 'prepare_reset' && request.backup_revision != null
        ? refusal(502, 'backup_check_failed', 'could not check')
        : result({ status: 'confirm_reset', ...flow }),
    'reset',
  )
  reports(covered)
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  fireEvent.click(
    await screen.findByRole('button', { name: 'Continue to reset' }),
  )
  expect((await screen.findByRole('alert')).textContent).toMatch(
    /could not check whether .* stopped before resetting anything/,
  )
  expect(screen.getByRole('button', { name: 'Check again' })).toBeTruthy()
  fireEvent.click(
    screen.getByRole('button', { name: 'Continue without a check' }),
  )
  expect(await screen.findByText(/deletes its room-key backups/)).toBeTruthy()
  expect(screen.queryByText(/Axon has every room key/)).toBeNull()
  expect(requests).toEqual([
    { action: 'prepare_reset', backup_revision: 'second' },
    { action: 'prepare_reset' },
  ])
})

it('names an affected room as the account being reset sees it', async () => {
  const other = '11111111-1111-4111-8111-111111111111'
  const { services } = openDialog(
    () => result({ status: 'cancelled' }),
    'reset',
  )
  const roomRow = (account_id: string, room_id: string, name: string) =>
    ({ account_id, room_id, name }) as RoomDto
  Object.defineProperty(services.rooms.rooms, 'value', {
    value: [
      roomRow(other, '!lost:example.org', 'Their title'),
      roomRow(target.accountId, '!lost:example.org', 'My title'),
      roomRow(other, '!theirs:example.org', 'Not mine'),
    ],
    configurable: true,
  })
  reports({
    ...atRisk,
    versions: [
      {
        ...atRisk.versions[0]!,
        rooms: [
          { room_id: '!lost:example.org', missing: 1, narrower: 0 },
          { room_id: '!theirs:example.org', missing: 1, narrower: 0 },
        ],
      },
    ],
  })
  fireEvent.click(screen.getByRole('button', { name: 'Review reset' }))
  expect(await screen.findByText('My title')).toBeTruthy()
  expect(screen.getByText('!theirs:example.org')).toBeTruthy()
  expect(screen.queryByText('Their title')).toBeNull()
  expect(screen.queryByText('Not mine')).toBeNull()
})
