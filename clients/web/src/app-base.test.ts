import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { act, cleanup, render } from '@testing-library/preact'
import { h } from 'preact'
import { useLocation } from 'preact-iso'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import {
  BaseLocationProvider,
  absoluteAppUrl,
  appBase,
  appCacheDatabaseName,
  appLocalStorage,
  appPath,
  appPathOf,
  appPathnameOf,
  appSessionStorage,
  appUrl,
  moveIntoBase,
  namespacedStorage,
  navigate,
  setAppBaseForTests,
} from './app-base'
import {
  BasePathError,
  basePathCacheDatabase,
  basePathHref,
  basePathStorageSuffix,
  normaliseBasePath,
} from './base-path'
import { memoryStorage } from './test/memory-storage'

interface Fixture {
  valid: {
    input: string
    canonical: string
    href: string
    storage_suffix: string
    cache_database: string
  }[]
  invalid: { input: string; reason: string }[]
}

// The one fixture every implementation of ADR 0144 § 1 is tested against.
// (jsdom gives `import.meta.url` an http: scheme, so not via a URL.)
const FIXTURE: Fixture = JSON.parse(
  readFileSync(
    resolve(import.meta.dirname, '../../../tests/fixtures/base-path.json'),
    'utf8',
  ),
)

describe('normaliseBasePath (tests/fixtures/base-path.json)', () => {
  it.each(FIXTURE.valid)('$input normalises and derives as listed', (row) => {
    const canonical = normaliseBasePath(row.input)
    expect(canonical).toBe(row.canonical)
    expect(basePathHref(canonical)).toBe(row.href)
    expect(basePathStorageSuffix(canonical)).toBe(row.storage_suffix)
    expect(basePathCacheDatabase(canonical)).toBe(row.cache_database)
    expect(normaliseBasePath(canonical)).toBe(canonical)
  })

  it.each(FIXTURE.invalid)('$input is refused: $reason', (row) => {
    let error: unknown
    try {
      normaliseBasePath(row.input)
    } catch (caught) {
      error = caught
    }
    expect(error).toBeInstanceOf(BasePathError)
    expect((error as BasePathError).reason).toBe(row.reason)
  })
})

/** Put a `<base href>` in the document, as the server's rewrite does. */
function withBaseElement(href: string): () => void {
  const element = document.createElement('base')
  element.href = href
  document.head.prepend(element)
  setAppBaseForTests(null)
  return () => {
    element.remove()
    setAppBaseForTests(null)
  }
}

describe('appBase', () => {
  afterEach(() => setAppBaseForTests(null))

  it('is the root without a <base href>', () => {
    setAppBaseForTests(null)
    expect(appBase()).toBe('/')
  })

  it.each(FIXTURE.valid)(
    'reads $href from the <base href> as $canonical',
    (row) => {
      const remove = withBaseElement(row.href)
      try {
        expect(appBase()).toBe(row.canonical)
        expect(appCacheDatabaseName()).toBe(row.cache_database)
      } finally {
        remove()
      }
    },
  )
})

describe('app paths and URLs', () => {
  afterEach(() => setAppBaseForTests(null))

  it('changes nothing at the root', () => {
    setAppBaseForTests('/')
    expect(appUrl('/settings')).toBe('/settings')
    expect(appUrl('/')).toBe('/')
    expect(appPath('/rooms/dm?user=@a:b')).toBe('/rooms/dm?user=@a:b')
    expect(
      appPathOf('http://localhost:3000/x?y#z', 'http://localhost:3000/'),
    ).toBe('/x?y#z')
  })

  it('adds and removes a base by whole segments', () => {
    setAppBaseForTests('/axon/')
    expect(appUrl('/settings')).toBe('/axon/settings')
    expect(appUrl('/')).toBe('/axon/')
    expect(appUrl('/rooms/dm?user=@a:b#x')).toBe('/axon/rooms/dm?user=@a:b#x')
    expect(absoluteAppUrl('/oauth/callback', 'https://example.com')).toBe(
      'https://example.com/axon/oauth/callback',
    )

    expect(appPath('/axon')).toBe('/')
    expect(appPath('/axon/')).toBe('/')
    expect(appPath('/axon?matrixLink=x')).toBe('/?matrixLink=x')
    expect(appPath('/axon/rooms/!x:y?via=a#e')).toBe('/rooms/!x:y?via=a#e')
    expect(appPath('/axonx/y')).toBeNull()
    expect(appPath('/rooms/x')).toBeNull()
    expect(appPath('rooms')).toBeNull()

    const page = 'https://example.com/axon/rooms/!x:y/'
    expect(appPathOf('/axon/rooms/dm?user=@a:b', page)).toBe(
      '/rooms/dm?user=@a:b',
    )
    expect(appPathnameOf('/axon/rooms/dm?user=@a:b#q', page)).toBe('/rooms/dm')
    expect(appPathOf('settings', 'https://example.com/axon/')).toBe('/settings')
    expect(appPathOf('/rooms/dm', page)).toBeNull()
    expect(appPathOf('https://other.example/axon/x', page)).toBeNull()
  })

  it('refuses anything but an app path', () => {
    setAppBaseForTests('/axon')
    for (const bad of [
      'settings',
      '//evil.example/x',
      '/\\evil',
      'https://x',
    ]) {
      expect(() => appUrl(bad)).toThrow(/app path/)
      expect(() => navigate(bad)).toThrow(/app path/)
    }
  })
})

describe('navigate and moveIntoBase', () => {
  let popstates = 0
  const count = () => popstates++

  beforeEach(() => {
    popstates = 0
    window.addEventListener('popstate', count)
  })
  afterEach(() => {
    window.removeEventListener('popstate', count)
    window.history.replaceState(null, '', '/')
    setAppBaseForTests(null)
  })

  it('pushes or replaces the URL under the base and tells the router', () => {
    setAppBaseForTests('/axon')
    window.history.replaceState(null, '', '/axon/')
    const before = window.history.length
    navigate('/rooms/!x:y?event=$e')
    expect(window.location.pathname).toBe('/axon/rooms/!x:y')
    expect(window.location.search).toBe('?event=$e')
    expect(window.history.length).toBe(before + 1)
    navigate('/settings', { replace: true })
    expect(window.location.pathname).toBe('/axon/settings')
    expect(window.history.length).toBe(before + 1)
    expect(popstates).toBe(2)
  })

  it('moves an out-of-base load under the base, keeping query and fragment', () => {
    setAppBaseForTests('/axon')
    window.history.replaceState(null, '', '/rooms/!x:y?via=example.org#top')
    expect(moveIntoBase()).toBe(true)
    expect(window.location.pathname).toBe('/axon/rooms/!x:y')
    expect(window.location.search).toBe('?via=example.org')
    expect(window.location.hash).toBe('#top')
    expect(moveIntoBase()).toBe(false)

    window.history.replaceState(null, '', '/?matrixLink=matrix%3Ar%2Fx')
    expect(moveIntoBase()).toBe(true)
    expect(`${window.location.pathname}${window.location.search}`).toBe(
      '/axon/?matrixLink=matrix%3Ar%2Fx',
    )
    expect(popstates).toBe(0)
  })

  it('leaves the root alone', () => {
    setAppBaseForTests('/')
    window.history.replaceState(null, '', '/rooms/x')
    expect(moveIntoBase()).toBe(false)
    expect(window.location.pathname).toBe('/rooms/x')
  })
})

describe('BaseLocationProvider', () => {
  let seen: ReturnType<typeof useLocation> | null = null
  function Probe() {
    seen = useLocation()
    return null
  }

  afterEach(() => {
    seen = null
    window.history.replaceState(null, '', '/')
    setAppBaseForTests(null)
  })

  function mount(url: string) {
    window.history.replaceState(null, '', url)
    render(h(BaseLocationProvider, null, h(Probe, null)))
    return () => seen!
  }

  it('hands the router base-less paths', () => {
    setAppBaseForTests('/axon')
    const location = mount('/axon/rooms/!x:y/?thread=$t')
    expect(location().path).toBe('/rooms/!x:y')
    expect(location().url).toBe('/rooms/!x:y/?thread=$t')
    expect(location().query).toEqual({ thread: '$t' })
  })

  it('routes an app path under the base from a nested route', () => {
    setAppBaseForTests('/axon')
    const location = mount('/axon/rooms/!x:y/')
    act(() => location().route('/privacy'))
    expect(window.location.pathname).toBe('/axon/privacy')
    expect(location().path).toBe('/privacy')
    act(() => location().route('/settings', true))
    expect(window.location.pathname).toBe('/axon/settings')
  })

  it("refuses route('privacy')", () => {
    setAppBaseForTests('/axon')
    const location = mount('/axon/rooms/!x:y/')
    expect(() => location().route('privacy')).toThrow(/app path/)
    expect(window.location.pathname).toBe('/axon/rooms/!x:y/')
  })

  it('follows navigate()', () => {
    setAppBaseForTests('/axon')
    const location = mount('/axon/')
    act(() => navigate('/rooms/dm?user=@a:b'))
    expect(location().path).toBe('/rooms/dm')
    expect(location().query).toEqual({ user: '@a:b' })
  })

  it('leaves no scope behind for a provider at the root', () => {
    setAppBaseForTests('/axon')
    mount('/axon/')
    cleanup()
    setAppBaseForTests('/')
    const location = mount('/')
    const link = document.createElement('a')
    link.href = '/settings'
    document.body.append(link)
    try {
      act(() => link.click())
      expect(window.location.pathname).toBe('/settings')
      expect(location().path).toBe('/settings')
    } finally {
      link.remove()
    }
  })

  it('is the stock provider at the root', () => {
    setAppBaseForTests('/')
    const location = mount('/rooms/!x:y?event=$e')
    expect(location().path).toBe('/rooms/!x:y')
    act(() => location().route('/settings'))
    expect(window.location.pathname).toBe('/settings')
  })
})

describe('namespacedStorage', () => {
  it.each(FIXTURE.valid)('keeps $canonical apart from the others', (row) => {
    const shared = memoryStorage({ 'axon.token': 'root' })
    const store = namespacedStorage(shared, row.storage_suffix)
    store.setItem('axon.token', row.canonical)
    expect(store.getItem('axon.token')).toBe(row.canonical)
    expect(shared.getItem(`axon.token${row.storage_suffix}`)).toBe(
      row.canonical,
    )
    if (row.storage_suffix === '') {
      expect(store).toBe(shared)
      return
    }
    expect(shared.getItem('axon.token')).toBe('root')
    expect(store.length).toBe(1)
    expect(store.key(0)).toBe('axon.token')
    store.clear()
    expect(shared.getItem('axon.token')).toBe('root')
    expect(store.getItem('axon.token')).toBeNull()
  })

  it('does not confuse /axon with /apps/axon or /axonx', () => {
    const shared = memoryStorage()
    const axon = namespacedStorage(shared, '@/axon')
    const nested = namespacedStorage(shared, '@/apps/axon')
    const axonx = namespacedStorage(shared, '@/axonx')
    axon.setItem('k', 'axon')
    nested.setItem('k', 'nested')
    axonx.setItem('k', 'axonx')
    expect([axon, nested, axonx].map((s) => s.getItem('k'))).toEqual([
      'axon',
      'nested',
      'axonx',
    ])
    axon.clear()
    expect(axon.getItem('k')).toBeNull()
    expect(nested.getItem('k')).toBe('nested')
    expect(axonx.getItem('k')).toBe('axonx')
  })
})

describe('appLocalStorage and appSessionStorage', () => {
  const real = {
    localStorage: Object.getOwnPropertyDescriptor(window, 'localStorage'),
    sessionStorage: Object.getOwnPropertyDescriptor(window, 'sessionStorage'),
  }
  function give(name: 'localStorage' | 'sessionStorage', value: unknown) {
    Object.defineProperty(window, name, { value, configurable: true })
  }
  afterEach(() => {
    for (const name of ['localStorage', 'sessionStorage'] as const) {
      const descriptor = real[name]
      if (descriptor === undefined) {
        delete (window as unknown as Record<string, unknown>)[name]
      } else {
        Object.defineProperty(window, name, descriptor)
      }
    }
    setAppBaseForTests(null)
  })

  it('namespace a working storage under a base, and hand it back at the root', () => {
    const local = memoryStorage()
    const session = memoryStorage()
    give('localStorage', local)
    give('sessionStorage', session)
    setAppBaseForTests('/')
    expect(appLocalStorage()).toBe(local)
    expect(appSessionStorage()).toBe(session)

    setAppBaseForTests('/axon')
    appLocalStorage().setItem('axon.token', 't')
    appSessionStorage().setItem('axon.oauth.pending', 'p')
    expect(local.getItem('axon.token@/axon')).toBe('t')
    expect(session.getItem('axon.oauth.pending@/axon')).toBe('p')
  })

  it('hand back a storage without methods as it is, at any base', () => {
    const stub = {}
    give('localStorage', stub)
    give('sessionStorage', stub)
    for (const base of ['/', '/axon']) {
      setAppBaseForTests(base)
      expect(appLocalStorage()).toBe(stub)
      expect(appSessionStorage()).toBe(stub)
    }
  })
})

describe('refusal in production', () => {
  afterEach(() => {
    vi.unstubAllEnvs()
    vi.restoreAllMocks()
    setAppBaseForTests(null)
  })

  it('logs and ignores rather than guessing', () => {
    vi.stubEnv('DEV', false)
    const error = vi.spyOn(console, 'error').mockImplementation(() => {})
    setAppBaseForTests('/axon')
    expect(appUrl('settings')).toBe('/axon/')
    window.history.replaceState(null, '', '/axon/x')
    navigate('settings')
    expect(window.location.pathname).toBe('/axon/x')
    expect(error).toHaveBeenCalledTimes(2)
    window.history.replaceState(null, '', '/')
  })
})
