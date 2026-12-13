import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { createMemoryCacheStore, type CacheStore } from './cache-store'
import {
  createTelemetryStore,
  formatTelemetry,
  scrub,
  type TelemetryStore,
} from './telemetry'

/** Let the coalesced write land. */
const flushed = () => new Promise((resolve) => setTimeout(resolve, 0))

describe('telemetry store', () => {
  let cache: CacheStore
  let store: TelemetryStore
  let enabled: boolean

  beforeEach(() => {
    cache = createMemoryCacheStore()
    enabled = true
    store = createTelemetryStore({
      cache,
      enabled: () => enabled,
      sessionId: () => 'session-one',
      now: () => 1_700_000_000_000,
    })
  })
  afterEach(() => {
    vi.restoreAllMocks()
  })

  it('keeps the summary marks and nothing else', async () => {
    store.record('boot:room-open', 1200, { rows: 1160, net: 1158 })
    // The raw stream carries identifiers; only the reduced summaries may be
    // written. A name allow-list is the mechanism, not a promise about intent.
    store.record('room-page:initial-load-effect', 30, {
      accountId: 'a',
      roomId: '!secret:hs',
    })
    store.record('room-row:hydrate-preview', 40, { key: '!secret:hs' })
    await flushed()

    const [session] = await store.read()
    expect(session.entries.map((entry) => entry.name)).toEqual([
      'boot:room-open',
    ])
  })

  it("keeps the shell transport's counters and failure words", async () => {
    // The field readings ADR 0127 is judged by, on a phone with no console.
    store.record('transport:stats', 10, {
      why: 'resume',
      conn: 2,
      sent: 40,
    })
    store.record('live:recovery', 15, {
      reason: 'resume',
      scope: 'room',
      attempt: 2,
      status: 200,
    })
    store.record('api:failed', 20, {
      route: 'accounts',
      kind: 'tls',
      detail: 'UnknownIssuer',
      ver: null,
    })
    await flushed()

    const [session] = await store.read()
    expect(session.entries.map((entry) => [entry.name, entry.detail])).toEqual([
      ['transport:stats', { why: 'resume', conn: 2, sent: 40 }],
      [
        'live:recovery',
        { reason: 'resume', scope: 'room', attempt: 2, status: 200 },
      ],
      [
        'api:failed',
        { route: 'accounts', kind: 'tls', detail: 'UnknownIssuer', ver: null },
      ],
    ])
  })

  it('drops an identifier-shaped value even from an allowed mark', async () => {
    // The allow-list stops a *mark* leaking; it cannot stop a field being
    // added to one of the four later. Matrix ids and UUIDs have distinct
    // shapes, so they are refused on sight.
    store.record('boot:room-open', 100, {
      rows: 5,
      roomId: '!added:later.example',
      accountId: '2b1e5f0a-1c3d-4e5f-8a9b-0c1d2e3f4a5b',
      user: '@someone:hs',
      phase: 'settled',
    })
    await flushed()

    const [session] = await store.read()
    expect(session.entries[0].detail).toEqual({ rows: 5, phase: 'settled' })
  })

  it('keeps the collapsed route shape, which names nothing', async () => {
    // `shortRoute` has already replaced the ids, so this must survive — an
    // over-strict scrub would silently empty the most useful line.
    store.record('boot:room-open:req', 100, {
      route: 'accounts/{account}/rooms/{id}/timeline',
      total: 1340,
      gzip: true,
      proto: 'h2',
    })
    await flushed()

    const [session] = await store.read()
    expect(session.entries[0].detail.route).toBe(
      'accounts/{account}/rooms/{id}/timeline',
    )
    expect(session.entries[0].detail.proto).toBe('h2')
  })

  it('writes nothing at all while the setting is off', async () => {
    enabled = false
    store.record('boot:room-open', 100, { rows: 5 })
    await flushed()

    expect(await store.read()).toEqual([])
  })

  it('survives a session that never stops recording', async () => {
    for (let index = 0; index < 260; index += 1) {
      store.record('boot:room-open', index, { rows: index })
    }
    await flushed()

    const [session] = await store.read()
    expect(session.entries).toHaveLength(200)
    // The newest are what a reader wants; the oldest are what gets dropped.
    expect(session.entries[199].detail.rows).toBe(259)
  })

  it('loses to a wipe that lands while it is writing', async () => {
    // Same rule the room-list cache applies: a privacy barrier must beat a
    // write already on its way, not lose to it.
    store.record('boot:room-open', 100, { rows: 5 })
    void cache.clear()
    await flushed()

    expect(await store.read()).toEqual([])
  })

  it('keeps other sessions when a new one writes', async () => {
    store.record('boot:room-open', 100, { rows: 5 })
    await flushed()

    const second = createTelemetryStore({
      cache,
      enabled: () => true,
      sessionId: () => 'session-two',
      now: () => 1_700_000_001_000,
    })
    second.record('boot:room-list', 200, { saved: 519 })
    await flushed()

    const sessions = await second.read()
    expect(sessions.map((each) => each.id)).toEqual([
      'session-one',
      'session-two',
    ])
  })
})

describe('scrub', () => {
  it('refuses anything that is not a vetted scalar', () => {
    expect(
      scrub({
        n: 1,
        b: true,
        nul: null,
        ok: 'settled',
        room: '!a:b',
        user: '@a:b',
        alias: '#a:b',
        event: '$abc',
        nested: { a: 1 },
        list: [1, 2],
      }),
    ).toEqual({ n: 1, b: true, nul: null, ok: 'settled' })
  })

  it('refuses an id anywhere in a path, written or percent-encoded', () => {
    expect(
      scrub({
        event: 'accounts/{account}/events/%24liYxpRqhUAwbDy',
        user: 'accounts/{account}/users/%40alice%3Ahs/profile',
        room: 'accounts/{account}/rooms/!a:b/timeline',
        uuid: 'devices/6b53f7f0-0000-4000-8000-000000000001/state',
        route: 'accounts/{account}/rooms/{id}/timeline',
        // A `+` inside a value is not a sigil; only one opening a segment is.
        pending: 'members+threads',
      }),
    ).toEqual({
      route: 'accounts/{account}/rooms/{id}/timeline',
      pending: 'members+threads',
    })
  })

  it('drops an id-shaped string whatever field it is in', () => {
    // Fail closed: the backstop cannot tell a route from a note, so a
    // harmless value shaped like an id goes too. Losing a field is the price
    // of never writing an id through one nobody vetted.
    expect(
      scrub({
        asset: 'node_modules/@vite/client',
        note: 'build 6b53f7f0-0000-4000-8000-000000000001',
        kept: 'node_modules/vite/client',
      }),
    ).toEqual({ kept: 'node_modules/vite/client' })
  })

  it('tolerates a mark with no detail', () => {
    expect(scrub(undefined)).toEqual({})
    expect(scrub(null)).toEqual({})
  })
})

describe('formatTelemetry', () => {
  it('renders the same shape the overlay shows', () => {
    const text = formatTelemetry([
      {
        id: 'abc',
        startedAt: 1_700_000_000_000,
        entries: [
          {
            at: 1230,
            name: 'boot:room-list',
            detail: { saved: 519, rows: 688 },
          },
        ],
      },
    ])
    expect(text).toContain('# session abc')
    expect(text).toContain('1230 boot:room-list saved=519 rows=688')
  })

  /**
   * The packaged app and the home-screen web app share an icon, and a capture
   * from one was once diagnosed as the other. The header is where that is
   * settled, so it has to survive the round trip through storage.
   */
  it('names the client that wrote the session', async () => {
    const cache = createMemoryCacheStore()
    const store = createTelemetryStore({
      cache,
      enabled: () => true,
      sessionId: () => 'abc',
      now: () => 1_700_000_000_000,
      context: {
        shell: 'browser',
        display: 'standalone',
        build: '0.1.1+d3adb33',
      },
    })
    store.record('boot:room-open', 100, { rows: 5 })
    await flushed()

    const text = formatTelemetry(await store.read())
    expect(text.split('\n')[0]).toBe(
      '# session abc — 2023-11-14T22:13:20.000Z shell=browser display=standalone build=0.1.1+d3adb33',
    )
  })

  it('leaves display out in the shell, where it means nothing', () => {
    const text = formatTelemetry([
      {
        id: 'abc',
        startedAt: 1_700_000_000_000,
        context: { shell: 'tauri', display: null, build: '0.1.1' },
        entries: [],
      },
    ])
    expect(text).toBe(
      '# session abc — 2023-11-14T22:13:20.000Z shell=tauri build=0.1.1',
    )
  })

  it('still reads a session written before the header named its client', () => {
    const text = formatTelemetry([
      { id: 'abc', startedAt: 1_700_000_000_000, entries: [] },
    ])
    expect(text).toBe('# session abc — 2023-11-14T22:13:20.000Z')
  })

  it('says so plainly when there is nothing recorded', () => {
    expect(formatTelemetry([])).toBe('No telemetry recorded.')
  })
})
