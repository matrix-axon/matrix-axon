import { computed, signal, type ReadonlySignal } from '@preact/signals'
import { decodeFrame, HEARTBEAT, type LiveFrame } from '../api/frames'
import type { Recovery } from '../api/recovery'
import { perfMark } from '../perf'
import type { LiveSocket } from '../platform'

/**
 * The live socket's state, surfaced for the connection indicator (M-W6, ADR
 * 0061). `connecting` covers the initial handshake; `live` is an open socket;
 * `reconnecting` is the backoff window after an unexpected drop; `offline` is
 * the resting/torn-down state.
 */
export type ConnectionState = 'connecting' | 'live' | 'reconnecting' | 'offline'

/** A decoded-frame listener; return value ignored. */
export type FrameListener = (frame: LiveFrame) => void

/** First and maximum reconnect backoff, matching the TUI (`clients/tui/src/api.rs`). */
export const INITIAL_BACKOFF_MS = 1000
export const MAX_BACKOFF_MS = 30000
/**
 * Minimum uptime before a connection counts as healthy and resets the
 * backoff. Resetting on `open` alone turned a server that completes the
 * upgrade and then immediately closes (e.g. auth revoked post-handshake)
 * into a permanent 1 s open/close hammer with a gap-fill refetch per cycle.
 */
export const STABLE_CONNECTION_MS = 10000

/**
 * How long the socket may go silent, once the server has proved it heartbeats,
 * before the connection is treated as dead and replaced.
 *
 * A dropped socket normally announces itself: the transport fires `close` and
 * `scheduleReconnect` takes over. A network *handover* does not. When an
 * iPhone moves from WiFi to cell the old connection is left bound to an
 * interface that no longer has a route; neither peer sends a FIN or an RST, so
 * the socket sits in `OPEN` forever, `close` never fires, `connection` still
 * reads `live`, and every consumer waits for frames that cannot arrive. The
 * only thing that distinguishes that from an idle account is that the server's
 * beat stopped landing too.
 *
 * Set well above the server's cadence (`DEFAULT_WS_HEARTBEAT_INTERVAL` in
 * `crates/axon-api/src/state.rs`, 20 s) so an ordinary late beat — a slow link,
 * a busy server, a briefly throttled background tab — is never mistaken for a
 * dead path. Roughly two and a half beats have to go missing.
 */
export const HEARTBEAT_TIMEOUT_MS = 50000

/**
 * How long the page must have been hidden before becoming visible again counts
 * as "the network may have changed under us".
 *
 * `online` covers a handover the page was awake for, but not the common iOS
 * case: the phone switches networks while the app is backgrounded, the webview
 * is frozen so no event is ever delivered, and by the time it thaws
 * `navigator.onLine` has been `true` the whole time. Coming back to the
 * foreground is the only signal left. Brief flicks away are excluded because
 * replacing the socket costs every consumer a gap-fill refetch, and a two
 * second tab switch has not changed anyone's network.
 */
export const REVIVE_AFTER_HIDDEN_MS = 10000

/**
 * Least time between two socket replacements.
 *
 * `online` is not guaranteed to arrive once per network change. A phone at the
 * edge of coverage, handing between towers or between an access point and
 * cell — the situation this whole mechanism exists for — can fire it several
 * times in a few seconds. Each replacement is not free: it tears down a socket
 * that may have just opened, and every one that opens bumps `reconnects`,
 * which costs every timeline and room-list consumer a gap-fill refetch at the
 * exact moment the network is least able to serve one.
 *
 * Short enough that a genuine second change moments later is still caught by
 * the next trigger — the watchdog's window is an order of magnitude longer,
 * and a socket that really is dead has `close` and silence still ahead of it.
 * This coalesces a burst; it does not suppress a signal.
 */
export const REVIVE_COALESCE_MS = 2000

type RecoveryTrigger =
  { reason: 'resume'; hiddenMs: number } | { reason: 'reconnect' }
type RecoveryListener = (recovery: Recovery & RecoveryTrigger) => void

export interface LiveConnection {
  /** The socket state, for the shell's connection indicator (step 4). */
  connection: ReadonlySignal<ConnectionState>
  /**
   * Increments each time the socket re-opens after a drop (never on the first
   * connect). Verification and device state use it to recover missed frames
   * (ADR 0061). Room reads use `onRecovery` to cover mobile resumes too.
   */
  reconnects: ReadonlySignal<number>
  /**
   * Register a decoded-frame listener; returns an unsubscribe. Every listener
   * sees every well-formed frame — consumers self-filter by `type`
   * (`timelineEvent(frame)`, …) and by `account_id`.
   */
  subscribe(listener: FrameListener): () => void
  /** Refresh the mounted views even if a mobile resume never reopens the socket. */
  onRecovery(listener: RecoveryListener): () => void
  /** Open the socket and keep it open (reconnecting on drops). Idempotent. */
  start(): void
  /** Tear the socket down and go `offline`; cancels any pending reconnect. */
  stop(): void
}

export interface LiveConnectionOptions {
  /**
   * Opens an authenticated socket (`openLiveSocket(token, base)` in
   * production). Injected so tests supply a hand-driven fake — jsdom has no
   * `WebSocket`. A factory that throws (e.g. no token) is treated as a failed
   * attempt: it backs off and retries while the connection is wanted.
   *
   * `LiveSocket` rather than `WebSocket`: this module only ever attaches the
   * four handlers and calls `close()`, and a packaged build's socket is opened
   * in the shell rather than by the webview (ADR 0102 § 2). A real `WebSocket`
   * satisfies it structurally.
   */
  socketFactory: () => LiveSocket
  /** Refresh visible rooms even on short app switches on mobile. */
  mobile?: boolean
  /**
   * Where `online` is observed, and the clock the hidden-for measurement uses.
   * Injected so tests can drive a network change without a real browser; the
   * defaults are the globals.
   */
  window?: Pick<Window, 'addEventListener' | 'removeEventListener'>
  /** Where `visibilitychange` is observed, and what reports the hidden state. */
  document?: Pick<
    Document,
    'addEventListener' | 'removeEventListener' | 'hidden'
  >
  /** Injected for the hidden-for threshold; `Date.now` in production. */
  now?: () => number
}

/**
 * The single `/v1/ws` connection for the whole instance (M-W6, ADR 0061): the
 * bus is global and frames carry `account_id`, so one socket serves every
 * account (ADR 0020). It owns the socket, decodes each frame once, and fans it
 * out to registered listeners — the central router that keeps new frame kinds
 * off the transport path.
 *
 * On an unexpected drop it reconnects with exponential backoff (1 s → 30 s,
 * matching the TUI), resetting the delay once a connection stays up for
 * `STABLE_CONNECTION_MS`. Because the bus
 * has no resume cursor, a reconnect can only signal that frames may have been
 * missed — consumers watch `reconnects` and re-read (gap-fill).
 *
 * A `close` is not the only way a socket dies, though, and on a phone it is
 * not even the common one. Three further triggers replace the socket outright
 * (`revive`), because after a network handover the transport reports an open
 * connection that can no longer carry anything:
 *
 * - `online`, for a handover the page was awake to see;
 * - returning to the foreground after `REVIVE_AFTER_HIDDEN_MS`, for the
 *   handover that happened while the webview was frozen and delivered no
 *   event at all;
 * - `HEARTBEAT_TIMEOUT_MS` of silence once the server has shown it heartbeats,
 *   for everything neither of those catches.
 *
 * Each of those takes the same path as a real drop, `reconnects` included, so
 * the gap-fill consumers already implement is what repairs the stale state.
 */
export function createLiveConnection(
  options: LiveConnectionOptions,
): LiveConnection {
  const win = options.window ?? window
  const doc = options.document ?? document
  const clock = options.now ?? (() => Date.now())

  const connection = signal<ConnectionState>('offline')
  const reconnects = signal(0)
  const listeners = new Set<FrameListener>()

  let socket: LiveSocket | null = null
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null
  let backoffMs = INITIAL_BACKOFF_MS
  /** When the current socket opened, for the stable-uptime backoff reset. */
  let openedAtMs: number | null = null
  /** True once any socket has opened this session — distinguishes reconnect. */
  let everConnected = false
  /**
   * The last message `socketFactory` threw, so a permanent failure is reported
   * once instead of on every retry. Cleared on a successful open, so a fault
   * that recurs after a good connection is reported again.
   */
  let lastFactoryError: string | null = null
  /** True between `start()` and `stop()` — whether a connection is wanted. */
  let wanted = false
  /**
   * The silence watchdog. Non-null exactly when it is armed, which is also how
   * this knows whether the current socket's server has ever beaten: only a
   * heartbeat arms it (`noteTraffic`), and every path that abandons a socket
   * disarms it. One handle rather than a handle plus a parallel boolean, so
   * there is no second piece of state to keep in step.
   *
   * Staying disarmed until the server proves it beats is what makes this client
   * safe against a server that never does — it must not be force-reconnected
   * every window. That matters because the two halves ship separately.
   */
  let heartbeatTimer: ReturnType<typeof setTimeout> | null = null
  /** When the page went hidden, for the `REVIVE_AFTER_HIDDEN_MS` threshold. */
  let hiddenAt: number | null = null
  /** When the socket was last replaced, for `REVIVE_COALESCE_MS`. */
  let lastReviveAt: number | null = null

  // A quick reconnect can do both reads. If the handshake stalls, the HTTP
  // path still runs. A later open must cover the intervening gap as well.
  const resumeDelayMs = 150
  let resumeTimer: ReturnType<typeof setTimeout> | null = null
  const recoveries = new Map<RecoveryListener, AbortController | null>()

  function cancelRecovery() {
    if (resumeTimer !== null) clearTimeout(resumeTimer)
    resumeTimer = null
    for (const controller of recoveries.values()) controller?.abort()
  }

  function recover(trigger: RecoveryTrigger) {
    cancelRecovery()
    for (const listener of recoveries.keys()) {
      const controller = new AbortController()
      recoveries.set(listener, controller)
      try {
        listener({ ...trigger, signal: controller.signal })
      } catch {
        // As for frame dispatch, one consumer must not stop the others.
        console.warn('live connection: recovery listener failed')
      }
    }
  }

  function dispatch(frame: LiveFrame): void {
    for (const listener of listeners) {
      // One misbehaving listener must not starve the others or drop the frame.
      try {
        listener(frame)
      } catch {
        // Swallow: a consumer bug is not the transport's problem.
      }
    }
  }

  /** Stop the silence watchdog; it re-arms on the next heartbeat. */
  function disarmWatchdog(): void {
    if (heartbeatTimer !== null) {
      clearTimeout(heartbeatTimer)
      heartbeatTimer = null
    }
  }

  /**
   * Note that something arrived from the server.
   *
   * *Any* frame proves the path is alive and pushes the deadline out — a busy
   * room keeps the socket healthy without waiting on a beat. Only a heartbeat
   * may *arm* the watchdog, though: until one has landed, this client has no
   * evidence the server sends them, and arming on ordinary traffic would make
   * a quiet hour on a pre-heartbeat server look identical to a dead link.
   */
  function noteTraffic(type: string | null): void {
    // Unarmed and this is not a beat: the server has not shown it beats, so
    // silence still proves nothing and there is no deadline to push out.
    if (heartbeatTimer === null && type !== HEARTBEAT) {
      return
    }
    disarmWatchdog()
    heartbeatTimer = setTimeout(() => {
      heartbeatTimer = null
      console.warn(
        'live connection: no server heartbeat for',
        `${HEARTBEAT_TIMEOUT_MS}ms — replacing the socket`,
      )
      revive()
    }, HEARTBEAT_TIMEOUT_MS)
  }

  /** Detach and close a socket without letting its `close` drive the state. */
  function discard(closing: LiveSocket | null): void {
    if (closing === null) {
      return
    }
    closing.onclose = null
    closing.onmessage = null
    closing.onopen = null
    closing.onerror = null
    closing.close()
  }

  /**
   * Replace the socket now, on the suspicion that the one we have is dead.
   *
   * The three callers — `online`, a long-hidden page coming back, and the
   * silence watchdog — share a problem the transport cannot report: after a
   * network handover the socket is still `OPEN` and still useless. `readyState`
   * is no help, so this does not consult it; it closes whatever is there and
   * opens a fresh one unconditionally.
   *
   * `everConnected` is deliberately left alone, so the new socket's `open`
   * bumps `reconnects` and every consumer gap-fills (ADR 0061) — which is the
   * actual repair. The backoff is reset because an external event arriving is
   * new information, not another failed attempt.
   */
  function revive(): void {
    if (!wanted) {
      return
    }
    // A burst of triggers is one network change, not several — see
    // `REVIVE_COALESCE_MS`. Measured from the last replacement rather than
    // debounced with a timer, so the *first* event in a burst acts at once and
    // the rest are dropped; delaying the first would be the wrong trade for a
    // client that is trying to get back online.
    const at = clock()
    if (lastReviveAt !== null && at - lastReviveAt < REVIVE_COALESCE_MS) {
      return
    }
    lastReviveAt = at
    disarmWatchdog()
    if (socket !== null) {
      perfMark('live:close')
    }
    const closing = socket
    socket = null
    openedAtMs = null
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer)
      reconnectTimer = null
    }
    backoffMs = INITIAL_BACKOFF_MS
    connection.value = 'connecting'
    discard(closing)
    openSocket()
  }

  const onOnline = () => {
    revive()
  }

  const onVisibilityChange = () => {
    if (doc.hidden) {
      if (options.mobile) cancelRecovery()
      hiddenAt = clock()
      return
    }
    if (hiddenAt === null) return
    const awayFor = clock() - hiddenAt
    if (options.mobile) {
      resumeTimer = setTimeout(
        () => recover({ reason: 'resume', hiddenMs: awayFor }),
        resumeDelayMs,
      )
    }
    hiddenAt = null
    if (awayFor >= REVIVE_AFTER_HIDDEN_MS) {
      revive()
    }
  }

  /** Back off, then reconnect — as long as a connection is still wanted. */
  function scheduleReconnect(): void {
    if (!wanted) {
      connection.value = 'offline'
      return
    }
    connection.value = 'reconnecting'
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null
      openSocket()
    }, backoffMs)
    backoffMs = Math.min(backoffMs * 2, MAX_BACKOFF_MS)
  }

  function openSocket(): void {
    // A closed socket keeps its handlers (the stale-close check below needs
    // them), so a frame landing after its `close` can leave a watchdog armed
    // for a socket that no longer exists. Clearing it here means no timer ever
    // outlives the socket that armed it and fires into this one's window.
    disarmWatchdog()
    let opened: LiveSocket
    try {
      opened = options.socketFactory()
    } catch (error) {
      // No socket to attach to: treat as a failed attempt and back off.
      //
      // But say so once. Two very different things arrive here — "no token
      // yet", which is ordinary and resolves itself at sign-in, and "this base
      // URL cannot produce a websocket URL", which is a configuration error
      // that will never resolve. Both used to be swallowed, so the second
      // presented as a permanent "reconnecting" with nothing anywhere to say
      // why; `api/ws.ts` throws a description of exactly that case and had
      // nowhere to put it.
      //
      // Logged once per distinct message rather than on every attempt,
      // because the retry loop is unbounded and would otherwise turn a real
      // diagnostic into scroll.
      const message = error instanceof Error ? error.message : String(error)
      if (message !== lastFactoryError) {
        lastFactoryError = message
        console.warn('live connection: could not open a socket —', message)
      }
      socket = null
      scheduleReconnect()
      return
    }
    lastFactoryError = null
    socket = opened
    opened.onopen = () => {
      openedAtMs = Date.now()
      // The room-open readout counts these: a reconnect mid-open re-issues
      // the room's head load (ADR 0061 gap-fill).
      perfMark('live:open', { reconnect: everConnected })
      if (everConnected) {
        reconnects.value += 1
        recover({ reason: 'reconnect' })
      }
      everConnected = true
      connection.value = 'live'
    }
    opened.onmessage = (event) => {
      if (typeof event.data !== 'string') {
        return
      }
      const frame = decodeFrame(event.data)
      // Before the null check: a frame this client cannot parse is still proof
      // that the connection carries bytes, which is all the watchdog asks.
      noteTraffic(frame?.type ?? null)
      if (frame === null || frame.type === HEARTBEAT) {
        return
      }
      dispatch(frame)
    }
    opened.onclose = () => {
      // Ignore a stale socket's close (one replaced by stop() or a reconnect).
      if (socket === opened) {
        perfMark('live:close')
        disarmWatchdog()
        // Only a connection that stayed up counts as recovery; an
        // accept-then-close cycle keeps growing the backoff.
        if (
          openedAtMs !== null &&
          Date.now() - openedAtMs >= STABLE_CONNECTION_MS
        ) {
          backoffMs = INITIAL_BACKOFF_MS
        }
        openedAtMs = null
        socket = null
        scheduleReconnect()
      }
    }
    // A failed connection fires `error` then `close`; the close handler drives
    // the transition, so `error` needs no separate handling here.
    opened.onerror = () => {}
  }

  function start(): void {
    if (wanted) {
      return
    }
    wanted = true
    everConnected = false
    backoffMs = INITIAL_BACKOFF_MS
    hiddenAt = doc.hidden ? clock() : null
    // Bound to the socket's own lifetime rather than mounted by a component:
    // these exist to repair *this* socket, and a listener outliving it would
    // revive a connection nobody wants.
    win.addEventListener('online', onOnline)
    doc.addEventListener('visibilitychange', onVisibilityChange)
    connection.value = 'connecting'
    openSocket()
  }

  function stop(): void {
    wanted = false
    cancelRecovery()
    everConnected = false
    backoffMs = INITIAL_BACKOFF_MS
    hiddenAt = null
    lastReviveAt = null
    win.removeEventListener('online', onOnline)
    doc.removeEventListener('visibilitychange', onVisibilityChange)
    disarmWatchdog()
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer)
      reconnectTimer = null
    }
    const closing = socket
    socket = null
    connection.value = 'offline'
    discard(closing)
  }

  return {
    connection: computed(() => connection.value),
    reconnects: computed(() => reconnects.value),
    onRecovery(listener) {
      recoveries.set(listener, null)
      return () => {
        recoveries.get(listener)?.abort()
        recoveries.delete(listener)
      }
    },
    subscribe(listener) {
      listeners.add(listener)
      return () => listeners.delete(listener)
    },
    start,
    stop,
  }
}
