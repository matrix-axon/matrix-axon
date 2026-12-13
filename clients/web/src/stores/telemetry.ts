import type { CacheArea, CacheStore } from './cache-store'

/**
 * Durable performance telemetry (follow-up to the room-open instrumentation).
 *
 * The readout it feeds exists because iOS Safari has no on-device console, so
 * numbers are read off a screen recording (ADR 0077). That works, but only
 * when someone is *watching*: the slow load this was built to characterise has
 * never once happened while a screen recording was running. Persisting the
 * summaries removes that requirement — the next bad load is captured whether
 * or not anyone noticed it.
 */

const AREA: CacheArea = 'meta'
const KEY = 'telemetry.v1'

/** Bumped when the record below changes shape incompatibly. */
const RECORD_VERSION = 1

/** Sessions retained. Each is a handful of lines; this is days of use. */
const SESSION_LIMIT = 20

/** Entries kept per session, so one pathological session cannot grow forever. */
const ENTRY_LIMIT = 200

/**
 * The marks that reach disk, as an explicit allow-list of *names*.
 *
 * Every one of these is a reduced summary: numbers, plus a few enumerated
 * strings (`phase`, `via`, `nav`, `pending`, `outcome`, `stage`, `kind`,
 * `detail`, `ver`, `why`) and a route shape whose ids are already collapsed by
 * `shortRoute`. None carries an identifier.
 *
 * The raw mark stream very much does — `room-page:initial-load-effect` carries
 * `accountId` and `roomId`, and both `room-list:navigate-to-room` and
 * `room-row:hydrate-preview` carry a room key. Persisting those would build a
 * durable record of which rooms were opened and when, which is a new category
 * of data at rest and exactly what ADR 0085's Privacy section exists to
 * refuse. Hence a list of what may be written rather than a list of what may
 * not.
 */
export const PERSISTED_MARKS: readonly string[] = [
  'boot:room-list',
  'boot:room-open',
  'boot:room-open:req',
  'boot:room-open:api',
  'api:deadline',
  'api:failed',
  'api:late',
  // One per room-list preview batch (issue #278): how many rooms it asked
  // for and got, how long it waited and took, its outcome and HTTP status.
  // Counts and timings only; the rooms themselves stay out.
  'room-list:previews',
  // Clipboard writes, successes included: a log of failures alone cannot say
  // which source wins or how often. Source, reason, error name, the page's
  // activation/focus state and hold timing. No text, no ids.
  'copy:ok',
  'copy:failed',
  'copy:native-failed',
  'copy:fallback',
  // The socket's lifecycle, with no detail beyond `reconnect`. Next to an
  // `api:failed` line these say whether the link itself went away or one
  // request failed on a connection that was otherwise up.
  'live:open',
  'live:close',
  // Recovery records trigger, scope, attempt, status and cancellation only.
  'live:recovery',
  'transition:back',
  // The shell transport's counters and which transport they describe
  // (ADR 0127 § 5). Numbers, a reason word and a boolean; no ids.
  'transport:stats',
]

export interface TelemetryEntry {
  /** Milliseconds since this document's navigation start. */
  at: number
  name: string
  detail: Record<string, string | number | boolean | null>
}

export interface TelemetrySession {
  /** Distinguishes documents; not correlated with anything server-side. */
  id: string
  /** Wall clock at session start, so a reader can date a capture. */
  startedAt: number
  /**
   * Which client produced these lines. Absent from sessions written before
   * the field existed.
   */
  context?: TelemetryContext
  entries: TelemetryEntry[]
}

/**
 * What ran, recorded once per session, because the transport decides how
 * every number below it reads.
 *
 * The packaged app and the home-screen web app share an icon, and a capture
 * pasted from the wrong one was diagnosed as the other (2026-09-25). They
 * behave differently in exactly the ways this readout measures. The shell
 * sends `/v1` through its own transport (ADR 0127), so Resource Timing never
 * sees those requests and every `:req` field is empty; the browser sends them through
 * WebKit's own stack, which is where its abort quirks live. `build` settles
 * "was the fix even deployed?" without a second round trip.
 */
export interface TelemetryContext {
  /** `tauri` for the packaged app, `browser` for everything else. */
  shell: 'tauri' | 'browser'
  /**
   * `standalone` for a home-screen web app, `tab` for a browser tab. `null` in
   * the shell, where the question does not apply.
   */
  display: 'standalone' | 'tab' | null
  /** `BUILD_INFO.displayVersion`: the release, plus the build hash when known. */
  build: string
}

interface TelemetryRecord {
  version: number
  sessions: TelemetrySession[]
}

export interface TelemetryStore {
  /** Append one summary mark, if it is on the allow-list. Fire-and-forget. */
  record(name: string, at: number, detail: unknown): void
  /** Every retained session, oldest first. */
  read(): Promise<TelemetrySession[]>
  /** Drop everything this store has written. */
  clear(): Promise<void>
}

/**
 * Values that must never reach disk even from an allow-listed mark.
 *
 * A name allow-list stops a *mark* leaking; it does not stop a field being
 * added to one of these later. Matrix identifiers and UUIDs have distinct
 * shapes, so they can be rejected on sight — the same "mechanism, not a
 * promise" reasoning behind `room-list-cache.ts`'s projection.
 */
const UUID = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/i

/**
 * A sigil opening the value or any path segment of it, written or
 * percent-encoded. A route is a path, and an id one segment into it is as much
 * an id as one at the front: `accounts/{account}/events/%24abc…` reached disk
 * under the start-only check this replaces.
 */
const SIGIL = /(?:^|\/)(?:[!@#$+]|%2[134b]|%40)/i

/*
 * Both checks run on every string field, not only routes, and that is the
 * point: a backstop that trusted a field's name would miss the field nobody
 * vetted. The cost is that a harmless value shaped like an id (an asset path
 * through `@vite`, a note quoting a UUID) is dropped too. No mark writes one
 * today; `route` fields arrive already collapsed by `shortRoute`, which
 * collapses by this same predicate, so a route this drops is a `shortRoute`
 * bug, and `perf.test.ts` is where that shows.
 */

/** True for a value `scrub` drops. `shortRoute` collapses path segments by it. */
export function identifierish(value: string): boolean {
  return SIGIL.test(value) || UUID.test(value)
}

/** Keep numbers, booleans and null; keep strings only if they name nothing. */
export function scrub(
  detail: unknown,
): Record<string, string | number | boolean | null> {
  if (typeof detail !== 'object' || detail === null) {
    return {}
  }
  const safe: Record<string, string | number | boolean | null> = {}
  for (const [key, value] of Object.entries(
    detail as Record<string, unknown>,
  )) {
    if (
      value === null ||
      typeof value === 'number' ||
      typeof value === 'boolean'
    ) {
      safe[key] = value
    } else if (typeof value === 'string' && !identifierish(value)) {
      safe[key] = value
    }
    // Anything else — objects, arrays, an identifier-shaped string — is
    // dropped rather than coerced. A field nobody vetted is not written.
  }
  return safe
}

export interface TelemetryStoreOptions {
  cache: CacheStore
  /** The user's setting, read per call so a toggle takes effect at once. */
  enabled: () => boolean
  /**
   * Injected for tests. The default is a short `Math.random` tag rather than
   * `crypto.randomUUID`, which the comment here used to claim: a session id
   * discriminates one run's entries from another's and is never a secret, and
   * `randomUUID` would additionally throw on an insecure origin (see
   * `random-id.ts`).
   */
  sessionId?: () => string
  now?: () => number
  /** Stamped on this session's header; see `TelemetryContext`. */
  context?: TelemetryContext
}

export function createTelemetryStore({
  cache,
  enabled,
  sessionId = () => Math.random().toString(36).slice(2, 10),
  now = () => Date.now(),
  context,
}: TelemetryStoreOptions): TelemetryStore {
  const session: TelemetrySession = {
    id: sessionId(),
    startedAt: now(),
    ...(context === undefined ? {} : { context }),
    entries: [],
  }
  // Writes are coalesced: a room open emits a summary plus up to four request
  // lines within a frame, and one IndexedDB transaction per line would put
  // storage work on the path being measured.
  let flushing = false
  /**
   * The cache generation these buffered entries belong to.
   *
   * Captured when an entry is *recorded*, not when it is written. A wipe is a
   * privacy barrier, and the entries buffered before it were recorded before
   * the user asked for deletion — reading the generation inside the flush
   * would sample it after the wipe and happily write them back.
   */
  let generation = cache.generation

  /** Discard the buffer if a wipe has happened since it was filled. */
  function wiped(): boolean {
    if (cache.generation === generation) {
      return false
    }
    session.entries = []
    generation = cache.generation
    return true
  }

  function schedule(): void {
    if (flushing) {
      return
    }
    flushing = true
    setTimeout(() => {
      flushing = false
      void flush()
    }, 0)
  }

  async function flush(): Promise<void> {
    if (wiped() || !enabled() || session.entries.length === 0) {
      return
    }
    const record = await load()
    const sessions = record.sessions.filter((each) => each.id !== session.id)
    sessions.push({ ...session, entries: [...session.entries] })
    // Re-checked after the read, not only before it: a wipe that begins inside
    // that await must still win.
    if (wiped()) {
      return
    }
    await cache.write<TelemetryRecord>(AREA, KEY, {
      version: RECORD_VERSION,
      sessions: sessions.slice(-SESSION_LIMIT),
    })
  }

  async function load(): Promise<TelemetryRecord> {
    const record = await cache.read<TelemetryRecord>(AREA, KEY)
    if (
      record === undefined ||
      record === null ||
      typeof record !== 'object' ||
      record.version !== RECORD_VERSION ||
      !Array.isArray(record.sessions)
    ) {
      return { version: RECORD_VERSION, sessions: [] }
    }
    return record
  }

  return {
    record(name, at, detail) {
      if (!enabled() || !PERSISTED_MARKS.includes(name)) {
        return
      }
      wiped()
      session.entries.push({
        at: Math.round(at),
        name,
        detail: scrub(detail),
      })
      if (session.entries.length > ENTRY_LIMIT) {
        session.entries = session.entries.slice(-ENTRY_LIMIT)
      }
      schedule()
    },

    async read() {
      return (await load()).sessions
    },

    async clear() {
      session.entries = []
      await cache.drop(AREA, KEY)
    },
  }
}

/**
 * Render sessions as the plain text a bug report can carry.
 *
 * Deliberately the same shape as the on-screen overlay, so a pasted capture
 * and a screenshotted one read identically and `docs/web-slow-link-measurement.md`
 * describes both.
 */
export function formatTelemetry(sessions: readonly TelemetrySession[]): string {
  if (sessions.length === 0) {
    return 'No telemetry recorded.'
  }
  return sessions
    .map((session) => {
      const header = `# session ${session.id} — ${new Date(session.startedAt).toISOString()}${contextOf(session)}`
      const lines = session.entries.map((entry) => {
        const detail = Object.entries(entry.detail)
          .map(([key, value]) => `${key}=${String(value)}`)
          .join(' ')
        return `${entry.at} ${entry.name}${detail === '' ? '' : ` ${detail}`}`
      })
      return [header, ...lines].join('\n')
    })
    .join('\n\n')
}

/** The header's `shell=… display=… build=…` suffix, or nothing for old sessions. */
function contextOf(session: TelemetrySession): string {
  const context = session.context
  if (context === undefined) {
    return ''
  }
  const display = context.display === null ? '' : ` display=${context.display}`
  return ` shell=${context.shell}${display} build=${context.build}`
}
