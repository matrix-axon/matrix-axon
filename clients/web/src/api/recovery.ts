import { perfMark } from '../perf'
import { isTransientStatus, type ApiClient } from './client'

/** The view or session that owns a bounded series of recovery GETs. */
export interface Recovery {
  reason: 'resume' | 'reconnect' | 'notification'
  signal: AbortSignal
}

const RETRY_DELAYS_MS = [350, 1200, 3000]

function waitForRetry(signal: AbortSignal, ms: number): Promise<void> {
  return new Promise((resolve) => {
    function finish() {
      clearTimeout(timer)
      signal.removeEventListener('abort', finish)
      resolve()
    }
    const timer = setTimeout(finish, ms)
    signal.addEventListener('abort', finish, { once: true })
  })
}

/**
 * Only retry idempotent reads during recovery. Each attempt gets a fresh API
 * deadline. Keep ordinary pagination and initial loads on their original
 * promise so scroll anchoring sees the same microtask ordering.
 */
export function recoveryRead<T extends { response: Response }>(
  recovery: Recovery | undefined,
  scope: 'rooms' | 'room' | 'thread' | 'event',
  read: () => Promise<T>,
): Promise<T> {
  if (!recovery) return read()
  const { signal, reason } = recovery
  return attempt()

  async function attempt(): Promise<T> {
    for (let i = 0; ; i++) {
      if (signal.aborted) throw signal.reason
      const delay = RETRY_DELAYS_MS[i]
      let status: number | null = null
      try {
        const result = await read()
        status = result.response.status
        if (delay === undefined || !isTransientStatus(status)) return result
      } catch (error) {
        if (delay === undefined) throw error
      } finally {
        perfMark('live:recovery', {
          reason,
          scope,
          attempt: i + 1,
          status,
          cancelled: signal.aborted,
        })
      }
      if (!signal.aborted) await waitForRetry(signal, delay)
    }
  }
}

/** A room and its thread resolve the same tap. Share one retry budget. */
export interface NotificationRecovery extends Recovery {
  reason: 'notification'
  target?: {
    accountId: string
    eventId: string
    result: ReturnType<typeof fetchTarget>
  }
}

function fetchTarget(
  api: ApiClient,
  accountId: string,
  eventId: string,
  recovery?: Recovery,
) {
  return recoveryRead(recovery, 'event', () =>
    api.GET('/v1/accounts/{account_id}/events/{event_id}', {
      signal: recovery?.signal,
      params: { path: { account_id: accountId, event_id: eventId } },
    }),
  )
}

export function lookupTarget(
  api: ApiClient,
  accountId: string,
  eventId: string,
  recovery?: NotificationRecovery,
) {
  const target = recovery?.target
  if (target?.accountId === accountId && target.eventId === eventId)
    return target.result
  const result = fetchTarget(api, accountId, eventId, recovery)
  // A thread discovered by this lookup mounts after the promise settles.
  // The shell releases the lookup with the tap on navigation or a new tap.
  if (recovery) recovery.target = { accountId, eventId, result }
  return result
}
