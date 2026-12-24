/**
 * Where this instance lives on its origin, and every conversion between that
 * and the base-less paths the app is written in (ADR 0144 §§ 3-5).
 *
 * The base comes from the page's `<base href>`, which the server (or
 * `scripts/relocate-web.sh`) sets for the deployment: `/` at the root, the
 * build's own value, and `/axon/` under a path. Nothing else in the client
 * knows it.
 *
 * Two kinds of string, kept apart:
 *
 * - an **app path** is base-less (`/rooms/dm?user=…`). Routes match it, and
 *   only `route()`, {@link navigate} and {@link appUrl} accept one;
 * - a **URL** carries the base (`/axon/rooms/dm?user=…`). Only an `href`,
 *   `history` and the address bar use one. {@link appPathOf} turns one back
 *   into an app path, or `null` when it is outside this instance.
 *
 * The ESLint rule in `eslint.config.js` keeps every other module from reading
 * `.pathname`, calling `history` or touching browser storage directly, so this
 * module stays the only place a base can be dropped or doubled.
 */

import { h, type ComponentChildren, type VNode } from 'preact'
import { useMemo } from 'preact/hooks'
import { LocationProvider, useLocation } from 'preact-iso'
import {
  basePathCacheDatabase,
  basePathHref,
  basePathStorageSuffix,
  normaliseBasePath,
} from './base-path.ts'

export {
  basePathCacheDatabase,
  basePathHref,
  basePathStorageSuffix,
  normaliseBasePath,
} from './base-path.ts'

let cachedBase: string | null = null

/**
 * The canonical base of this page: `/`, `/axon`, `/apps/axon`.
 *
 * Read once from the `<base href>`. A document without one (a unit test, an
 * extra entry page) is at the root. A base the rules refuse cannot come from
 * the server, which validated it, so it is reported and treated as the root
 * rather than guessed at.
 */
export function appBase(): string {
  cachedBase ??= readBase()
  return cachedBase
}

function readBase(): string {
  if (typeof document === 'undefined') {
    return '/'
  }
  if (document.querySelector('base[href]') === null) {
    return '/'
  }
  const pathname = new URL(document.baseURI).pathname
  try {
    return normaliseBasePath(pathname)
  } catch (error) {
    console.error('ignoring an invalid <base href>', error)
    return '/'
  }
}

/** Tests only: forget the base read so far, or pretend to one. */
export function setAppBaseForTests(base: string | null): void {
  cachedBase = base === null ? null : normaliseBasePath(base)
}

/** The `<base href>` form (`/` or `/axon/`), which is also the router scope. */
export function appBaseHref(): string {
  return basePathHref(appBase())
}

/**
 * Whether `value` is an app path: it begins with exactly one `/`. A relative
 * path, a protocol-relative `//host` or `/\host`, and a full URL are not.
 */
export function isAppPath(value: string): boolean {
  return (
    value.startsWith('/') && !value.startsWith('//') && !value.startsWith('/\\')
  )
}

/**
 * A non-app path reached a function that only takes one. That is a bug at
 * the call site, and the fix is there, so development throws. In production
 * the caller is told the value was refused and decides what to do with it,
 * which is never "guess".
 */
function refuse(what: string, value: string): void {
  const message = `${what} takes an app path beginning with "/", not ${JSON.stringify(value)}`
  if (import.meta.env.DEV) {
    throw new Error(message)
  }
  console.error(message)
}

/**
 * The URL of `path`, an app path, on this instance: `/axon/settings` for
 * `/settings` under `/axon`, and `path` itself at the root.
 *
 * A non-app path is refused (see `refuse`) and gives the app's home.
 */
export function appUrl(path: string): string {
  if (!isAppPath(path)) {
    refuse('appUrl', path)
    return appBaseHref()
  }
  const base = appBase()
  return base === '/' ? path : `${base}${path}`
}

/** `appUrl(path)` as an absolute URL on this page's origin. */
export function absoluteAppUrl(
  path: string,
  origin: string = window.location.origin,
): string {
  return `${origin}${appUrl(path)}`
}

/**
 * The app path of `url`, a root-absolute path that may carry a query and a
 * fragment, or `null` when it is not under this instance's base.
 *
 * Segment-aware, as the server is: under `/axon`, `/axon` and `/axon/` are `/`,
 * `/axon?x` is `/?x`, and `/axonx/y` is outside.
 */
export function appPath(url: string): string | null {
  if (!url.startsWith('/')) {
    return null
  }
  const base = appBase()
  if (base === '/') {
    return url
  }
  if (!url.startsWith(base)) {
    return null
  }
  const rest = url.slice(base.length)
  if (rest === '') {
    return '/'
  }
  if (rest.startsWith('/')) {
    return rest
  }
  if (rest.startsWith('?') || rest.startsWith('#')) {
    return `/${rest}`
  }
  return null
}

/**
 * The app path of `url` (a `URL`, an absolute URL, or one relative to this
 * page), with its query and fragment, or `null` for another origin or a
 * same-origin URL outside this instance.
 */
export function appPathOf(
  url: string | URL,
  page: string = window.location.href,
): string | null {
  let resolved: URL
  try {
    resolved = new URL(url, page)
  } catch {
    return null
  }
  if (resolved.origin !== new URL(page).origin) {
    return null
  }
  return appPath(`${resolved.pathname}${resolved.search}${resolved.hash}`)
}

/** {@link appPathOf} without the query and fragment. */
export function appPathnameOf(
  url: string | URL,
  page: string = window.location.href,
): string | null {
  const path = appPathOf(url, page)
  return path === null ? null : path.replace(/[?#].*$/s, '')
}

/** The app path the address bar shows now, or `null` outside the base. */
export function currentAppPath(): string | null {
  return appPathOf(window.location.href)
}

/** {@link currentAppPath} without the query and fragment. */
export function currentAppPathname(): string | null {
  return appPathnameOf(window.location.href)
}

/**
 * Go to `path`, an app path, from outside a component: a click handler that
 * has to finish some work first, or the OAuth return.
 *
 * It is a history entry plus the `popstate` the router listens for, which is
 * how the router learns of it. A component uses `useLocation().route()`
 * instead, which does the same through the router directly.
 */
export function navigate(
  path: string,
  { replace = false }: { replace?: boolean } = {},
): void {
  if (!isAppPath(path)) {
    refuse('navigate', path)
    return
  }
  const url = appUrl(path)
  if (replace) {
    window.history.replaceState(null, '', url)
  } else {
    window.history.pushState(null, '', url)
  }
  window.dispatchEvent(new PopStateEvent('popstate'))
}

/** The browser's Back, for the Android button (`back-dismiss.ts`). */
export function goBack(): void {
  window.history.back()
}

/**
 * A page loaded at an address outside the base (the server browsed directly,
 * which serves the app at every path) is moved under it, keeping its path,
 * query and fragment: `/rooms/!x:y?via=a` becomes `/axon/rooms/!x:y?via=a`.
 *
 * `replaceState`, not a navigation: the server never redirects between the
 * two forms (ADR 0144 § 2), and the page is already the right one. Run before
 * the first render, so the router, the OAuth callback check and every
 * `?param` read see the moved address. Returns whether it moved anything.
 */
export function moveIntoBase(): boolean {
  const base = appBase()
  if (base === '/' || currentAppPath() !== null) {
    return false
  }
  const { pathname, search, hash } = window.location
  window.history.replaceState(
    window.history.state,
    '',
    `${base}${pathname}${search}${hash}`,
  )
  return true
}

/**
 * The location context with the base taken out, re-provided inside preact-iso's
 * own `LocationProvider` (ADR 0144 § 4):
 *
 * - `url` and `path` are app paths, so `<Route path="/settings">` and every
 *   `location.path` comparison stay as they are;
 * - `route(path, replace)` takes an app path and adds the base, so
 *   `route('/privacy')` goes to `/axon/privacy` from any page. Anything else is
 *   refused, not guessed at.
 *
 * A link click reaches preact-iso's own reducer as the full URL (in-app links
 * are absolute, built with {@link appUrl}), never through this `route`; the
 * `url` and `path` here take the base off it like any other location.
 */
function BaseLocation({ children }: { children?: ComponentChildren }): VNode {
  const outer = useLocation()
  const value = useMemo(() => {
    const url = appPath(outer.url) ?? outer.url
    const parsed = new URL(url, 'http://app.invalid')
    return {
      ...outer,
      url,
      path: parsed.pathname.replace(/\/+$/g, '') || '/',
      route: (path: string, replace?: boolean) => {
        if (!isAppPath(path)) {
          refuse('route', path)
          return
        }
        outer.route(appUrl(path), replace)
      },
    }
  }, [outer])
  return h(LocationProvider.ctx.Provider, { value }, children) as VNode
}

/**
 * preact-iso's `LocationProvider`, scoped to this instance and speaking app
 * paths. The scope keeps the router from intercepting a click on a
 * same-origin link to another instance on the origin.
 *
 * At the root the scope matches every href, which is what no scope does. It is
 * still given, because preact-iso keeps the scope in a module variable that a
 * provider without one leaves as it was: a provider mounted under a base would
 * otherwise go on scoping every later one (tests mount several per module).
 */
/** A scope with no effect: `test` is true for any href (no `g`, no state). */
const EVERY_HREF = /(?:)/

export function BaseLocationProvider({
  children,
}: {
  children?: ComponentChildren
}): VNode {
  const base = appBase()
  return h(
    LocationProvider,
    { scope: base === '/' ? EVERY_HREF : appBaseHref() },
    h(BaseLocation, null, children),
  ) as VNode
}

/**
 * `storage` with every key suffixed for this base: `axon.token` is stored as
 * `axon.token@/axon` (ADR 0144 § 5). `key()` and `length` see only this
 * instance's keys, and `clear()` removes only them.
 */
export function namespacedStorage(storage: Storage, suffix: string): Storage {
  if (suffix === '') {
    return storage
  }
  const own = (): string[] => {
    const keys: string[] = []
    for (let i = 0; i < storage.length; i++) {
      const key = storage.key(i)
      if (key !== null && key.endsWith(suffix)) {
        keys.push(key)
      }
    }
    return keys
  }
  return {
    get length() {
      return own().length
    },
    key: (index: number) => own()[index]?.slice(0, -suffix.length) ?? null,
    getItem: (key: string) => storage.getItem(`${key}${suffix}`),
    setItem: (key: string, value: string) =>
      storage.setItem(`${key}${suffix}`, value),
    removeItem: (key: string) => storage.removeItem(`${key}${suffix}`),
    clear: () => {
      for (const key of own()) {
        storage.removeItem(key)
      }
    },
  }
}

/**
 * `storage` namespaced to this instance, if it is a working `Storage`. One
 * that is not (missing, or a stub without methods) comes back as it is, so a
 * caller's own check (`typeof storage.getItem === 'function'`) still sees it.
 * A wrapper always has the methods, and would pass that check under a base
 * while failing at the root.
 */
function instanceStorage(storage: Storage): Storage {
  if (typeof storage?.getItem !== 'function') {
    return storage
  }
  return namespacedStorage(storage, basePathStorageSuffix(appBase()))
}

/**
 * This instance's `localStorage`. At the root it is `window.localStorage`
 * itself, so nothing moves. Like `window.localStorage`, it throws where the
 * browser refuses storage, and callers already handle that.
 */
export function appLocalStorage(): Storage {
  return instanceStorage(window.localStorage)
}

/** This instance's `sessionStorage`; see {@link appLocalStorage}. */
export function appSessionStorage(): Storage {
  return instanceStorage(window.sessionStorage)
}

/** The IndexedDB factory, or `undefined` where the browser has none. */
export function appIndexedDb(): IDBFactory | undefined {
  return globalThis.indexedDB
}

/** This instance's durable cache database (ADR 0085): `axon-cache@/axon`. */
export function appCacheDatabaseName(): string {
  return basePathCacheDatabase(appBase())
}
