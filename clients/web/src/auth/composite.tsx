import { batch, computed, signal, type ReadonlySignal } from '@preact/signals'
import { useId } from 'preact/hooks'
import type {
  AppAuthProvider,
  AuthProvider,
  OAuthCallbackResult,
} from './provider'
import {
  createOAuthAuthProvider,
  SESSION_KEY,
  type OAuthAuthOptions,
  type OAuthAuthProvider,
} from './oauth'
import { createAuthPersistence, type AuthPersistence } from './persistence'
import {
  createTokenPasteProvider,
  type TokenPasteProvider,
} from './token-paste'

type SignOutHook = {
  run: (token: string | null) => void | Promise<void>
  abandonPushCleanup?: () => void
}

export interface CompositeAuthProvider extends AppAuthProvider {
  sessionId: ReadonlySignal<string>
  outboxReader: ReadonlySignal<string | null>
  ownsOutboxReader(reader: string): boolean
  oauth: OAuthAuthProvider
  tokenPaste: TokenPasteProvider
  /**
   * Refresh the OAuth session even when its access token is still fresh.
   * A pasted or management token has no refresh grant and answers
   * `'unsupported'`.
   */
  refreshNow(): Promise<'refreshed' | 'unsupported' | 'failed'>
  /** The bearer currently held, before {@link clearToken} drops it. */
  peekToken(): string | null
  /** The current session's last attempt was blocked only by push cleanup. */
  canSignOutAnyway: ReadonlySignal<boolean>
  /** Local mode requires a failed push cleanup attempt for this session. */
  clearToken(mode?: 'normal' | 'local'): void | Promise<boolean>
  /**
   * Runs before the session is cleared. The argument is {@link peekToken}.
   * Only the remote push hook may supply an abandonment callback. On local
   * sign-out it runs after credential removal, before observers see sign-out.
   */
  onBeforeSignOut(
    hook: SignOutHook['run'],
    abandonPushCleanup?: SignOutHook['abandonPushCleanup'],
  ): () => void
  /** Runs after every sign-out barrier settles if the session was retained. */
  onSignOutAborted(hook: () => void | Promise<void>): () => void
  /**
   * Internal session-drop primitive after all barriers succeed. Application
   * integrations, including deferred push deletion, must use `clearToken`.
   */
  finishSignOut(): void
  /** See {@link OAuthAuthProvider.onAccessTokenRefreshed}. */
  onAccessTokenRefreshed(listener: () => void): () => void
}

export function createCompositeAuthProvider(
  options: OAuthAuthOptions,
): CompositeAuthProvider {
  const persistence =
    options.persistence ??
    createAuthPersistence({
      persistentStorage: options.storage,
      sessionStorage: options.sessionStorage,
      rememberMeDefault: options.rememberMeDefault,
    })
  const oauth = createOAuthAuthProvider({ ...options, persistence })
  const tokenPaste = createTokenPasteProvider(persistence)
  const signOutHooks = new Set<SignOutHook>()
  const abortHooks = new Set<() => void | Promise<void>>()
  const pushCleanupFailedFor = signal<string | null>(null)
  let signingOut: Promise<boolean> | null = null

  function active(): AuthProvider {
    return oauth.signedIn.value ? oauth : tokenPaste
  }

  const provider: CompositeAuthProvider = {
    sessionId: computed(() =>
      oauth.signedIn.value
        ? `oauth:${oauth.sessionId.value}`
        : `token:${tokenPaste.sessionId.value}`,
    ),
    outboxReader: computed(() =>
      oauth.signedIn.value
        ? oauth.outboxReader.value
        : tokenPaste.outboxReader.value,
    ),
    ownsOutboxReader(reader) {
      // Read the shared storage so a credential from another tab takes
      // precedence even before that tab's storage event is delivered.
      return persistence.read(SESSION_KEY) !== null
        ? oauth.ownsOutboxReader(reader)
        : tokenPaste.ownsOutboxReader(reader)
    },
    oauth,
    tokenPaste,
    getToken: () => active().getToken(),
    onAuthFailure() {
      active().onAuthFailure()
    },
    canSignOutAnyway: computed(
      () =>
        provider.signedIn.value &&
        pushCleanupFailedFor.value === provider.sessionId.value,
    ),
    clearToken(mode = 'normal') {
      if (signingOut !== null) return signingOut
      const local = mode === 'local'
      if (local && !provider.canSignOutAnyway.peek()) {
        return Promise.resolve(false)
      }
      pushCleanupFailedFor.value = null
      const token = provider.peekToken()
      const identity = provider.sessionId.peek()
      const hooks = [...signOutHooks]
      if (hooks.length === 0 && !local) {
        provider.finishSignOut()
        return
      }
      const running = local
        ? hooks.filter((hook) => hook.abandonPushCleanup === undefined)
        : hooks
      // A failed barrier must not restore authority while another barrier is
      // still revoking it. Concurrent attempts share this completion too.
      signingOut = Promise.allSettled(
        running.map(async (hook) => hook.run(token)),
      )
        .then(async (results) => {
          const failed = running.filter(
            (_, index) => results[index]?.status === 'rejected',
          )
          if (failed.length === 0 && provider.sessionId.peek() === identity) {
            try {
              batch(() => {
                provider.finishSignOut()
                if (local) {
                  for (const hook of hooks) hook.abandonPushCleanup?.()
                }
              })
              return true
            } catch {
              // A local deletion failed. Keep the server and allow a retry.
            }
          }
          await Promise.allSettled([...abortHooks].map(async (hook) => hook()))
          if (
            failed.length > 0 &&
            failed.every((hook) => hook.abandonPushCleanup !== undefined) &&
            provider.sessionId.peek() === identity
          ) {
            pushCleanupFailedFor.value = identity
          }
          return false
        })
        .finally(() => {
          signingOut = null
        })
      return signingOut
    },
    finishSignOut() {
      // Publish one signed-out state, never the hidden pasted credential
      // between clearing the preferred OAuth session and its fallback.
      batch(() => {
        oauth.clearToken()
        tokenPaste.clearToken()
      })
    },
    refreshNow() {
      if (!oauth.signedIn.value) {
        return Promise.resolve('unsupported')
      }
      return oauth.refreshNow()
    },
    peekToken() {
      if (oauth.signedIn.value) {
        return oauth.peekToken()
      }
      const pasted = tokenPaste.getToken()
      return typeof pasted === 'string' ? pasted : null
    },
    onBeforeSignOut(run, abandonPushCleanup) {
      const hook = { run, abandonPushCleanup }
      signOutHooks.add(hook)
      return () => {
        signOutHooks.delete(hook)
      }
    },
    onSignOutAborted(hook) {
      abortHooks.add(hook)
      return () => {
        abortHooks.delete(hook)
      }
    },
    onAccessTokenRefreshed(listener) {
      return oauth.onAccessTokenRefreshed(listener)
    },
    signedIn: computed(() => oauth.signedIn.value || tokenPaste.signedIn.value),
    completeOAuthRedirect(url: URL): Promise<OAuthCallbackResult> {
      return oauth.completeRedirect(url)
    },
    LoginBootstrap: () => (
      <div class="signin-options">
        <RememberMe persistence={persistence} />
        <oauth.LoginBootstrap />
        {oauth.providers.value.length > 0 && (
          <div class="signin-divider" aria-hidden="true">
            or
          </div>
        )}
        <tokenPaste.LoginBootstrap />
      </div>
    ),
  }
  return provider
}

function RememberMe({ persistence }: { persistence: AuthPersistence }) {
  const id = useId()
  return (
    <label class="remember-me" for={id}>
      <input
        id={id}
        type="checkbox"
        checked={persistence.rememberMe.value}
        onInput={(event) => {
          persistence.rememberMe.value = event.currentTarget.checked
        }}
      />
      Remember me
    </label>
  )
}
