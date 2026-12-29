/**
 * Register and delete one device's remote-push row (ADR 0113, issue 605).
 *
 * The device token is read from the OS on every PUT and is never written to
 * storage. The access token is never written either: a sign-out retry keeps
 * the peeked bearer in memory only. A failed delete keeps the session
 * available for retries until the user confirms local sign-out.
 */

export const PUSH_REGISTRATION_KEY = 'axon.push.registration'

export const DELETE_ATTEMPTS = 3

export const PUSH_DISCLOSURES = [
  'activity',
  'sender_and_room',
  'preview',
] as const

export type PushDisclosure = (typeof PUSH_DISCLOSURES)[number]

export type PushProvider = 'apns' | 'fcm'

export type PushEnvironment = 'sandbox' | 'production'

export type RefreshOutcome = 'refreshed' | 'unsupported' | 'failed'

export interface PutPushBody {
  provider: PushProvider
  token: string
  disclosure: PushDisclosure
  /**
   * Required on every PUT (ADR 0129). The server stores an omitted field as
   * false, so a re-registration that dropped it would turn the badge off.
   */
  badge: boolean
  environment?: PushEnvironment
}

export interface StoredPushRegistration {
  id: string
  pendingDelete?: boolean
  /**
   * The delete was started by sign-out. The owning session is still the only
   * caller that can remove the row, so this stays until that delete succeeds
   * and the session is then dropped.
   */
  signOut?: boolean
}

export interface PushRegistrationDeps {
  remote: {
    provider: PushProvider
    deviceToken(): Promise<{
      token: string
      environment: PushEnvironment | null
    }>
  } | null
  signedIn: () => boolean
  enabled: () => boolean
  permissionGranted: () => boolean
  disclosure: () => PushDisclosure
  /** Whether APNs sends should carry the unread total as the icon badge. */
  badge: () => boolean
  refreshSession: () => Promise<RefreshOutcome>
  onAccessTokenRefreshed: (listener: () => void) => () => void
  accessToken: () => string | null | Promise<string | null>
  onBeforeSignOut: (
    hook: (token: string | null) => void | Promise<void>,
    abandonPushCleanup: () => void,
  ) => () => void
  /**
   * Request completion after a deferred sign-out delete. The app may recheck
   * other barriers and must surface a refused completion. This callback must
   * not wait on this module's queue, which may contain those repeated hooks.
   */
  finishSignOut: () => void
  put: (accessToken: string, body: PutPushBody) => Promise<{ id: string }>
  remove: (accessToken: string, id: string) => Promise<void>
  storage: Storage
  scheduleRetry: (run: () => void) => () => void
  onRemoteFailure: (message: string | null) => void
}

const REFRESH_FAILED =
  'Axon could not refresh the sign-in before registering this device.'
const REGISTER_FAILED = 'Axon could not register this device for push.'
const TOKEN_UNUSABLE = 'This device did not provide a usable push token.'
const ENVIRONMENT_MISSING =
  'This build did not report a sandbox or production push environment.'
const DELETE_FAILED = 'Axon could not remove this device registration.'

/**
 * `push_session_refresh_required` is a 400 that writes no row.
 * The registration module does not import the API client; it recognizes the
 * code on the thrown value.
 */
export function isPushSessionRefreshRequired(error: unknown): boolean {
  if (typeof error !== 'object' || error === null) {
    return false
  }
  const record = error as { code?: unknown; error?: { code?: unknown } }
  if (record.code === 'push_session_refresh_required') {
    return true
  }
  return record.error?.code === 'push_session_refresh_required'
}

export function createPushRegistration(deps: PushRegistrationDeps): {
  reconcile: () => Promise<void>
  dispose: () => void
} {
  let generation = 0
  let retiring = false
  let deleteEpoch = 0
  const retryTimers = new Set<() => void>()
  let chain: Promise<void> = Promise.resolve()

  const enqueue = (task: () => Promise<void>): Promise<void> => {
    const run = chain.then(task, task)
    chain = run.then(
      () => undefined,
      () => undefined,
    )
    return run
  }

  const stopRefresh = deps.onAccessTokenRefreshed(() => {
    // Check before bumping generation. A refresh that arrives after a
    // disable has been queued, but before that task runs, must not cancel
    // the DELETE. The listener's own register would then no-op.
    if (!wanted()) {
      return
    }
    const current = ++generation
    void enqueue(() => register(current))
  })

  const stopSignOut = deps.onBeforeSignOut(
    (token) => {
      // The in-flight PUT has to finish before this DELETE, and this promise
      // has to finish before the session is dropped.
      retiring = true
      const current = ++generation
      return enqueue(() => signOutRegistration(current, token))
    },
    () => {
      // Retire the old marker and any retries before another sign-in can use
      // this storage slot. A bearer lookup or DELETE may still be in flight.
      deps.storage.removeItem(PUSH_REGISTRATION_KEY)
      generation += 1
      cancelDeletes()
      retiring = false
      deps.onRemoteFailure(null)
    },
  )

  function cancelDeletes(): void {
    deleteEpoch += 1
    for (const cancel of retryTimers) cancel()
    retryTimers.clear()
  }

  function wanted(): boolean {
    return (
      !retiring &&
      deps.remote !== null &&
      deps.signedIn() &&
      deps.enabled() &&
      deps.permissionGranted()
    )
  }

  async function register(current: number): Promise<void> {
    if (!wanted() || deps.remote === null) {
      return
    }
    const posted = await postRegistration(current)
    if (posted !== 'refresh' || current !== generation) {
      return
    }
    // The 400 wrote nothing. One more refresh, then one more PUT. A second
    // copy of the same code stops below.
    const outcome = await refreshOutcome()
    if (current !== generation) {
      return
    }
    if (outcome === 'failed') {
      deps.onRemoteFailure(REFRESH_FAILED)
      return
    }
    const again = await postRegistration(current)
    if (again === 'refresh' && current === generation) {
      deps.onRemoteFailure(REGISTER_FAILED)
    }
  }

  async function refreshOutcome(): Promise<RefreshOutcome> {
    try {
      return await deps.refreshSession()
    } catch {
      return 'failed'
    }
  }

  async function postRegistration(
    current: number,
  ): Promise<'ok' | 'refresh' | 'stop'> {
    if (!wanted() || deps.remote === null || current !== generation) {
      return 'stop'
    }
    const accessToken = await bearer()
    if (current !== generation) {
      return 'stop'
    }
    if (accessToken === null) {
      deps.onRemoteFailure(REGISTER_FAILED)
      return 'stop'
    }
    let device: { token: string; environment: PushEnvironment | null }
    try {
      device = await deps.remote.deviceToken()
    } catch {
      if (current === generation) {
        deps.onRemoteFailure(REGISTER_FAILED)
      }
      return 'stop'
    }
    if (current !== generation) {
      return 'stop'
    }
    if (!usableDeviceToken(device.token)) {
      deps.onRemoteFailure(TOKEN_UNUSABLE)
      return 'stop'
    }
    const environment = pushEnvironment(device.environment)
    if (deps.remote.provider === 'apns' && environment === null) {
      deps.onRemoteFailure(ENVIRONMENT_MISSING)
      return 'stop'
    }
    const body: PutPushBody = {
      provider: deps.remote.provider,
      token: device.token,
      disclosure: deps.disclosure(),
      badge: deps.badge(),
    }
    if (deps.remote.provider === 'apns' && environment !== null) {
      body.environment = environment
    }
    try {
      const result = await deps.put(accessToken, body)
      if (current !== generation) {
        if (retiring) {
          // The queued sign-out will remove this registration. Keeping the
          // ID lets it report failure if that DELETE cannot be confirmed.
          writeStored(deps.storage, { id: result.id })
        } else if (!wanted()) {
          await deps.remove(accessToken, result.id).catch(() => undefined)
        }
        return 'stop'
      }
      writeStored(deps.storage, { id: result.id })
      deps.onRemoteFailure(null)
      return 'ok'
    } catch (error) {
      if (current === generation && isPushSessionRefreshRequired(error)) {
        return 'refresh'
      }
      if (current === generation) {
        deps.onRemoteFailure(REGISTER_FAILED)
      }
      return 'stop'
    }
  }

  async function signOutRegistration(
    current: number,
    token: string | null,
  ): Promise<void> {
    const stored = readStored(deps.storage)
    if (stored === null) {
      return
    }
    writeStored(deps.storage, {
      id: stored.id,
      pendingDelete: true,
      signOut: true,
    })
    const removed = await removeRegistration({
      generation: current,
      epoch: deleteEpoch,
      id: stored.id,
      token,
      attemptsLeft: DELETE_ATTEMPTS,
      capturedToken: token,
      signOut: true,
      completeSignOut: false,
    })
    if (!removed) {
      throw new Error('the push registration is still present')
    }
  }

  async function removeRegistration(options: {
    generation: number
    epoch: number
    id: string
    token: string | null
    attemptsLeft: number
    capturedToken: string | null
    signOut: boolean
    completeSignOut: boolean
  }): Promise<boolean> {
    const { epoch, token } = options
    if (epoch !== deleteEpoch) return false
    if (token === null || token === '') {
      failDelete(options)
      return false
    }
    try {
      await deps.remove(token, options.id)
    } catch {
      if (epoch === deleteEpoch) failDelete(options)
      return false
    }
    if (epoch !== deleteEpoch) return false
    const stored = readStored(deps.storage)
    const finish = options.completeSignOut && stored?.signOut === true
    if (stored?.id === options.id) {
      deps.storage.removeItem(PUSH_REGISTRATION_KEY)
    }
    if (finish) {
      retiring = false
      deps.finishSignOut()
    }
    if (options.generation === generation) {
      deps.onRemoteFailure(null)
    }
    return true
  }

  function failDelete(options: {
    generation: number
    id: string
    attemptsLeft: number
    capturedToken: string | null
    signOut: boolean
  }): void {
    const signOut =
      options.signOut || readStored(deps.storage)?.signOut === true
    writeStored(
      deps.storage,
      signOut
        ? { id: options.id, pendingDelete: true, signOut: true }
        : { id: options.id, pendingDelete: true },
    )
    if (options.attemptsLeft <= 1) {
      if (options.generation === generation) {
        deps.onRemoteFailure(DELETE_FAILED)
      }
      return
    }
    const captured = options.capturedToken
    const epoch = deleteEpoch
    const cancel = deps.scheduleRetry(() => {
      retryTimers.delete(cancel)
      void enqueue(async () => {
        if (epoch !== deleteEpoch) return
        const stored = readStored(deps.storage)
        if (stored?.id !== options.id || stored.pendingDelete !== true) {
          return
        }
        // The captured bearer is the session that owns the row. A later
        // sign-in cannot delete it, so do not drop the retry when one starts.
        const token = captured ?? (await bearer())
        if (token === null || epoch !== deleteEpoch) {
          return
        }
        await removeRegistration({
          generation: options.generation,
          epoch,
          id: options.id,
          token,
          attemptsLeft: options.attemptsLeft - 1,
          capturedToken: captured,
          signOut: stored.signOut === true,
          completeSignOut: stored.signOut === true,
        })
      })
    })
    retryTimers.add(cancel)
  }

  async function bearer(): Promise<string | null> {
    const token = await deps.accessToken()
    return typeof token === 'string' && token !== '' ? token : null
  }

  function reconcile(): Promise<void> {
    const current = ++generation
    const epoch = deleteEpoch
    return enqueue(async () => {
      if (deps.remote === null || epoch !== deleteEpoch) {
        return
      }
      if (!deps.signedIn()) {
        retiring = false
        return
      }
      const pending = readStored(deps.storage)
      if (pending?.pendingDelete === true) {
        const token = await bearer()
        if (current !== generation) {
          return
        }
        await removeRegistration({
          generation: current,
          epoch,
          id: pending.id,
          token,
          attemptsLeft: DELETE_ATTEMPTS,
          capturedToken: null,
          signOut: pending.signOut === true,
          completeSignOut: pending.signOut === true,
        })
        if (readStored(deps.storage)?.pendingDelete === true) {
          return
        }
        if (pending.signOut === true) {
          return
        }
      }
      if (!deps.signedIn()) {
        return
      }
      if (!deps.enabled() || !deps.permissionGranted()) {
        const stored = readStored(deps.storage)
        if (stored === null) {
          if (current === generation) {
            deps.onRemoteFailure(null)
          }
          return
        }
        const token = await bearer()
        if (current !== generation) {
          return
        }
        await removeRegistration({
          generation: current,
          epoch,
          id: stored.id,
          token,
          attemptsLeft: DELETE_ATTEMPTS,
          capturedToken: null,
          signOut: false,
          completeSignOut: false,
        })
        return
      }
      await register(current)
    })
  }

  return {
    reconcile,
    dispose() {
      generation += 1
      cancelDeletes()
      stopRefresh()
      stopSignOut()
    },
  }
}

function usableDeviceToken(token: string): boolean {
  if (token === '' || token !== token.trim() || token.length > 4096) {
    return false
  }
  for (let index = 0; index < token.length; index += 1) {
    const code = token.charCodeAt(index)
    if (code <= 0x1f || code === 0x7f) {
      return false
    }
  }
  return true
}

function pushEnvironment(value: string | null): PushEnvironment | null {
  return value === 'sandbox' || value === 'production' ? value : null
}

export function readStored(storage: Storage): StoredPushRegistration | null {
  let raw: string | null
  try {
    raw = storage.getItem(PUSH_REGISTRATION_KEY)
  } catch {
    return null
  }
  if (raw === null) {
    return null
  }
  try {
    const parsed = JSON.parse(raw) as unknown
    if (
      typeof parsed !== 'object' ||
      parsed === null ||
      Array.isArray(parsed)
    ) {
      return null
    }
    const id = (parsed as { id?: unknown }).id
    if (typeof id !== 'string' || id === '') {
      return null
    }
    const pending = (parsed as { pendingDelete?: unknown }).pendingDelete
    const signOut = (parsed as { signOut?: unknown }).signOut === true
    if (pending === true) {
      return signOut
        ? { id, pendingDelete: true, signOut: true }
        : { id, pendingDelete: true }
    }
    return { id }
  } catch {
    return null
  }
}

function writeStored(storage: Storage, value: StoredPushRegistration): void {
  try {
    storage.setItem(PUSH_REGISTRATION_KEY, JSON.stringify(value))
  } catch {
    // A full store must not throw out of the registration attempt.
  }
}
