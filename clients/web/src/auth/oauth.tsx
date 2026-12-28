import { randomId } from '../random-id'
import { batch, computed, signal, type ReadonlySignal } from '@preact/signals'
import { useEffect, useRef, useState } from 'preact/hooks'
import {
  browserPlatform,
  NativeSignInCancelled,
  type Platform,
} from '../platform'
import { apiUrl as buildApiUrl } from '../server-url'
import {
  createAuthPersistence,
  type AuthPersistence,
  type AuthStorageMode,
} from './persistence'
import type { AuthProvider, OAuthCallbackResult } from './provider'
import {
  appSessionStorage,
  appUrl,
  navigate as navigateInApp,
} from '../app-base'

export const SESSION_KEY = 'axon.oauth.session'
export const PENDING_KEY = 'axon.oauth.pending'
const REFRESH_SKEW_MS = 60_000
const DEFAULT_CLIENT_ID = 'axon-web'

/**
 * Least time between two refreshes provoked by a `401`. `getToken` already
 * refreshes ahead of expiry, so a `401` means something unexpected; if the
 * server were to answer `401` to everything while still honoring refreshes,
 * this bounds the retry rate to something harmless.
 */
const AUTH_FAILURE_REFRESH_COOLDOWN_MS = 5_000

/**
 * How long the `/v1/oauth/token` exchange may run before it is abandoned.
 *
 * Without a bound this call is the one place a dead network wedges the whole
 * client, and it does so permanently. `refreshInFlight` is cleared in a
 * `finally`, which never runs while the fetch never settles — so a single
 * refresh issued onto a path that has gone away (an iPhone mid-handover, a
 * blackholed link) leaves that promise parked forever, and *every* later
 * `getToken()` hands the same never-settling promise to its caller. The
 * network coming back does not undo it; nothing short of a reload does.
 *
 * Short, because this is a small POST to a token endpoint rather than a
 * transfer, and deliberately well under the API client's own deadline
 * (`API_REQUEST_TIMEOUT_MS`) so a refresh that cannot complete fails *inside*
 * the request that provoked it, leaving that request its own budget to fail
 * cleanly rather than being cut off mid-flight by the outer bound.
 *
 * Abandoning a refresh is a transport failure, never a verdict: the `catch` in
 * `redeem` turns any thrown fetch error into `OAuthTransportError`, so the
 * refresh token survives. That is load-bearing — see `OAuthTransportError`.
 */
const TOKEN_ENDPOINT_TIMEOUT_MS = 10_000

/**
 * The server answered and refused the grant — it is bad, expired, or revoked.
 * The only error that may end a session.
 */
export class OAuthRejectedError extends Error {
  readonly name = 'OAuthRejectedError'
}

/**
 * We never got a verdict: the request failed, or the server failed to serve it.
 * Says nothing about the credentials, so it must never discard them.
 *
 * This distinction is the whole point. Collapsing it — treating any thrown
 * error as a dead session — meant a deploy could sign every client out: the
 * restart drops the live socket, the reconnect calls `getToken`, a token stale
 * for longer than the hour it lives triggers a refresh, and that refresh lands
 * on the same process that is still restarting. A 30-day refresh token was then
 * thrown away over a connection refused.
 */
export class OAuthTransportError extends Error {
  readonly name = 'OAuthTransportError'
}

/**
 * The one OAuth error code that means *this refresh token is no good* (RFC 6749
 * §5.2: bad, expired, revoked, or issued to another client).
 *
 * Classification is by error code and not by status class, because 4xx is far
 * too broad to mean "credential refused". `/v1/oauth/token` sits behind the
 * OAuth rate limiter (`crates/axon-api/src/oauth/rate_limit.rs`, 30/min per IP),
 * and a deploy is exactly when that trips: every tab's socket drops at once and
 * every reconnect asks for a token. Reading that 429 as a refusal would discard
 * a valid 30-day refresh token — the same deploy-time sign-out this whole split
 * exists to prevent, reintroduced through a narrower door.
 */
const GRANT_REJECTED = 'invalid_grant'

/**
 * The server will not make a credential change for a session this old (ADR
 * 0109): the bearer is an OAuth access token whose interactive sign-in was more
 * than ten minutes ago. Not a verdict on the credentials — the session is fine
 * for everything else — so, like `OAuthTransportError`, it never ends one. The
 * remedy is to sign in again and repeat the request.
 */
export class OAuthStepUpRequiredError extends Error {
  readonly name = 'OAuthStepUpRequiredError'
}

const STEP_UP_REQUIRED = 'recent_sign_in_required'

/** The code from Axon's own error envelope (`{error: {code, message}}`). */
function envelopeErrorCode(body: unknown): string | null {
  if (typeof body !== 'object' || body === null) {
    return null
  }
  const { error } = body as { error?: unknown }
  if (typeof error !== 'object' || error === null) {
    return null
  }
  const { code } = error as { code?: unknown }
  return typeof code === 'string' ? code : null
}

/** The OAuth error code from a token-endpoint error body, if it has one. */
function oauthErrorCode(body: unknown): string | null {
  if (typeof body !== 'object' || body === null) {
    return null
  }
  const { error } = body as { error?: unknown }
  return typeof error === 'string' ? error : null
}

/**
 * A human-readable message from a token-endpoint error body. Handles both
 * shapes this endpoint can produce: the OAuth one (`{error, error_description}`)
 * from the handler, and Axon's own envelope (`{error: {code, message}}`) from a
 * layer in front of it, such as the rate limiter. Falling through to
 * `String(error)` on the latter is what previously rendered `[object Object]`.
 */
function tokenErrorMessage(body: unknown, status: number): string {
  if (typeof body === 'object' && body !== null) {
    const record = body as Record<string, unknown>
    if (typeof record.error_description === 'string') {
      return record.error_description
    }
    if (typeof record.error === 'string') {
      return record.error
    }
    const nested = record.error
    if (typeof nested === 'object' && nested !== null) {
      const message = (nested as Record<string, unknown>).message
      if (typeof message === 'string') {
        return message
      }
    }
  }
  return `OAuth token exchange failed (HTTP ${status})`
}

export interface OAuthProviderConfig {
  provider: string
  label: string
  /**
   * Signed in through the platform's own SDK rather than a browser redirect.
   * Only Apple, only where `Platform.appleSignIn` exists, and only when the
   * server advertises it (`GET /v1/oauth/providers?flow=native`).
   */
  native?: boolean
}

/**
 * How `startSignIn` ended. `handed-off`: the flow continues in the browser and
 * comes back as a redirect or deep link. `signed-in`: a native flow finished
 * in place and the session is already live.
 */
export type SignInOutcome = 'handed-off' | 'signed-in'

interface OAuthSession {
  accessToken: string
  refreshToken: string
  expiresAt: number
  provider: string
  readerId?: string
}

interface PendingOAuth {
  state: string
  codeVerifier: string
  provider: string
  redirectUri: string
  createdAt: number
  storageMode: AuthStorageMode
  /** Where the app goes once the callback is redeemed. Defaults to `/`. */
  returnTo?: string
}

interface TokenSuccessBody {
  access_token: string
  token_type: string
  expires_in: number
  refresh_token: string
}

export interface OAuthAuthProvider extends AuthProvider {
  sessionId: ReadonlySignal<string>
  outboxReader: ReadonlySignal<string | null>
  ownsOutboxReader(reader: string): boolean
  signedIn: ReadonlySignal<boolean>
  /**
   * The sign-in buttons to offer. Reactive because the authoritative list
   * comes from the *server* and therefore arrives after construction — see
   * `discoverProviders`.
   */
  providers: ReadonlySignal<readonly OAuthProviderConfig[]>
  /**
   * Ask the server which providers it has enabled, replacing the built-in
   * list. Idempotent and safe to call repeatedly: concurrent calls share one
   * request, and an answer is asked for only once.
   *
   * An attempt that *could not* answer is not an answer, and is not kept — the
   * next call tries again. See the body for why that distinction matters more
   * to a packaged build than to a browser one.
   */
  discoverProviders(): Promise<void>
  clearToken(): void
  /**
   * Refresh even when the access token is still inside its skew.
   *
   * Push registration calls this only after the server answers
   * `push_session_refresh_required`. `'refreshed'` means a new access-token
   * string came back. `'failed'` means there is no session, or the refresh
   * did not yield a different token. This does not notify
   * {@link onAccessTokenRefreshed}; the caller registers with the token it
   * just received.
   */
  refreshNow(): Promise<'refreshed' | 'failed'>
  /**
   * The current access token without refreshing it. Sign-out reads this
   * before the session is cleared so a registration DELETE can still present
   * it. Not for ordinary requests.
   */
  peekToken(): string | null
  /**
   * Fires after a refresh that this registration did not itself request
   * (`getToken` and a 401). Not after the initial sign-in, and not after
   * {@link refreshNow}.
   */
  onAccessTokenRefreshed(listener: () => void): () => void
  /**
   * Whether completing a sign-in happens somewhere other than this app.
   *
   * `false` in a browser, where `startSignIn` navigates the page and simply
   * never returns. `true` in a shell, where it hands a URL to the user's real
   * browser and comes straight back — so the caller is still on screen, still
   * responsible for what it shows, and must not present the hand-off as
   * something it is waiting on.
   */
  signInLeavesTheApp: boolean
  /**
   * Rejects with `NativeSignInCancelled` when a native sheet was dismissed.
   */
  startSignIn(
    provider: string,
    options?: {
      /**
       * The in-app path to land on once a browser sign-in comes back, for a
       * sign-in started from inside the app (ADR 0109 step-up) rather than
       * from the signed-out screen. Ignored by a native flow, which never
       * leaves.
       */
      returnTo?: string
    },
  ): Promise<SignInOutcome>
  completeRedirect(url: URL): Promise<OAuthCallbackResult>
  /**
   * Whether this platform can link an Apple ID to the signed-in owner in place
   * (`bindApple`): it has a native Apple sheet and the server offers native
   * Apple. Settles once `discoverProviders` has had an answer.
   */
  canBindApple: ReadonlySignal<boolean>
  /**
   * The provider the current OAuth session came from, or `null` when there is
   * none (signed out, or signed in with a pasted token). `'apple'` proves the
   * Apple ID is linked: the server issues an Apple session for linked Apple
   * IDs only. Any other value says nothing either way; the management API's
   * identity list (ADR 0109) is what answers that, where it is served.
   */
  sessionProvider: ReadonlySignal<string | null>
  /**
   * When an interactive sign-in last completed in this page's lifetime
   * (`Date.now()`), or `null` if none has. A refresh is not one. This is how a
   * credential change that was refused with `recent_sign_in_required` learns
   * that the sign-in it asked for has happened, including one that finished in
   * another application and came back as a deep link.
   */
  lastSignInAt: ReadonlySignal<number | null>
  /** Consume a destination supplied by the successfully redeemed redirect. */
  consumeSignInReturnTo(path: string): boolean
  /**
   * Bind the Apple ID the user picks to the owner `bearer` authenticates, and
   * adopt the Apple session the server returns for it.
   *
   * This is how a self-hoster with no Apple web credentials makes Apple
   * sign-in work: sign in once some other way, link here, and from then on
   * Sign in with Apple finds that owner. Ownership comes from `bearer` alone,
   * never from Apple's email (`docs/apple-oauth-native.md`).
   *
   * Rejects with `OAuthStepUpRequiredError` when `bearer` is from a sign-in
   * too old for a credential change, before any sheet is shown.
   */
  bindApple(bearer: string): Promise<void>
}

export interface OAuthAuthOptions {
  providers: readonly OAuthProviderConfig[]
  baseUrl: string
  clientId?: string
  /**
   * Origin the OAuth callback (`/oauth/callback`) is resolved against.
   * Defaults to `window.location.origin`. A future Tauri build (M-W12) would
   * pass a deep-link scheme here instead of changing `startSignIn`.
   */
  redirectUriBase?: string
  /**
   * The complete callback URI, overriding `redirectUriBase`.
   *
   * A shell's callback cannot be composed from a base: resolving
   * `/oauth/callback` against `org.matrixaxon.axon:/oauth` gives
   * `org.matrixaxon.axon:/oauth/oauth/callback`.
   * It is also the value the server allow-lists *exactly*, so it has to be
   * stated rather than derived.
   */
  redirectUri?: string
  persistence?: AuthPersistence
  storage?: Storage
  sessionStorage?: Storage
  rememberMeDefault?: boolean
  pendingStorage?: Storage
  /**
   * Send the user to the authorization URL. Defaults to replacing this page.
   *
   * May return a promise, and `startSignIn` awaits it: a shell hands the URL
   * to the user's real browser and that hand-off can fail, which is the only
   * failure mode `startSignIn` has left once the request is built.
   */
  navigate?: (url: string) => void | Promise<void>
  /**
   * Transport seam (ADR 0102 § 2) for the token exchange. This one call is not
   * an `openapi-fetch` operation — the token endpoint is form-encoded per
   * RFC 6749, not the `/v1` JSON envelope — so it takes the platform directly.
   */
  platform?: Pick<Platform, 'fetch'>
  /**
   * The platform's native Sign in with Apple sheet (`Platform.appleSignIn`),
   * or absent to treat Apple as a browser provider like the others.
   */
  appleSignIn?: ((nonce: string) => Promise<string>) | null
  /**
   * Deadline for the token exchange (see [`TOKEN_ENDPOINT_TIMEOUT_MS`]).
   * Injected so tests can drive the abandon path without waiting it out.
   */
  tokenTimeoutMs?: number
}

export function parseOAuthProviders(
  raw: string | undefined,
): OAuthProviderConfig[] {
  if (raw === undefined || raw.trim() === '') {
    return []
  }
  return raw
    .split(',')
    .map((entry) => {
      const [provider, ...labelParts] = entry.split(':')
      const trimmedProvider = provider.trim()
      const label = labelParts.join(':').trim() || trimmedProvider
      return { provider: trimmedProvider, label }
    })
    .filter(({ provider }) => /^[a-z][a-z0-9_-]*$/.test(provider))
}

/**
 * Ask the server which providers it has enabled, or `null` when it cannot say.
 *
 * `null` covers every "we don't know" case alike — no such route on an older
 * server, OAuth disabled (404 by design), unreachable, unparseable — because
 * the caller's response to all of them is the same: keep what was configured.
 * Distinguishing them would only invite treating one of them as "no providers".
 */
async function fetchProviderNames(
  baseUrl: string,
  fetchImpl: typeof globalThis.fetch,
  flow?: 'native',
): Promise<string[] | null> {
  let response: Response
  const url = new URL(apiUrl('/v1/oauth/providers', baseUrl))
  if (flow !== undefined) {
    url.searchParams.set('flow', flow)
  }
  try {
    response = await fetchImpl(url.toString())
  } catch {
    return null
  }
  if (!response.ok) {
    return null
  }
  let body: unknown
  try {
    body = await response.json()
  } catch {
    return null
  }
  const data = (body as { data?: unknown } | null)?.data
  if (!Array.isArray(data)) {
    return null
  }
  return data
    .map((entry) => (entry as { provider?: unknown })?.provider)
    .filter((provider): provider is string => typeof provider === 'string')
}

/**
 * Pair server-named providers with display labels.
 *
 * The server states which providers exist; it has no opinion on what to call
 * them. A configured entry wins where there is one, so an operator who set
 * `VITE_AXON_OAUTH_PROVIDERS=google:Work Google` keeps that wording. Otherwise
 * the name is title-cased, which is right for every provider axon supports
 * (`google`, `microsoft`, `apple`) and a reasonable guess for any later one.
 */
function withLabels(
  names: readonly string[],
  configured: readonly OAuthProviderConfig[],
): OAuthProviderConfig[] {
  return names.map((provider) => {
    const match = configured.find((entry) => entry.provider === provider)
    return {
      provider,
      label:
        match?.label ?? provider.charAt(0).toUpperCase() + provider.slice(1),
    }
  })
}

export function createOAuthAuthProvider({
  providers,
  baseUrl,
  clientId = DEFAULT_CLIENT_ID,
  redirectUriBase = window.location.origin,
  redirectUri,
  persistence: providedPersistence,
  storage,
  sessionStorage,
  rememberMeDefault,
  pendingStorage = appSessionStorage(),
  navigate,
  platform = browserPlatform(),
  appleSignIn = null,
  tokenTimeoutMs = TOKEN_ENDPOINT_TIMEOUT_MS,
}: OAuthAuthOptions): OAuthAuthProvider {
  // An injected `navigate` is the shell handing off to another application;
  // the default replaces this page and never comes back. That difference is
  // the whole of `signInLeavesTheApp`.
  const signInLeavesTheApp = navigate !== undefined
  const goTo = navigate ?? ((url: string) => window.location.assign(url))
  const fetch = platform.fetch
  const persistence =
    providedPersistence ??
    createAuthPersistence({
      persistentStorage: storage,
      sessionStorage,
      rememberMeDefault,
    })
  // Starts as whatever was configured at build time and is replaced by the
  // server's own answer once `discoverProviders` runs.
  const providerList = signal<readonly OAuthProviderConfig[]>(providers)
  let discovery: Promise<void> | null = null
  // Tracked apart from the list: linking is offered to a signed-in owner, and
  // the server may offer native Apple for binding while listing no browser
  // providers at all.
  const nativeAppleOffered = signal(false)

  const storedSession = persistence.read(SESSION_KEY)
  const session = signal<OAuthSession | null>(
    parseSession(storedSession?.value ?? null),
  )
  const sessionMode = signal<AuthStorageMode | null>(
    session.value === null ? null : (storedSession?.mode ?? 'persistent'),
  )
  // Give older remembered sessions an identity that will survive renewal
  // and a reload. It carries no credential material.
  const existingSession = session.peek()
  if (
    existingSession !== null &&
    sessionMode.peek() === 'persistent' &&
    existingSession.readerId === undefined
  ) {
    const next = { ...existingSession, readerId: randomId() }
    try {
      persistence.write(SESSION_KEY, JSON.stringify(next), 'persistent')
      session.value = next
    } catch {
      // Remembered auth can still work when the optional identity cannot fit.
    }
  }
  const lastSignInAt = signal<number | null>(null)
  let completedReturnTo: string | null = null
  const sessionGeneration = signal(0)
  let refreshInFlight: Promise<string | null> | null = null
  let notifyRefreshListeners = false
  const refreshListeners = new Set<() => void>()
  let lastAuthFailureRefreshAt = 0

  function persist(
    next: OAuthSession | null,
    mode = sessionMode.value,
    renewal = false,
  ): void {
    if (next === null) {
      persistence.remove(SESSION_KEY)
      sessionMode.value = null
    } else {
      const target =
        mode ?? (persistence.rememberMe.value ? 'persistent' : 'session')
      next = {
        ...next,
        readerId: renewal ? session.peek()?.readerId : randomId(),
      }
      persistence.write(SESSION_KEY, JSON.stringify(next), target)
      sessionMode.value = target
    }
    batch(() => {
      if (!renewal && (next !== null || session.peek() !== null))
        sessionGeneration.value += 1
      session.value = next
    })
  }

  /**
   * Which tier a session from a sign-in started now belongs in.
   *
   * Signed out, that is the Remember me choice on the sign-in screen. Signed
   * in, it is the tier the current session already lives in: a sign-in started
   * from inside the app (linking, or the fresh sign-in a credential change
   * asks for) replaces that session and must not move it. `rememberMe` cannot
   * answer here, because it is not stored. It is back at its default on every
   * page load, so reading it would quietly turn a session the user asked not
   * to be remembered into one kept in `localStorage`.
   */
  function signInStorageMode(): AuthStorageMode {
    return (
      sessionMode.value ??
      (persistence.rememberMe.value ? 'persistent' : 'session')
    )
  }

  /**
   * POST a form to an OAuth endpoint, classifying failure the way `redeem`
   * needs. Returns the parsed body of a success.
   */
  async function postForm(
    path: string,
    form: URLSearchParams,
    bearer?: string,
  ): Promise<unknown> {
    const headers: Record<string, string> = {
      'content-type': 'application/x-www-form-urlencoded',
    }
    if (bearer !== undefined) {
      headers.authorization = `Bearer ${bearer}`
    }
    let response: Response
    try {
      response = await fetch(apiUrl(path, baseUrl), {
        method: 'POST',
        headers,
        body: form,
        signal: AbortSignal.timeout(tokenTimeoutMs),
      })
    } catch (cause) {
      throw new OAuthTransportError('could not reach the server', { cause })
    }
    const body = (await response.json().catch(() => ({}))) as unknown
    if (!response.ok) {
      const message = tokenErrorMessage(body, response.status)
      // Only an explicit `invalid_grant` ends a session. Everything else — a
      // 429 from the rate limiter, a 5xx, a proxy mid-restart, an error body we
      // cannot read — is "no verdict", and the credentials stay.
      if (envelopeErrorCode(body) === STEP_UP_REQUIRED) {
        throw new OAuthStepUpRequiredError(message)
      }
      throw oauthErrorCode(body) === GRANT_REJECTED
        ? new OAuthRejectedError(message)
        : new OAuthTransportError(message)
    }
    return body
  }

  async function redeem(form: URLSearchParams): Promise<OAuthSession> {
    return sessionFromTokenBody(
      await postForm('/v1/oauth/token', form),
      form.get('provider') ?? session.value?.provider ?? '',
    )
  }

  /**
   * The native Apple flow (`docs/apple-oauth-native.md`): a server challenge,
   * Apple's sheet with that challenge's nonce, then redemption.
   *
   * The challenge is a capability and stays in this function's scope: never
   * stored, never sent to Apple. Any failure — cancellation included — simply
   * abandons it; the next attempt asks for a fresh one, and the server expires
   * this one on its own in five minutes.
   */
  async function nativeApple(
    purpose: 'login' | 'bind',
    bearer?: string,
  ): Promise<OAuthSession> {
    if (appleSignIn === null) {
      throw new Error('native Sign in with Apple is not available here')
    }
    const issued = (await postForm(
      '/v1/oauth/apple/native/challenge',
      new URLSearchParams({ client_id: clientId, purpose }),
      bearer,
    )) as { challenge?: unknown; nonce?: unknown }
    if (
      typeof issued.challenge !== 'string' ||
      typeof issued.nonce !== 'string'
    ) {
      throw new Error('the server returned an unusable sign-in challenge')
    }
    const identityToken = await appleSignIn(issued.nonce)
    return sessionFromTokenBody(
      await postForm(
        '/v1/oauth/apple/native/token',
        new URLSearchParams({
          client_id: clientId,
          challenge: issued.challenge,
          identity_token: identityToken,
        }),
        bearer,
      ),
      'apple',
    )
  }

  async function refreshAccessToken(notify: boolean): Promise<string | null> {
    notifyRefreshListeners = notifyRefreshListeners || notify
    if (refreshInFlight !== null) {
      return refreshInFlight
    }
    refreshInFlight = (async () => {
      const current = session.value
      const generation = sessionGeneration.peek()
      if (current === null) {
        return null
      }
      try {
        const next = await redeem(
          new URLSearchParams({
            grant_type: 'refresh_token',
            refresh_token: current.refreshToken,
          }),
        )
        if (sessionGeneration.peek() !== generation) return null
        persist({ ...next, provider: current.provider }, undefined, true)
        if (notifyRefreshListeners) {
          for (const listener of [...refreshListeners]) {
            try {
              listener()
            } catch {
              // A listener must not fail the refresh that just succeeded.
            }
          }
        }
        return next.accessToken
      } catch (error) {
        // Only a refusal ends the session. Not knowing is not a reason to throw
        // away a refresh token that is good for thirty days — the caller gets
        // `null` and no token, the request it wanted fails, and the next
        // attempt (a retry, a reconnect, the user acting again) tries afresh.
        if (
          error instanceof OAuthRejectedError &&
          sessionGeneration.peek() === generation
        ) {
          persist(null)
        }
        return null
      } finally {
        refreshInFlight = null
        notifyRefreshListeners = false
      }
    })()
    return refreshInFlight
  }

  const provider: OAuthAuthProvider = {
    sessionId: computed(() => String(sessionGeneration.value)),
    outboxReader: computed(() =>
      sessionMode.value === 'persistent'
        ? (session.value?.readerId ?? null)
        : null,
    ),
    ownsOutboxReader(reader) {
      const stored = persistence.read(SESSION_KEY)
      return (
        stored?.mode === 'persistent' &&
        parseSession(stored.value)?.readerId === reader
      )
    },
    getToken() {
      const current = session.value
      if (current === null) {
        return null
      }
      if (current.expiresAt - Date.now() > REFRESH_SKEW_MS) {
        return current.accessToken
      }
      return refreshAccessToken(true)
    },
    onAuthFailure() {
      // A `401` says this access token was not accepted; it does not say the
      // session is over, and we hold a refresh token that outlives the access
      // token thirty times over. So try to refresh — `refreshAccessToken` signs
      // out if and only if the server refuses the grant. Signing out here
      // instead (the previous behavior) turned every unexpected `401` into a
      // full re-authentication, including ones a refresh would have fixed.
      //
      // Fire-and-forget: the interface is synchronous and the request that
      // failed is already lost. What this buys is the *next* request.
      if (session.value === null) {
        return
      }
      const now = Date.now()
      if (now - lastAuthFailureRefreshAt < AUTH_FAILURE_REFRESH_COOLDOWN_MS) {
        return
      }
      lastAuthFailureRefreshAt = now
      void refreshAccessToken(true)
    },
    async refreshNow() {
      const current = session.value
      if (current === null) {
        return 'failed'
      }
      const previous = current.accessToken
      const next = await refreshAccessToken(false)
      return next !== null && next !== previous ? 'refreshed' : 'failed'
    },
    peekToken() {
      return session.value?.accessToken ?? null
    },
    onAccessTokenRefreshed(listener) {
      refreshListeners.add(listener)
      return () => {
        refreshListeners.delete(listener)
      }
    },
    clearToken() {
      persist(null)
      pendingStorage.removeItem(PENDING_KEY)
      completedReturnTo = null
    },
    signedIn: computed(() => session.value !== null),
    providers: computed(() => providerList.value),
    signInLeavesTheApp,
    canBindApple: computed(() => nativeAppleOffered.value),
    sessionProvider: computed(() => session.value?.provider ?? null),
    lastSignInAt: computed(() => lastSignInAt.value),
    consumeSignInReturnTo(path) {
      if (completedReturnTo !== path) return false
      completedReturnTo = null
      return true
    },
    discoverProviders() {
      discovery ??= (async () => {
        const [names, nativeNames] = await Promise.all([
          fetchProviderNames(baseUrl, fetch),
          appleSignIn === null
            ? Promise.resolve(null)
            : fetchProviderNames(baseUrl, fetch, 'native'),
        ])
        const nativeApple = nativeNames?.includes('apple') ?? false
        nativeAppleOffered.value = nativeApple
        if (names === null && !nativeApple) {
          // The server is older than `GET /v1/oauth/providers`, unreachable, or
          // has OAuth off. Keep the configured list: for a browser deployment
          // that is the correct answer and always was, and replacing it with an
          // empty one would delete working sign-in buttons over a 404.
          //
          // But do not remember this as the answer. "Could not ask" is not a
          // result, and caching it makes a moment's unavailability permanent:
          // a packaged build has no configured list to fall back on, so a
          // server that was briefly down at launch left no sign-in buttons at
          // all, for the life of the process, after the server came back.
          // Cleared *after* the await, so concurrent callers still share this
          // one request and only a later call re-asks.
          discovery = null
          return
        }
        // Native Apple replaces a browser Apple entry, or joins the list on
        // a server that has Apple for native apps only. The browser list is
        // otherwise kept as it is: Google and Microsoft have no native flow
        // and continue through the browser.
        const listed = names ?? providers.map(({ provider }) => provider)
        const merged =
          nativeApple && !listed.includes('apple')
            ? [...listed, 'apple'].sort()
            : listed
        providerList.value = withLabels(merged, providers).map((entry) =>
          nativeApple && entry.provider === 'apple'
            ? { ...entry, native: true }
            : entry,
        )
        if (names === null || (appleSignIn !== null && nativeNames === null)) {
          // Not an answer about one of the lists: ask again next time. A
          // native list that could not be fetched is not "no native Apple" —
          // caching it left `nativeAppleOffered` false for the life of the
          // process, so on iOS Apple fell back to the browser redirect and the
          // link action in Settings never appeared.
          discovery = null
        }
      })()
      return discovery
    },
    async bindApple(bearer: string) {
      completedReturnTo = null
      const next = await nativeApple('bind', bearer)
      persist(next, signInStorageMode())
      lastSignInAt.value = Date.now()
    },
    async startSignIn(
      providerName: string,
      { returnTo }: { returnTo?: string } = {},
    ): Promise<SignInOutcome> {
      completedReturnTo = null
      const entry = providerList.value.find(
        ({ provider }) => provider === providerName,
      )
      if (entry === undefined) {
        throw new Error('unknown OAuth provider')
      }
      if (entry.native === true) {
        const storageMode = signInStorageMode()
        persist(await nativeApple('login'), storageMode)
        lastSignInAt.value = Date.now()
        return 'signed-in'
      }
      const codeVerifier = randomBase64Url(32)
      const codeChallenge = await sha256Base64Url(codeVerifier)
      const state = randomBase64Url(32)
      // Under this instance's base (ADR 0144 § 3): `/axon/oauth/callback`.
      const callbackUri =
        redirectUri ??
        new URL(appUrl('/oauth/callback'), redirectUriBase).toString()
      const storageMode = signInStorageMode()
      const pending: PendingOAuth = {
        state,
        codeVerifier,
        provider: providerName,
        redirectUri: callbackUri,
        createdAt: Date.now(),
        storageMode,
        ...(returnTo === undefined ? {} : { returnTo }),
      }
      pendingStorage.setItem(PENDING_KEY, JSON.stringify(pending))

      const authorize = new URL(apiUrl('/v1/oauth/authorize', baseUrl))
      authorize.searchParams.set('response_type', 'code')
      authorize.searchParams.set('client_id', clientId)
      authorize.searchParams.set('redirect_uri', callbackUri)
      authorize.searchParams.set('code_challenge', codeChallenge)
      authorize.searchParams.set('code_challenge_method', 'S256')
      authorize.searchParams.set('provider', providerName)
      authorize.searchParams.set('state', state)
      // Awaited. In a browser this resolves and the page is replaced moments
      // later, so nothing observes it. In a shell it is the whole hand-off,
      // and `openExternal` rejects when the URL could not be opened at all --
      // a denied capability scope, or no browser registered. Dropping that
      // rejection left the caller believing a sign-in had started.
      await goTo(authorize.toString())
      return 'handed-off'
    },
    async completeRedirect(url: URL): Promise<OAuthCallbackResult> {
      const error = url.searchParams.get('error')
      if (error !== null) {
        return {
          ok: false,
          message:
            url.searchParams.get('error_description') ??
            `OAuth provider rejected sign-in: ${error}`,
        }
      }
      const code = url.searchParams.get('code')
      const state = url.searchParams.get('state')
      if (code === null || state === null) {
        return { ok: false, message: 'OAuth callback is missing code or state' }
      }

      const pending = parsePending(pendingStorage.getItem(PENDING_KEY))
      if (pending === null || pending.state !== state) {
        pendingStorage.removeItem(PENDING_KEY)
        return { ok: false, message: 'OAuth sign-in state did not match' }
      }

      try {
        const next = await redeem(
          new URLSearchParams({
            grant_type: 'authorization_code',
            code,
            code_verifier: pending.codeVerifier,
            client_id: clientId,
            redirect_uri: pending.redirectUri,
            provider: pending.provider,
          }),
        )
        persist({ ...next, provider: pending.provider }, pending.storageMode)
        pendingStorage.removeItem(PENDING_KEY)
        completedReturnTo = pending.returnTo ?? null
        lastSignInAt.value = Date.now()
        // `returnTo` is an app path, so the base goes back on here.
        navigateInApp(pending.returnTo ?? '/', { replace: true })
        return { ok: true }
      } catch (err) {
        return {
          ok: false,
          message: err instanceof Error ? err.message : 'OAuth sign-in failed',
        }
      }
    },
    LoginBootstrap: () => <OAuthButtons provider={provider} />,
  }
  return provider
}

function OAuthButtons({ provider }: { provider: OAuthAuthProvider }) {
  const [busy, setBusy] = useState<string | null>(null)
  // A native sheet runs *inside* this app, so the window losing and regaining
  // focus around it says nothing about the sign-in being over. Kept out of
  // state because the focus handler below reads it outside a render.
  const nativeInFlight = useRef(false)
  const [handedOff, setHandedOff] = useState(false)
  const [error, setError] = useState<string | null>(null)

  // Ask the server what it offers, here rather than at construction: this
  // component renders exactly when the list is needed — the signed-out
  // screen — so a signed-in session never makes the request at all. Before
  // the early return below, since hook order cannot be conditional.
  useEffect(() => {
    void provider.discoverProviders()
  }, [provider])

  // Ask again when the window comes back to the front, and only in a shell.
  //
  // A browser tab that regains focus has not changed its mind about anything,
  // and a browser build always has its configured list. A packaged build has
  // no such fallback, so a server that was unreachable at launch leaves the
  // screen with no sign-in buttons at all — and the gesture of someone who
  // has just gone and started that server is to click back into this window.
  // `discoverProviders` no longer caches an attempt that could not answer, so
  // this re-asks rather than replaying a failure.
  useEffect(() => {
    if (!provider.signInLeavesTheApp) {
      return
    }
    const onFocus = () => {
      void provider.discoverProviders()
      // Whatever the browser was doing with the sign-in, it is not something
      // this window is waiting on any more. A native sheet is: its answer
      // arrives through the promise, and re-enabling the buttons while it is
      // still being redeemed would let a second tap start a second flow.
      if (!nativeInFlight.current) {
        setBusy(null)
      }
    }
    window.addEventListener('focus', onFocus)
    return () => window.removeEventListener('focus', onFocus)
  }, [provider])

  if (provider.providers.value.length === 0) {
    return null
  }

  return (
    <div class="sso-options">
      {provider.providers.value.map(({ provider: id, label, native }) => {
        const brand = providerBrand(id, label)
        return (
          <button
            key={id}
            type="button"
            class={`sso-button ${brand.className}`}
            disabled={busy !== null}
            onClick={() => {
              setBusy(id)
              setError(null)
              setHandedOff(false)
              nativeInFlight.current = native === true
              void provider
                .startSignIn(id)
                .then((outcome) => {
                  nativeInFlight.current = false
                  if (outcome === 'signed-in') {
                    // Signed in; the app replaces this screen. Nothing to show.
                    return
                  }
                  // In a browser this is unobservable: the page is being
                  // replaced. In a shell it means the URL reached the user's
                  // real browser, and nothing here is pending any more — so
                  // the button must not stay latched. It used to, and closing
                  // the browser or declining at the provider then left every
                  // button disabled reading "Opening..." until the app was
                  // restarted. Clicking again simply starts over.
                  if (provider.signInLeavesTheApp) {
                    setBusy(null)
                    setHandedOff(true)
                  }
                })
                .catch((err: unknown) => {
                  nativeInFlight.current = false
                  setBusy(null)
                  setHandedOff(false)
                  // Dismissing Apple's sheet is a choice, not an error.
                  if (err instanceof NativeSignInCancelled) {
                    return
                  }
                  setError(
                    err instanceof Error ? err.message : 'Sign-in failed',
                  )
                })
            }}
          >
            <span class="sso-icon" aria-hidden="true">
              {brand.icon}
            </span>
            <span>
              {busy !== id
                ? brand.text
                : native === true
                  ? 'Signing in...'
                  : 'Opening...'}
            </span>
          </button>
        )
      })}
      {handedOff && error === null && (
        <p class="muted" role="status">
          Continue signing in in your browser, then come back. Choose again if
          you would rather start over.
        </p>
      )}
      {error !== null && <p class="error">{error}</p>}
    </div>
  )
}

function providerBrand(provider: string, label: string) {
  switch (provider) {
    case 'google':
      return {
        className: 'sso-google',
        text: 'Continue with Google',
        icon: <GoogleIcon />,
      }
    case 'microsoft':
      return {
        className: 'sso-microsoft',
        text: 'Sign in with Microsoft',
        icon: <MicrosoftIcon />,
      }
    case 'apple':
      return {
        className: 'sso-apple',
        text: 'Sign in with Apple',
        icon: <AppleIcon />,
      }
    default:
      return {
        className: 'sso-generic',
        text: `Continue with ${label}`,
        icon: <GenericProviderIcon />,
      }
  }
}

function GoogleIcon() {
  return (
    <svg viewBox="0 0 18 18" role="img" aria-label="Google">
      <path
        fill="#4285f4"
        d="M17.64 9.2c0-.64-.06-1.25-.16-1.84H9v3.48h4.84a4.14 4.14 0 0 1-1.8 2.72v2.26h2.91c1.7-1.57 2.69-3.88 2.69-6.62z"
      />
      <path
        fill="#34a853"
        d="M9 18c2.43 0 4.47-.8 5.96-2.18l-2.91-2.26c-.81.54-1.84.86-3.05.86a5.38 5.38 0 0 1-5.06-3.72H.93v2.33A9 9 0 0 0 9 18z"
      />
      <path
        fill="#fbbc05"
        d="M3.94 10.7A5.4 5.4 0 0 1 3.66 9c0-.59.1-1.16.28-1.7V4.97H.93A9 9 0 0 0 0 9c0 1.45.34 2.82.93 4.03l3.01-2.33z"
      />
      <path
        fill="#ea4335"
        d="M9 3.58c1.32 0 2.51.45 3.44 1.35l2.58-2.58A8.65 8.65 0 0 0 9 0 9 9 0 0 0 .93 4.97L3.94 7.3A5.38 5.38 0 0 1 9 3.58z"
      />
    </svg>
  )
}

function MicrosoftIcon() {
  return (
    <svg viewBox="0 0 23 23" role="img" aria-label="Microsoft">
      <path fill="#f25022" d="M1 1h10v10H1z" />
      <path fill="#7fba00" d="M12 1h10v10H12z" />
      <path fill="#00a4ef" d="M1 12h10v10H1z" />
      <path fill="#ffb900" d="M12 12h10v10H12z" />
    </svg>
  )
}

function AppleIcon() {
  return (
    <svg viewBox="0 0 24 24" role="img" aria-label="Apple">
      <path
        fill="currentColor"
        d="M16.37 1.43c0 1.08-.4 2.03-1.18 2.86-.86.91-1.9 1.44-3.02 1.36-.13-1.04.43-2.13 1.18-2.94.82-.89 2.23-1.56 3.02-1.28zM20.3 17.48c-.5 1.17-.74 1.69-1.38 2.72-.9 1.46-2.17 3.28-3.75 3.3-1.4.01-1.76-.95-3.67-.94-1.9 0-2.3.96-3.69.95-1.58-.02-2.78-1.66-3.69-3.12-2.52-4.08-2.79-8.87-1.23-11.42 1.11-1.82 2.86-2.88 4.5-2.88 1.67 0 2.73.97 4.11.97 1.34 0 2.15-.97 4.08-.97 1.45 0 3 .82 4.1 2.24-3.6 2.08-3.02 7.44.62 9.15z"
      />
    </svg>
  )
}

function GenericProviderIcon() {
  return (
    <svg viewBox="0 0 24 24" role="img" aria-label="Identity provider">
      <path
        fill="currentColor"
        d="M12 12a4 4 0 1 0 0-8 4 4 0 0 0 0 8zm0 2c-4.42 0-8 2.24-8 5v1h16v-1c0-2.76-3.58-5-8-5z"
      />
    </svg>
  )
}

function parseSession(raw: string | null): OAuthSession | null {
  if (raw === null) {
    return null
  }
  try {
    const value = JSON.parse(raw) as Partial<OAuthSession>
    if (
      typeof value.accessToken === 'string' &&
      typeof value.refreshToken === 'string' &&
      typeof value.expiresAt === 'number' &&
      typeof value.provider === 'string'
    ) {
      return {
        accessToken: value.accessToken,
        refreshToken: value.refreshToken,
        expiresAt: value.expiresAt,
        provider: value.provider,
        readerId:
          typeof value.readerId === 'string' ? value.readerId : undefined,
      }
    }
  } catch {
    // Corrupt auth state should sign out, not wedge the app.
  }
  return null
}

function parsePending(raw: string | null): PendingOAuth | null {
  if (raw === null) {
    return null
  }
  try {
    const value = JSON.parse(raw) as Partial<PendingOAuth>
    if (
      typeof value.state === 'string' &&
      typeof value.codeVerifier === 'string' &&
      typeof value.provider === 'string' &&
      typeof value.redirectUri === 'string' &&
      typeof value.createdAt === 'number'
    ) {
      return {
        state: value.state,
        codeVerifier: value.codeVerifier,
        provider: value.provider,
        redirectUri: value.redirectUri,
        createdAt: value.createdAt,
        storageMode: value.storageMode === 'session' ? 'session' : 'persistent',
        // App paths only (`isAppPath`): this value ends up in `navigate`. A
        // backslash counts as a slash to the URL parser, so `/\host` is as
        // much another origin as `//host` is.
        ...(typeof value.returnTo === 'string' &&
        /^\/(?![/\\])/.test(value.returnTo)
          ? { returnTo: value.returnTo }
          : {}),
      }
    }
  } catch {
    // Ignore corrupt pending state.
  }
  return null
}

function sessionFromTokenBody(body: unknown, provider: string): OAuthSession {
  const token = body as Partial<TokenSuccessBody>
  if (
    typeof token.access_token !== 'string' ||
    typeof token.refresh_token !== 'string' ||
    typeof token.expires_in !== 'number' ||
    typeof token.token_type !== 'string' ||
    token.token_type.toLowerCase() !== 'bearer'
  ) {
    throw new Error('OAuth token response was not usable')
  }
  return {
    accessToken: token.access_token,
    refreshToken: token.refresh_token,
    expiresAt: Date.now() + token.expires_in * 1000,
    provider,
  }
}

/**
 * `server-url.ts` owns the join, so a base with a path prefix survives it —
 * `new URL(path, base)` on a leading-slash path silently drops one.
 */
function apiUrl(path: string, baseUrl: string): string {
  return buildApiUrl(path, baseUrl).toString()
}

function randomBase64Url(bytes: number): string {
  const data = new Uint8Array(bytes)
  crypto.getRandomValues(data)
  return base64Url(data)
}

async function sha256Base64Url(value: string): Promise<string> {
  const bytes = new TextEncoder().encode(value)
  const digest = await crypto.subtle.digest('SHA-256', bytes)
  return base64Url(new Uint8Array(digest))
}

function base64Url(bytes: Uint8Array): string {
  let binary = ''
  for (const byte of bytes) {
    binary += String.fromCharCode(byte)
  }
  return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '')
}
