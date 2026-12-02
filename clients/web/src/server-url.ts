import { STORAGE_KEY as TOKEN_KEY } from './auth/token-paste'
import type { SecureStorage } from './platform'
import {
  PENDING_KEY as OAUTH_PENDING_KEY,
  SESSION_KEY as OAUTH_SESSION_KEY,
} from './auth/oauth'
import { appLocalStorage, appSessionStorage, appUrl } from './app-base'
/**
 * Which Axon server this client talks to (ADR 0102 § 3).
 *
 * A browser deployment answers this by construction: the SPA and the API are
 * served from one origin (`deploy/web/Caddyfile`), so the base is `/` and
 * nobody is ever asked. A packaged build cannot — it is distributed through a
 * store or a download page to people whose servers we have never heard of, and
 * `VITE_AXON_SERVER_URL` is baked in at build time. So the base becomes a
 * runtime setting, resolved in this order:
 *
 *   1. what the user configured and we persisted
 *   2. `VITE_AXON_SERVER_URL`, the build-time default
 *   3. the platform's own default — `/` in a browser, nothing in a shell
 *
 * `null` from `resolveApiBaseUrl` means "we do not know yet, ask", which is
 * only reachable on a platform with no same-origin API to fall back to.
 *
 * Kept out of `stores/settings.ts` deliberately: that store is created *inside*
 * `createServices()`, and this value is needed to build the graph in the first
 * place.
 */

/** Its own key, not part of the `axon.settings` envelope — see above. */
export const SERVER_URL_KEY = 'axon.server'

/** Every key that holds a credential issued by the current server. */
const CREDENTIAL_KEYS = [
  TOKEN_KEY,
  OAUTH_SESSION_KEY,
  OAUTH_PENDING_KEY,
] as const

/**
 * Parse what a human typed into a base URL, or `null` if it cannot be one.
 *
 * Deliberately forgiving about the scheme, because the value is typed by hand
 * on a phone keyboard as often as not: a bare `axon.example.com` becomes
 * `https://axon.example.com`. Deliberately strict about everything else — a
 * `javascript:` or `data:` entry here would be handed to `fetch` and used to
 * build a WebSocket URL, so only http and https are accepted.
 *
 * A path is preserved (some deployments live under `/axon`), but a trailing
 * slash is stripped so the result concatenates cleanly with `/v1/...` — the
 * same normalisation `createMediaService` already does to its `baseUrl`.
 */
/**
 * Join an absolute `/v1/...` path onto a base that may carry a path prefix.
 *
 * `new URL('/v1/ws', base)` is the obvious thing and is wrong: a leading slash
 * resolves against the *origin*, silently discarding the `/axon` in
 * `https://example.com/axon`. `normalizeServerUrl` promises prefixes are
 * preserved, and the API client and media service honour that by
 * concatenating — this is how the socket and the OAuth endpoints do too, so
 * one contract holds everywhere instead of two.
 */
export function apiUrl(path: string, baseUrl: string | URL): URL {
  const base = new URL(String(baseUrl), window.location.origin)
  const prefix = base.pathname.replace(/\/+$/, '')
  return new URL(`${prefix}${path}`, base)
}

/**
 * The path of a request to `url`, with the API base's own prefix removed when
 * the request went to that API: `/v1/rooms` for `https://example.com/axon/v1/rooms`
 * under an API base of `/axon/` (ADR 0144 § 4). Any other URL keeps its whole
 * path. Telemetry collapses `/v1/...` paths into route templates, and a prefix
 * left on would hide every one of them.
 *
 * `null` for a URL that does not parse.
 */
export function requestPath(
  url: string,
  baseUrl: string | URL,
  page: string = window.location.href,
): string | null {
  let target: URL
  let base: URL
  try {
    target = new URL(url, page)
    base = new URL(String(baseUrl), page)
  } catch {
    return null
  }
  const prefix = base.pathname.replace(/\/+$/, '')
  if (
    prefix !== '' &&
    target.origin === base.origin &&
    target.pathname.startsWith(`${prefix}/v1/`)
  ) {
    return target.pathname.slice(prefix.length)
  }
  return target.pathname
}

export function normalizeServerUrl(raw: string): string | null {
  const trimmed = raw.trim()
  if (trimmed === '') {
    return null
  }
  // A scheme is detected by `://`, not by a bare colon. `host:port` is the
  // most natural thing to type for a LAN server, and `localhost:8080` matches
  // "scheme followed by colon" exactly — which rejected it as an unsupported
  // `localhost:` scheme. `//host` is protocol-relative, not a scheme, so it is
  // a bare host too.
  const withScheme = /^[a-z][a-z0-9+.-]*:\/\//i.test(trimmed)
    ? trimmed
    : `https://${trimmed.replace(/^\/+/, '')}`

  let url: URL
  try {
    url = new URL(withScheme)
  } catch {
    return null
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') {
    return null
  }
  if (url.hostname === '') {
    return null
  }
  // No credentials in a base URL. They would ride into every request path and
  // into the ADR 0085 cache namespace, and this is reachable by accident now
  // that a bare colon no longer reads as a scheme: `mailto:a@b.c` becomes
  // `https://mailto:a@b.c`, which parses cleanly as user `mailto`, password
  // `a`, host `b.c`.
  if (url.username !== '' || url.password !== '') {
    return null
  }
  // Query and fragment are meaningless on a base and would corrupt every
  // path built from it.
  url.search = ''
  url.hash = ''
  return url.toString().replace(/\/$/, '')
}

/**
 * The stored server URL, or `null`. Re-normalised on read: the value may have
 * been written by an older build, or edited by hand in devtools.
 *
 * Storage access is wrapped because it throws outright in some privacy modes,
 * and a client that cannot read a preference should still start.
 */
export function readStoredServerUrl(storage: Storage): string | null {
  let stored: string | null
  try {
    stored = storage.getItem(SERVER_URL_KEY)
  } catch {
    return null
  }
  return stored === null ? null : normalizeServerUrl(stored)
}

/** Persist a server URL. Returns the normalised value, or `null` if invalid. */
export function storeServerUrl(storage: Storage, raw: string): string | null {
  const normalized = normalizeServerUrl(raw)
  if (normalized === null) {
    return null
  }
  try {
    storage.setItem(SERVER_URL_KEY, normalized)
  } catch {
    // Unwritable storage is not a reason to refuse the connection; it just
    // means the choice does not survive a restart.
  }
  return normalized
}

/**
 * The `http://` form of a base the user typed without a scheme, or `null` when
 * there is no sensible fallback.
 *
 * `normalizeServerUrl` assumes `https` for a bare host, which is right for
 * anything on the internet and wrong for the LAN box `deploy/web/Caddyfile`
 * explicitly supports on plain `:8080`. Rather than guess, the setup screen
 * probes `https` first and then this — so a typed `axon.local:8080` reaches a
 * server that has no certificate, without silently downgrading anyone who
 * asked for `https` by name.
 *
 * Only for addresses that cannot have a public certificate anyway: a bare
 * hostname with no dot, a `.local` name, or a literal address. A public host
 * failing on https is a broken deployment and should be reported, not
 * downgraded.
 */
export function httpFallbackFor(
  raw: string,
  normalized: string,
): string | null {
  // An explicit scheme is a decision; never second-guess it.
  if (/^[a-z][a-z0-9+.-]*:\/\//i.test(raw.trim())) {
    return null
  }
  let url: URL
  try {
    url = new URL(normalized)
  } catch {
    return null
  }
  if (url.protocol !== 'https:') {
    return null
  }
  if (!cannotHoldAPublicCertificate(url.hostname)) {
    return null
  }
  url.protocol = 'http:'
  return url.toString().replace(/\/+$/, '')
}

/**
 * Whether a host is one no public CA would ever certify, and so one the setup
 * screen may retry over plain http.
 *
 * A literal address is checked by *range*, not by shape. `203.0.113.5` is a
 * dotted quad exactly like `192.168.1.5`, and downgrading it puts the bearer
 * token used by every later request on the open internet in cleartext — on no
 * better evidence than an https probe that failed, which a self-signed
 * certificate, a closed port or a firewall will each produce against a server
 * that speaks https perfectly well. `ServerSetup` takes the fallback silently,
 * so there is no moment at which the user is told the difference.
 *
 * Ranges: RFC 1918 (`10/8`, `172.16/12`, `192.168/16`), loopback (`127/8`,
 * `::1`), link-local (`169.254/16`, `fe80::/10`), IPv6 unique-local
 * (`fc00::/7`), and the shared CGNAT block `100.64/10` that Tailscale draws
 * from — a Tailnet address is exactly the case this fallback is for.
 */
function cannotHoldAPublicCertificate(host: string): boolean {
  if (host.startsWith('[')) {
    return isPrivateIpv6(host.slice(1, -1))
  }
  const octets = ipv4Octets(host)
  if (octets !== null) {
    return isPrivateIpv4(octets)
  }
  // A name rather than an address. No dot at all is a LAN name, and `.local`
  // is mDNS; neither can be validated by a CA.
  return !host.includes('.') || host.endsWith('.local')
}

/** The four octets of a dotted-quad literal, or `null` if it is not one. */
function ipv4Octets(host: string): [number, number, number, number] | null {
  const parts = host.split('.')
  if (parts.length !== 4 || !parts.every((part) => /^\d{1,3}$/.test(part))) {
    return null
  }
  const octets = parts.map(Number)
  if (octets.some((octet) => octet > 255)) {
    return null
  }
  return octets as [number, number, number, number]
}

function isPrivateIpv4([a, b]: [number, number, number, number]): boolean {
  return (
    a === 10 ||
    a === 127 ||
    (a === 172 && b >= 16 && b <= 31) ||
    (a === 192 && b === 168) ||
    (a === 169 && b === 254) ||
    (a === 100 && b >= 64 && b <= 127)
  )
}

function isPrivateIpv6(address: string): boolean {
  const lowered = address.toLowerCase()
  if (lowered === '::1') {
    return true
  }
  // Only the first group decides: `fc00::/7` is fc00-fdff and `fe80::/10` is
  // fe80-febf. An address that starts with `::` has no first group and is not
  // one of those, so `parseInt('')` giving NaN is the right answer.
  const group = Number.parseInt(lowered.split(':')[0] ?? '', 16)
  if (Number.isNaN(group)) {
    return false
  }
  return (
    (group >= 0xfc00 && group <= 0xfdff) || (group >= 0xfe80 && group <= 0xfebf)
  )
}

/** Forget the configured server, sending the app back to the setup screen. */
export function clearStoredServerUrl(storage: Storage): void {
  try {
    storage.removeItem(SERVER_URL_KEY)
  } catch {
    // Nothing to undo.
  }
}

/**
 * Forget the server *and* the credentials held for it.
 *
 * Credentials are stored under fixed keys — `axon.token`,
 * `axon.oauth.session`, `axon.oauth.pending` — which say nothing about which
 * server issued them. Clearing only the URL would leave server A's bearer or
 * refresh token in place and send it to server B on the next request: a token
 * handed to a host that was never meant to see it, and one the user has no way
 * to notice.
 *
 * Both tiers are cleared, because `createAuthPersistence` writes to
 * `localStorage` or `sessionStorage` depending on "remember me" and a switch
 * must not depend on which was used.
 *
 * The alternative is to namespace credentials by normalized server URL, the
 * way `cacheNamespace()` already keys the durable cache (ADR 0085). That would
 * keep sessions for several servers alive at once; it is more machinery than
 * M-W12 needs, and it is a persistence-schema change with a migration for
 * everyone who already has an `axon.token`. Deliberately not taken here — the
 * user switching servers expects to sign in again, and the copy says so.
 *
 * Resolves `true` once it has reloaded. Resolves `false`, having reloaded
 * nothing and kept the server, when the Keychain would not delete a credential
 * even on a second try: the token would otherwise survive into the next
 * document and go to whichever server is chosen next.
 */
export async function disconnectFromServer(
  storage: Storage = appLocalStorage(),
  clearToken: () => void | Promise<boolean | void> = () => {},
  reload: (url: string) => void = (url) => window.location.assign(url),
  sessionStorage: Storage = appSessionStorage(),
  secureStorage: SecureStorage | null = null,
): Promise<boolean> {
  // The push registration has to be deleted by the session that owns it
  // before this document reloads. A hook that could not do that answers
  // `false` and the server stays.
  const cleared = await Promise.resolve(clearToken())
  if (cleared === false) {
    return false
  }
  // In-memory first: the auth provider holds signals that outlive a storage
  // write, so clearing only the keys leaves a signed-in shell pointing at a
  // server it has no credential for.
  // With a Keychain the server URL goes last, and only once the Keychain has
  // let go of the credentials: the URL is what ties a credential to the server
  // that issued it, so it must outlive any credential we could not delete.
  const forget = (keys: readonly string[]) => {
    for (const store of [storage, sessionStorage]) {
      for (const key of keys) {
        try {
          store.removeItem(key)
        } catch {
          // A store that refuses writes has nothing to forget.
        }
      }
    }
  }
  // A full document load rather than in-app navigation: the base URL is baked
  // into the service graph at construction (`createServices`), so nothing
  // short of rebuilding it can point the app somewhere else. `/` rather than
  // the current path, because the current path belongs to the old server.
  if (secureStorage === null) {
    forget([SERVER_URL_KEY, ...CREDENTIAL_KEYS])
    reload(appUrl('/'))
    return Promise.resolve(true)
  }
  forget(CREDENTIAL_KEYS)
  // The Keychain is written behind `clearToken` (`Platform.secureStorage`).
  // Reloading first could bring the next document up holding the old
  // server's token, to send to whichever server is chosen next.
  return keychainForgot(secureStorage).then((forgot) => {
    if (!forgot) {
      // Reloading anyway would do exactly that. The server URL is still set,
      // so the app stays tied to the server the credentials belong to, and the
      // caller can say so and let the user try again.
      return false
    }
    forget([SERVER_URL_KEY])
    reload(appUrl('/'))
    return true
  })
}

/**
 * Wait for the Keychain to finish the deletes `clearToken` queued, and if one
 * failed, delete again once. A second failure is a Keychain that is refusing
 * us, not a blip, and is reported rather than retried forever.
 */
async function keychainForgot(secureStorage: SecureStorage): Promise<boolean> {
  try {
    await secureStorage.settled()
    return true
  } catch {
    // Fall through to the one retry.
  }
  for (const key of CREDENTIAL_KEYS) {
    secureStorage.removeItem(key)
  }
  try {
    await secureStorage.settled()
    return true
  } catch {
    return false
  }
}
