import { describe, expect, it } from 'vitest'
import { memoryStorage } from '../test/memory-storage'
import {
  PUSH_REGISTRATION_KEY,
  createPushRegistration,
  isPushSessionRefreshRequired,
  type PushEnvironment,
  type PushProvider,
  type PushRegistrationDeps,
  type PutPushBody,
  type RefreshOutcome,
} from './registration'

const REG_ID = '6b53f7f0-0000-4000-8000-0000000000aa'

function refreshRequired(): Error & { code: string } {
  const error = new Error('the push registration was not accepted') as Error & {
    code: string
  }
  error.code = 'push_session_refresh_required'
  return error
}

async function drain(): Promise<void> {
  for (let step = 0; step < 8; step += 1) {
    await Promise.resolve()
  }
}

function pause() {
  let release!: () => void
  const gate = new Promise<void>((resolve) => {
    release = resolve
  })
  return { gate, release }
}

function harness(options?: {
  provider?: PushProvider
  token?: string
  environment?: PushEnvironment | null
  remote?: PushRegistrationDeps['remote']
}) {
  const storage = memoryStorage()
  const puts: Array<{ token: string; body: PutPushBody }> = []
  const removed: Array<{ token: string; id: string }> = []
  const retries: Array<() => void> = []
  const failures: Array<string | null> = []
  const refreshListeners: Array<() => void> = []
  let signOutHook: (token: string | null) => void | Promise<void> = () => {}
  let abandonPushCleanup = () => {}
  let access: ReturnType<PushRegistrationDeps['accessToken']> = 'access-1'
  let accessReads = 0
  let signedIn = true
  let enabled = true
  let permissionGranted = true
  let disclosure: PutPushBody['disclosure'] = 'activity'
  let badge = true
  let refreshOutcome: RefreshOutcome = 'refreshed'
  let refreshCount = 0
  let putFailures = 0
  let removeError: Error | null = null
  let putGate: Promise<void> | undefined
  let removeGate: Promise<void> | undefined
  let finishedSignOuts = 0

  const remote =
    options && 'remote' in options
      ? options.remote!
      : {
          provider: options?.provider ?? 'apns',
          deviceToken: () =>
            Promise.resolve({
              token: options?.token ?? 'device-token',
              environment:
                options?.environment === undefined
                  ? 'sandbox'
                  : options.environment,
            }),
        }

  const deps: PushRegistrationDeps = {
    remote,
    signedIn: () => signedIn,
    enabled: () => enabled,
    permissionGranted: () => permissionGranted,
    disclosure: () => disclosure,
    badge: () => badge,
    refreshSession: () => {
      refreshCount += 1
      if (refreshOutcome === 'refreshed') {
        access = `access-${refreshCount + 1}`
      }
      return Promise.resolve(refreshOutcome)
    },
    onAccessTokenRefreshed: (listener) => {
      refreshListeners.push(listener)
      return () => {}
    },
    accessToken: () => {
      accessReads += 1
      return access
    },
    onBeforeSignOut: (hook, abandon) => {
      signOutHook = hook
      abandonPushCleanup = abandon
      return () => {}
    },
    finishSignOut: () => {
      finishedSignOuts += 1
      signedIn = false
    },
    put: async (token, body) => {
      puts.push({ token, body })
      await putGate
      if (putFailures > 0) {
        putFailures -= 1
        throw refreshRequired()
      }
      return { id: REG_ID }
    },
    remove: async (token, id) => {
      removed.push({ token, id })
      await removeGate
      if (removeError !== null) {
        throw removeError
      }
    },
    storage,
    scheduleRetry: (run) => {
      retries.push(run)
      return () => {
        const index = retries.indexOf(run)
        if (index >= 0) retries.splice(index, 1)
      }
    },
    onRemoteFailure: (message) => {
      failures.push(message)
    },
  }

  return {
    registration: createPushRegistration(deps),
    storage,
    puts,
    removed,
    retries,
    failures,
    refreshCount: () => refreshCount,
    setRefreshOutcome: (value: RefreshOutcome) => {
      refreshOutcome = value
    },
    accessReads: () => accessReads,
    setAccess: (value: typeof access) => {
      access = value
    },
    setSignedIn: (value: boolean) => {
      signedIn = value
    },
    setEnabled: (value: boolean) => {
      enabled = value
    },
    setPermission: (value: boolean) => {
      permissionGranted = value
    },
    setDisclosure: (value: PutPushBody['disclosure']) => {
      disclosure = value
    },
    setBadge: (value: boolean) => {
      badge = value
    },
    failPuts: (count: number) => {
      putFailures = count
    },
    holdPut: (gate: Promise<void>) => {
      putGate = gate
    },
    holdRemove: (gate: Promise<void>) => {
      removeGate = gate
    },
    failRemove: () => {
      removeError = new Error('offline')
    },
    succeedRemove: () => {
      removeError = null
    },
    emitRefresh: () => {
      for (const listener of refreshListeners) {
        listener()
      }
    },
    signOut: (token: string | null) => signOutHook(token),
    abandonPushCleanup: () => abandonPushCleanup(),
    finishedSignOuts: () => finishedSignOuts,
    enabled: () => enabled,
  }
}

describe('isPushSessionRefreshRequired', () => {
  it('recognizes the registration error code', () => {
    expect(isPushSessionRefreshRequired(refreshRequired())).toBe(true)
    expect(
      isPushSessionRefreshRequired({
        error: { code: 'push_session_refresh_required', message: 'refresh' },
      }),
    ).toBe(true)
    expect(isPushSessionRefreshRequired(new Error('no'))).toBe(false)
  })
})

describe('createPushRegistration', () => {
  it('registers with the current access token and does not refresh first', async () => {
    const push = harness()
    await push.registration.reconcile()
    expect(push.refreshCount()).toBe(0)
    expect(push.puts).toEqual([
      {
        token: 'access-1',
        body: {
          provider: 'apns',
          token: 'device-token',
          disclosure: 'activity',
          badge: true,
          environment: 'sandbox',
        },
      },
    ])
    expect(JSON.parse(push.storage.getItem(PUSH_REGISTRATION_KEY)!)).toEqual({
      id: REG_ID,
    })
    expect(push.failures.at(-1)).toBeNull()
  })

  it('registers a non-expiring credential without waiting for a new access token', async () => {
    const push = harness()
    push.setRefreshOutcome('unsupported')
    push.setAccess('pasted-token')
    await push.registration.reconcile()
    expect(push.refreshCount()).toBe(0)
    expect(push.puts).toEqual([
      {
        token: 'pasted-token',
        body: {
          provider: 'apns',
          token: 'device-token',
          disclosure: 'activity',
          badge: true,
          environment: 'sandbox',
        },
      },
    ])
  })

  it('does not PUT again when the refresh the server asked for fails', async () => {
    const push = harness()
    push.failPuts(1)
    push.setRefreshOutcome('failed')
    await push.registration.reconcile()
    expect(push.puts).toHaveLength(1)
    expect(push.puts[0]?.token).toBe('access-1')
    expect(push.refreshCount()).toBe(1)
    expect(push.storage.getItem(PUSH_REGISTRATION_KEY)).toBeNull()
    expect(push.failures.at(-1)).toMatch(/refresh the sign-in/)
  })

  it('refreshes when the server asks, then PUTs with the newer token', async () => {
    const push = harness()
    push.failPuts(1)
    await push.registration.reconcile()
    expect(push.refreshCount()).toBe(1)
    expect(push.puts.map((put) => put.token)).toEqual(['access-1', 'access-2'])
    expect(JSON.parse(push.storage.getItem(PUSH_REGISTRATION_KEY)!)).toEqual({
      id: REG_ID,
    })
  })

  it('stops when the server asks for a refresh a second time', async () => {
    const push = harness()
    push.failPuts(2)
    await push.registration.reconcile()
    expect(push.refreshCount()).toBe(1)
    expect(push.puts).toHaveLength(2)
    expect(push.storage.getItem(PUSH_REGISTRATION_KEY)).toBeNull()
    expect(push.failures.at(-1)).toMatch(/could not register/)
  })

  it('omits environment for FCM', async () => {
    const push = harness({
      provider: 'fcm',
      token: 'fcm-token',
      environment: null,
    })
    await push.registration.reconcile()
    const body = push.puts[0]?.body
    expect(body?.provider).toBe('fcm')
    expect(body?.token).toBe('fcm-token')
    expect(body !== undefined && 'environment' in body).toBe(false)
  })

  it('does not PUT a token with surrounding whitespace', async () => {
    const push = harness({ token: ' device-token ' })
    await push.registration.reconcile()
    expect(push.puts).toEqual([])
    expect(push.failures.at(-1)).toMatch(/usable push token/)
  })

  it('does not PUT an APNs token with no environment', async () => {
    const push = harness({ environment: null })
    await push.registration.reconcile()
    expect(push.puts).toEqual([])
    expect(push.failures.at(-1)).toMatch(/sandbox or production/)
  })

  it('does nothing when this platform has no remote push', async () => {
    const push = harness({ remote: null })
    await push.registration.reconcile()
    expect(push.refreshCount()).toBe(0)
    expect(push.puts).toEqual([])
    expect(push.removed).toEqual([])
  })

  it('deletes the stored registration when notifications are turned off', async () => {
    const push = harness()
    await push.registration.reconcile()
    push.setEnabled(false)
    await push.registration.reconcile()
    expect(push.removed).toEqual([{ token: 'access-1', id: REG_ID }])
    expect(push.storage.getItem(PUSH_REGISTRATION_KEY)).toBeNull()
    expect(push.enabled()).toBe(false)
  })

  it('keeps the local opt-out when DELETE fails and does not store the bearer', async () => {
    const push = harness()
    await push.registration.reconcile()
    push.failRemove()
    push.setEnabled(false)
    await push.registration.reconcile()
    expect(push.enabled()).toBe(false)
    const stored = push.storage.getItem(PUSH_REGISTRATION_KEY)
    expect(JSON.parse(stored!)).toEqual({ id: REG_ID, pendingDelete: true })
    expect(stored).not.toContain('access-')
    expect(push.retries).toHaveLength(1)
  })

  it('deletes with the peeked sign-out token before the session can be dropped', async () => {
    const push = harness()
    await push.registration.reconcile()
    const done = push.signOut('peeked-token')
    await done
    expect(push.removed).toEqual([{ token: 'peeked-token', id: REG_ID }])
    expect(push.storage.getItem(PUSH_REGISTRATION_KEY)).toBeNull()
    expect(push.finishedSignOuts()).toBe(0)
  })

  it('reports cleanup failure for a PUT that finishes during sign-out', async () => {
    const push = harness()
    const put = pause()
    push.holdPut(put.gate)
    const registering = push.registration.reconcile()
    await drain()
    expect(push.puts).toHaveLength(1)

    push.failRemove()
    const signingOut = push.signOut('peeked-token')
    put.release()
    await registering
    await expect(signingOut).rejects.toThrow(/still present/)
    expect(push.removed).toEqual([{ token: 'peeked-token', id: REG_ID }])
    expect(JSON.parse(push.storage.getItem(PUSH_REGISTRATION_KEY)!)).toEqual({
      id: REG_ID,
      pendingDelete: true,
      signOut: true,
    })
  })

  it('keeps a failed sign-out delete and finishes it on the next launch', async () => {
    const push = harness()
    await push.registration.reconcile()
    push.failRemove()
    await expect(push.signOut('peeked-token')).rejects.toThrow(/still present/)
    const stored = push.storage.getItem(PUSH_REGISTRATION_KEY)!
    expect(stored).not.toContain('peeked-token')
    expect(JSON.parse(stored)).toEqual({
      id: REG_ID,
      pendingDelete: true,
      signOut: true,
    })
    expect(push.retries).toHaveLength(1)
    push.succeedRemove()
    await push.registration.reconcile()
    expect(push.removed.at(-1)).toEqual({ token: 'access-1', id: REG_ID })
    expect(push.storage.getItem(PUSH_REGISTRATION_KEY)).toBeNull()
    expect(push.finishedSignOuts()).toBe(1)
    expect(push.puts).toHaveLength(1)
  })

  it('discards a pending sign-out delete before registering a new session', async () => {
    const push = harness()
    await push.registration.reconcile()
    push.failRemove()
    await expect(push.signOut('peeked-token')).rejects.toThrow(/still present/)
    const queuedRetry = push.retries[0]!

    push.abandonPushCleanup()
    expect(push.storage.getItem(PUSH_REGISTRATION_KEY)).toBeNull()
    expect(push.retries).toHaveLength(0)
    push.setAccess('next-session')
    push.succeedRemove()
    await push.registration.reconcile()
    // The server can return the same registration ID again. An old callback
    // that already fired must leave the new row and session alone.
    queuedRetry()
    await drain()
    expect(push.removed).toEqual([{ token: 'peeked-token', id: REG_ID }])
    expect(push.finishedSignOuts()).toBe(0)
    expect(push.puts.at(-1)?.token).toBe('next-session')
    expect(JSON.parse(push.storage.getItem(PUSH_REGISTRATION_KEY)!)).toEqual({
      id: REG_ID,
    })
  })

  it('ignores the outcome of a retry already on the wire when cleanup is abandoned', async () => {
    const push = harness()
    await push.registration.reconcile()
    push.failRemove()
    await expect(push.signOut('peeked-token')).rejects.toThrow(/still present/)

    const deletion = pause()
    push.holdRemove(deletion.gate)
    push.retries.shift()!()
    await drain()
    expect(push.removed).toHaveLength(2)

    push.abandonPushCleanup()
    push.setSignedIn(false)
    deletion.release()
    await push.registration.reconcile()
    expect(push.storage.getItem(PUSH_REGISTRATION_KEY)).toBeNull()
    expect(push.retries).toHaveLength(0)
    expect(push.finishedSignOuts()).toBe(0)
  })

  it.each([null, 'old-session'])(
    'ignores a bearer lookup that resolves to %s after abandoning cleanup',
    async (lateToken) => {
      const push = harness()
      await push.registration.reconcile()
      push.failRemove()
      await expect(push.signOut('peeked-token')).rejects.toThrow(
        /still present/,
      )

      const bearer = pause()
      push.setAccess(bearer.gate.then(() => lateToken))
      const readsBefore = push.accessReads()
      const reconciling = push.registration.reconcile()
      await drain()
      expect(push.accessReads()).toBe(readsBefore + 1)

      push.abandonPushCleanup()
      push.setSignedIn(false)
      bearer.release()
      await reconciling
      expect(push.storage.getItem(PUSH_REGISTRATION_KEY)).toBeNull()
      expect(push.retries).toHaveLength(0)

      push.setAccess('next-session')
      push.setSignedIn(true)
      push.succeedRemove()
      await push.registration.reconcile()
      expect(push.removed).toEqual([{ token: 'peeked-token', id: REG_ID }])
      expect(push.finishedSignOuts()).toBe(0)
      expect(push.puts.at(-1)?.token).toBe('next-session')
    },
  )

  it('still deletes when a token refresh arrives after notifications are turned off', async () => {
    const push = harness()
    await push.registration.reconcile()
    push.setEnabled(false)
    const pending = push.registration.reconcile()
    push.emitRefresh()
    await pending
    expect(push.removed).toEqual([{ token: 'access-1', id: REG_ID }])
    expect(push.storage.getItem(PUSH_REGISTRATION_KEY)).toBeNull()
    expect(push.puts).toHaveLength(1)
  })

  it('re-PUTs a disclosure change without refreshing first', async () => {
    const push = harness()
    await push.registration.reconcile()
    expect(push.refreshCount()).toBe(0)
    push.setDisclosure('preview')
    await push.registration.reconcile()
    expect(push.refreshCount()).toBe(0)
    expect(push.puts[1]?.body.disclosure).toBe('preview')
    expect(push.puts[1]?.body.environment).toBe('sandbox')
  })

  it('re-PUTs a badge change without refreshing first', async () => {
    const push = harness()
    await push.registration.reconcile()
    push.setBadge(false)
    await push.registration.reconcile()
    expect(push.refreshCount()).toBe(0)
    expect(push.puts.map((put) => put.body.badge)).toEqual([true, false])
    push.setBadge(true)
    await push.registration.reconcile()
    expect(push.puts.map((put) => put.body.badge)).toEqual([true, false, true])
  })

  // ADR 0129: the server stores an omitted `badge` as false, so any PUT that
  // dropped it would silently turn the badge off. Walk every path that PUTs.
  it.each([
    ['apns', 'sandbox'],
    ['fcm', null],
  ] as const)(
    'sends the current badge on every %s registration path',
    async (provider, environment) => {
      const push = harness({ provider, environment })
      push.setBadge(false)
      // First launch, with the server asking for one refresh first.
      push.failPuts(1)
      await push.registration.reconcile()
      // A token refresh this module did not request.
      push.emitRefresh()
      await drain()
      // A disclosure change.
      push.setDisclosure('preview')
      await push.registration.reconcile()
      // Notifications off, then on again.
      push.setEnabled(false)
      await push.registration.reconcile()
      push.setEnabled(true)
      await push.registration.reconcile()
      expect(push.puts).toHaveLength(5)
      for (const put of push.puts) {
        expect(put.body).toHaveProperty('badge', false)
      }
    },
  )

  it('re-PUTs after a refresh it did not request, without calling refresh again', async () => {
    const push = harness()
    await push.registration.reconcile()
    const before = push.refreshCount()
    push.emitRefresh()
    await drain()
    expect(push.refreshCount()).toBe(before)
    expect(push.puts).toHaveLength(2)
  })
})
