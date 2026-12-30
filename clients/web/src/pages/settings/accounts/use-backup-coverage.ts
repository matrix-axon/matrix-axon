import { useCallback, useEffect, useRef, useState } from 'preact/hooks'
import {
  apiErrorMessage,
  isMissingRoute,
  type ApiClient,
} from '../../../api/client'
import {
  BACKUP_COVERAGE_PATH,
  BACKUP_IMPORT_PATH,
  type BackupCoverage,
  type BackupImport,
} from '../../../api/encryption-recovery'

export type BackupCheck =
  | { status: 'idle' | 'checking' | 'importing' }
  | {
      status: 'ready'
      coverage: BackupCoverage
      /** Set when this report followed an import. */
      result: Pick<BackupImport, 'imported' | 'failed'> | null
      /** Why the import from this report gave no result. The report stands. */
      importProblem: string | null
    }
  | { status: 'failed'; message: string }

const IDLE: BackupCheck = { status: 'idle' }

function failure(status: number, error: unknown, importing: boolean): string {
  if (status === 503)
    return 'Axon is busy with this account or another backup check. Try again shortly.'
  if (apiErrorMessage(error) === 'account is not active')
    return 'Sign in to this Matrix account before checking its backups.'
  return importing
    ? 'Axon could not confirm the import. Check the backups again to see which keys it has.'
    : 'Axon could not check the backups, so it cannot tell whether a reset would lose room keys.'
}

/**
 * The read-only backup check and the separate import offered before a reset
 * (ADR 0152). Unmounting drops the request; the server finishes an import it
 * has started.
 */
export function useBackupCoverage(api: ApiClient, accountId: string) {
  const [check, setCheck] = useState<BackupCheck>(IDLE)
  const request = useRef<AbortController | null>(null)
  useEffect(() => () => request.current?.abort(), [])

  const begin = useCallback((status: 'checking' | 'importing') => {
    request.current?.abort()
    const controller = new AbortController()
    request.current = controller
    setCheck({ status })
    return controller.signal
  }, [])

  /** Resolves `false` if this Axon server has no backup check. */
  const run = useCallback(async (): Promise<boolean> => {
    const signal = begin('checking')
    let next: BackupCheck
    try {
      const { data, error, response } = await api.GET(BACKUP_COVERAGE_PATH, {
        params: { path: { account_id: accountId } },
        cache: 'no-store',
        signal,
      })
      if (data !== undefined) {
        next = {
          status: 'ready',
          coverage: data.data,
          result: null,
          importProblem: null,
        }
      } else if (
        response.status === 405 ||
        isMissingRoute(response.status, error)
      ) {
        if (!signal.aborted) setCheck(IDLE)
        return signal.aborted
      } else {
        next = {
          status: 'failed',
          message: failure(response.status, error, false),
        }
      }
    } catch {
      next = { status: 'failed', message: failure(0, undefined, false) }
    }
    if (!signal.aborted) setCheck(next)
    return true
  }, [accountId, api, begin])

  /** Import what `coverage` found at risk. A failure keeps that report. */
  const importKeys = useCallback(
    async (coverage: BackupCoverage) => {
      const signal = begin('importing')
      const failed = (importProblem: string): BackupCheck => ({
        status: 'ready',
        coverage,
        result: null,
        importProblem,
      })
      let next: BackupCheck
      try {
        const { data, error, response } = await api.POST(BACKUP_IMPORT_PATH, {
          params: { path: { account_id: accountId } },
          cache: 'no-store',
          signal,
        })
        next =
          data !== undefined
            ? {
                status: 'ready',
                coverage: data.data.coverage,
                result: data.data,
                importProblem: null,
              }
            : failed(failure(response.status, error, true))
      } catch {
        next = failed(failure(0, undefined, true))
      }
      if (!signal.aborted) setCheck(next)
    },
    [accountId, api, begin],
  )

  const clear = useCallback(() => {
    request.current?.abort()
    setCheck(IDLE)
  }, [])

  /** Replace the report with a reason it can no longer be relied on. */
  const fail = useCallback((message: string) => {
    request.current?.abort()
    setCheck({ status: 'failed', message })
  }, [])

  return { check, run, importKeys, clear, fail }
}
