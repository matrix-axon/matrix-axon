import {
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
  EncryptionRecoveryRequest,
  EncryptionRecoveryResponse,
} from '../../../api/encryption-recovery'
import { NativeSignInCancelled } from '../../../platform'
import {
  ServicesContext,
  type EncryptionRecoveryTarget,
} from '../../../services'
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
) {
  const services = testServices()
  const requests: EncryptionRecoveryRequest[] = []
  services.encryptionRecovery.value = { ...target, mode }
  server.use(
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
