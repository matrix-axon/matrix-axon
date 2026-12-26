import {
  computed,
  signal,
  type ReadonlySignal,
  type Signal,
} from '@preact/signals'
import { apiErrorMessage, type ApiClient } from '../api/client'
import type { components } from '../api/schema'
import { UNVERIFIED_BACKUP_ENABLE_MESSAGE, type BackupAction } from '../backup'

export type AccountDto = components['schemas']['AccountDto']

/** ADR 0030 sync-readiness, now generated directly onto `AccountDto`. */
export type SyncState = AccountDto['sync_state']
export type Account = AccountDto

export function hasActiveAccount(accounts: readonly Account[]): boolean {
  return accounts.some((account) => account.state === 'active')
}

/**
 * Whether the homeserver ended this account's session and Axon signed it out
 * (ADR 0154). An ordinary logout has no `session_rejected_at`, and neither does
 * an older server.
 */
export function sessionEnded(account: Account): boolean {
  return (
    account.state === 'deactivated' &&
    typeof account.session_rejected_at === 'string'
  )
}

/**
 * Whether the shell is in first run: the account list has loaded, without an
 * error, and holds no active account. While this holds, the shell keeps the
 * user on the Accounts page (ADR 0148 § 4). A list still loading is not first
 * run, so a reload with an active account never flashes the first-run layout.
 */
export function awaitingFirstAccount(
  store: Pick<AccountsStore, 'loading' | 'error' | 'accounts'>,
): boolean {
  return (
    !store.loading.value &&
    store.error.value === null &&
    !hasActiveAccount(store.accounts.value)
  )
}

/**
 * Outcome of a recover call. `verified` is the cross-signing state the server
 * re-derives and returns on success (ADR 0026); it is orthogonal to megolm
 * backup (ADR 0098). `backupAction` is what this recover did about backup —
 * absent when the call failed (the reason is on the store's `error` signal)
 * or when an older server omitted the sibling field.
 */
export interface RecoverResult {
  ok: boolean
  verified?: boolean | null
  backupAction?: BackupAction
}

export interface LoginResult {
  ok: boolean
  recover?: RecoverResult
}

export interface EnableBackupResult {
  ok: boolean
  backupAction?: BackupAction
}

/** One in-flight lifecycle action, so the UI can disable just that control. */
export type PendingAction =
  | { kind: 'login' }
  | {
      kind: 'logout' | 'recover' | 'enable-backup' | 'delete'
      accountId: string
    }

export interface AccountsStore {
  accounts: ReadonlySignal<Account[]>
  /** True until the first load settles (success or failure). */
  loading: ReadonlySignal<boolean>
  /** Human-readable failure of the last operation, or null. */
  error: Signal<string | null>
  pending: ReadonlySignal<PendingAction | null>

  /** Fetch the account list; used at mount and after every mutation. */
  refresh(): Promise<void>
  /** POST /v1/accounts/login — add or reactivate an account. */
  login(req: {
    username: string
    password: string
    homeserver_url?: string
    recovery_key?: string
  }): Promise<LoginResult>
  /** POST /v1/accounts/{id}/logout — deactivate. */
  logout(accountId: string): Promise<boolean>
  /** POST /v1/accounts/{id}/recover — import keys with a 4S recovery key. */
  recover(accountId: string, recoveryKey: string): Promise<RecoverResult>
  /**
   * POST /v1/accounts/{id}/backup/enable — originate, export-resume, or kick
   * megolm backup. Empty `recoveryKey` omits the field (kick-upload only).
   * Unverified accounts are refused before the key is sent.
   */
  enableBackup(
    accountId: string,
    recoveryKey?: string,
  ): Promise<EnableBackupResult>
  /** DELETE /v1/accounts/{id} — permanent removal. */
  remove(accountId: string): Promise<boolean>
}

/**
 * Account lifecycle state over the API client (ADR 0046, M-W3).
 *
 * Mutations follow one pattern: run, surface the error envelope's message on
 * failure, refresh the list on success — the server's response is the truth,
 * not an optimistic local edit. `error` is a plain writable signal so the UI
 * can also dismiss it.
 */
export function createAccountsStore(
  api: ApiClient,
  onDeactivate?: (accountId: string) => Promise<void>,
): AccountsStore {
  const accounts = signal<Account[]>([])
  const loading = signal(true)
  const error = signal<string | null>(null)
  const pending = signal<PendingAction | null>(null)

  let inFlight: Promise<void> | null = null
  let queued: Promise<void> | null = null

  function refresh(): Promise<void> {
    if (queued !== null) return queued
    if (inFlight === null) return startRefresh()
    // A refresh requested during a read must see data from after that read
    // started, e.g. when a mutation or WebSocket invalidation races it.
    queued = inFlight.then(() => {
      queued = null
      return startRefresh()
    })
    return queued
  }

  function startRefresh(): Promise<void> {
    inFlight = fetchAccounts().finally(() => {
      inFlight = null
    })
    return inFlight
  }

  async function fetchAccounts(): Promise<void> {
    try {
      const { data, error: apiError } = await api.GET('/v1/accounts')
      if (apiError !== undefined) {
        error.value = apiErrorMessage(apiError)
        return
      }
      accounts.value = data.data
      error.value = null
    } catch (cause) {
      error.value = cause instanceof Error ? cause.message : String(cause)
    } finally {
      loading.value = false
    }
  }

  /** Shared mutation wrapper: pending flag, error surfacing, refresh. */
  async function run(
    action: PendingAction,
    call: () => Promise<{ error?: unknown; response: Response }>,
  ): Promise<boolean> {
    if (pending.value !== null) {
      return false
    }
    pending.value = action
    try {
      const { error: apiError } = await call()
      if (apiError !== undefined) {
        error.value = apiErrorMessage(apiError)
        return false
      }
      error.value = null
      let cleanupPending = false
      if (action.kind === 'logout' || action.kind === 'delete') {
        try {
          await onDeactivate?.(action.accountId)
        } catch {
          cleanupPending = true
        }
      }
      await refresh()
      if (cleanupPending)
        error.value =
          'The account change succeeded. Local share cleanup is pending; reopen Pending shares to retry.'
      return true
    } catch (cause) {
      error.value = cause instanceof Error ? cause.message : String(cause)
      return false
    } finally {
      pending.value = null
    }
  }

  return {
    accounts: computed(() => accounts.value),
    loading: computed(() => loading.value),
    error,
    pending: computed(() => pending.value),
    refresh,

    login: async (req) => {
      if (pending.value !== null) {
        return { ok: false }
      }
      pending.value = { kind: 'login' }
      let shouldRefresh = false
      let operationError: string | null = null
      let recover: RecoverResult | undefined
      try {
        const { data, error: apiError } = await api.POST('/v1/accounts/login', {
          body: {
            username: req.username,
            password: req.password,
            homeserver_url: req.homeserver_url ?? null,
          },
        })
        if (apiError !== undefined) {
          error.value = apiErrorMessage(apiError)
          return { ok: false }
        }

        shouldRefresh = true
        const recoveryKey = req.recovery_key?.trim() ?? ''
        if (recoveryKey !== '') {
          const { data: recoverData, error: recoverError } = await api.POST(
            '/v1/accounts/{account_id}/recover',
            {
              params: { path: { account_id: data.data.account_id } },
              body: { recovery_key: recoveryKey },
            },
          )
          if (recoverError !== undefined) {
            operationError = apiErrorMessage(recoverError)
          } else {
            recover = {
              ok: true,
              verified: recoverData.data.verified,
              backupAction: recoverData.data.backup_action,
            }
          }
        }

        error.value = null
        return operationError === null ? { ok: true, recover } : { ok: false }
      } catch (cause) {
        operationError = cause instanceof Error ? cause.message : String(cause)
        return { ok: false }
      } finally {
        if (shouldRefresh) {
          await refresh()
        }
        if (operationError !== null) {
          error.value = operationError
        }
        pending.value = null
      }
    },

    logout: (accountId) =>
      run({ kind: 'logout', accountId }, () =>
        api.POST('/v1/accounts/{account_id}/logout', {
          params: { path: { account_id: accountId } },
        }),
      ),

    // Not routed through `run()` (unlike logout/delete): recover is the one
    // mutation whose success payload the UI reads — the re-derived `verified`
    // flag — so it owns its request to return that, while keeping the shared
    // shape (pending flag, error surfacing, refresh-on-success). The key is
    // trimmed here so a pasted trailing newline is not a spurious 400.
    recover: async (accountId, recoveryKey) => {
      if (pending.value !== null) {
        return { ok: false }
      }
      pending.value = { kind: 'recover', accountId }
      try {
        const { data, error: apiError } = await api.POST(
          '/v1/accounts/{account_id}/recover',
          {
            params: { path: { account_id: accountId } },
            body: { recovery_key: recoveryKey.trim() },
          },
        )
        if (apiError !== undefined) {
          error.value = apiErrorMessage(apiError)
          return { ok: false }
        }
        error.value = null
        await refresh()
        return {
          ok: true,
          verified: data.data.verified,
          backupAction: data.data.backup_action,
        }
      } catch (cause) {
        error.value = cause instanceof Error ? cause.message : String(cause)
        return { ok: false }
      } finally {
        pending.value = null
      }
    },

    enableBackup: async (accountId, recoveryKey) => {
      if (pending.value !== null) {
        return { ok: false }
      }
      const account = accounts.value.find((row) => row.account_id === accountId)
      if (account !== undefined && account.verified !== true) {
        error.value = UNVERIFIED_BACKUP_ENABLE_MESSAGE
        return { ok: false }
      }
      pending.value = { kind: 'enable-backup', accountId }
      const trimmed = recoveryKey?.trim() ?? ''
      try {
        const { data, error: apiError } = await api.POST(
          '/v1/accounts/{account_id}/backup/enable',
          {
            params: { path: { account_id: accountId } },
            body: trimmed === '' ? {} : { recovery_key: trimmed },
          },
        )
        if (apiError !== undefined) {
          error.value = apiErrorMessage(apiError)
          return { ok: false }
        }
        error.value = null
        await refresh()
        return { ok: true, backupAction: data.data.backup_action }
      } catch (cause) {
        error.value = cause instanceof Error ? cause.message : String(cause)
        return { ok: false }
      } finally {
        pending.value = null
      }
    },

    remove: (accountId) =>
      run({ kind: 'delete', accountId }, () =>
        api.DELETE('/v1/accounts/{account_id}', {
          params: { path: { account_id: accountId } },
        }),
      ),
  }
}
