/**
 * The base path rules of ADR 0144 § 1, with no DOM: `vite.config.ts` imports
 * this for the development server, and `app-base.ts` builds on it at run time.
 *
 * One canonical form, `/` or segments with no trailing slash (`/axon`,
 * `/apps/axon`), from which every other spelling is derived by one rule:
 *
 * | Use                        | Base `/`     | Base `/axon`       |
 * | -------------------------- | ------------ | ------------------ |
 * | canonical                  | `/`          | `/axon`            |
 * | `<base href>` form         | `/`          | `/axon/`           |
 * | storage key suffix         | none         | `@/axon`           |
 * | IndexedDB cache database   | `axon-cache` | `axon-cache@/axon` |
 *
 * The server (`crates/axon-core/src/base_path.rs`) and
 * `scripts/relocate-web.sh` implement the same rules. All three are tested
 * against `tests/fixtures/base-path.json`, so they cannot drift.
 */

/** Why an input was refused, as the fixture names it. */
export type BasePathRejection =
  'does not begin with /' | 'empty segment' | 'dot segment' | 'character'

export class BasePathError extends Error {
  readonly input: string
  readonly reason: BasePathRejection

  constructor(input: string, reason: BasePathRejection, detail: string) {
    super(`base path ${JSON.stringify(input)} ${detail}`)
    this.name = 'BasePathError'
    this.input = input
    this.reason = reason
  }
}

/**
 * The one tag a built `index.html` carries for relocation to rewrite, spelled
 * exactly as the server (`crates/axon-api/src/web.rs`) and
 * `scripts/relocate-web.sh` look for it.
 */
export const BASE_MARKER = '<base href="/">'

/** RFC 3986 unreserved characters: nothing here needs escaping anywhere. */
const SEGMENT = /^[A-Za-z0-9\-._~]+$/

/**
 * Validate and normalise a base path, or throw a `BasePathError`.
 *
 * It must begin with `/`; one trailing slash is removed, except from `/`
 * itself. Each segment must be non-empty, must not be `.` or `..`, and may
 * hold only letters, digits and `- . _ ~`.
 */
export function normaliseBasePath(input: string): string {
  if (input === '/') {
    return '/'
  }
  if (!input.startsWith('/')) {
    throw new BasePathError(input, 'does not begin with /', 'must begin with /')
  }
  const rest = input.endsWith('/') ? input.slice(1, -1) : input.slice(1)
  for (const segment of rest.split('/')) {
    if (segment === '') {
      throw new BasePathError(input, 'empty segment', 'has an empty segment')
    }
    if (segment === '.' || segment === '..') {
      throw new BasePathError(input, 'dot segment', 'has a . or .. segment')
    }
    if (!SEGMENT.test(segment)) {
      throw new BasePathError(
        input,
        'character',
        'may use only letters, digits, and - . _ ~ in its segments',
      )
    }
  }
  return `/${rest}`
}

/** The `<base href>` form, which is also Vite's development `base`. */
export function basePathHref(canonical: string): string {
  return canonical === '/' ? '/' : `${canonical}/`
}

/**
 * What every `localStorage` and `sessionStorage` key gets appended: nothing at
 * the root, so no existing key moves, and `@/axon` under a base (ADR 0144 § 5).
 */
export function basePathStorageSuffix(canonical: string): string {
  return canonical === '/' ? '' : `@${canonical}`
}

/** The durable cache's IndexedDB database (ADR 0085) for this base. */
export function basePathCacheDatabase(canonical: string): string {
  return `axon-cache${basePathStorageSuffix(canonical)}`
}

/**
 * The relocation contract (ADR 0144 § 3): the built `index.html` carries
 * exactly one `<base href="/">`, and nothing in it that loads a URL bypasses
 * that tag with a root-absolute path.
 *
 * The server and `relocate-web.sh` both refuse a bundle without the marker,
 * but only when it is moved under a path, so a bundle that lost it would pass
 * every root deployment and every test and break only under a prefix. This
 * fails the build instead. A root-absolute `src` or `href` would load from the
 * origin's root under any base, which is the same failure one tag later.
 *
 * Comments are not loads, so they are not checked for URLs; the marker count
 * includes them, since the server and the script count the same way.
 */
export function checkRelocatableIndex(html: string): string | null {
  const markers = html.split(BASE_MARKER).length - 1
  if (markers !== 1) {
    return `index.html must contain exactly one ${BASE_MARKER}, found ${markers}`
  }
  const rootAbsolute = html
    .replace(BASE_MARKER, '')
    .replace(/<!--.*?-->/gs, '')
    .match(/\s(?:src|href)=["']?\/(?!\/)[^"'\s>]*/g)
  if (rootAbsolute !== null) {
    return (
      'index.html loads root-absolute URLs, which ignore <base>: ' +
      rootAbsolute.map((match) => match.trim()).join(', ')
    )
  }
  return null
}
