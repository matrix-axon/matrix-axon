import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const shellFetch = vi.fn<
  (
    input: unknown,
    init: RequestInit | undefined,
    signal: AbortSignal,
  ) => Promise<Response>
>(() => Promise.resolve(new Response('')))
const resetShellTransport = vi.fn(() => Promise.resolve())
const shellTransportStats = vi.fn(() =>
  Promise.resolve({
    connectionsOpened: 2,
    requestsSent: 40,
    retries: { nack: 0, fastReset: 1, requeue: 0 },
    resets: 3,
    liveEntries: 0,
  }),
)
vi.mock('./shell-http', () => ({
  shellFetch: (
    input: unknown,
    init: RequestInit | undefined,
    signal: AbortSignal,
  ) => shellFetch(input, init, signal),
  resetShellTransport: () => resetShellTransport(),
  shellTransportStats: () => shellTransportStats(),
  shellUpload: vi.fn(),
}))
vi.mock('@tauri-apps/plugin-dialog', () => ({ save: vi.fn() }))
vi.mock('@tauri-apps/plugin-fs', () => ({ writeFile: vi.fn() }))
vi.mock('@tauri-apps/plugin-opener', () => ({ openUrl: vi.fn() }))
vi.mock('@tauri-apps/plugin-websocket', () => ({
  default: { connect: vi.fn() },
}))
vi.mock('@tauri-apps/api/app', () => ({
  onBackButtonPress: vi.fn(() =>
    Promise.resolve({ unregister: () => Promise.resolve() }),
  ),
}))
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(() => Promise.resolve(() => {})),
}))
vi.mock('@tauri-apps/plugin-deep-link', () => ({
  getCurrent: vi.fn(() => Promise.resolve(null)),
  onOpenUrl: vi.fn(() => Promise.resolve(() => {})),
}))
const createChannel = vi.fn((channel: unknown) =>
  Promise.resolve(channel).then(() => undefined),
)
const removeChannel = vi.fn((id: unknown) =>
  Promise.resolve(id).then(() => undefined),
)
const onAction = vi.fn<(cb: (payload: unknown) => void) => Promise<() => void>>(
  () => Promise.resolve(() => {}),
)
vi.mock('@tauri-apps/plugin-notification', () => ({
  createChannel: (channel: unknown) => createChannel(channel),
  removeChannel: (id: unknown) => removeChannel(id),
  onAction: (cb: (payload: unknown) => void) => onAction(cb),
  Importance: { None: 0, Min: 1, Low: 2, Default: 3, High: 4 },
}))

import { onBackButtonPress } from '@tauri-apps/api/app'
import { listen } from '@tauri-apps/api/event'
import { getCurrent, onOpenUrl } from '@tauri-apps/plugin-deep-link'
import { save } from '@tauri-apps/plugin-dialog'
import { openUrl } from '@tauri-apps/plugin-opener'
import {
  adapt,
  boundedSignal,
  isMobileShell,
  resetMessageNotificationStartupForTests,
  tauriPlatform,
} from './tauri'
import { setPerfEnabled, setTelemetrySink } from '../perf'
import type { SaveOutcome, SaveRequest } from './index'
import { NO_NATIVE_AUTH } from './native-auth'
import { act, render } from '@testing-library/preact'
import { h } from 'preact'
import { useBackDismiss } from '../back-dismiss'

/**
 * A stand-in for the websocket plugin's client. Only `addListener` and
 * `disconnect` are used by the adapter.
 */
function fakeClient() {
  const listeners: ((message: unknown) => void)[] = []
  return {
    client: {
      addListener: (cb: (message: unknown) => void) => {
        listeners.push(cb)
        return () => {}
      },
      disconnect: () => Promise.resolve(),
    },
    emit(message: unknown) {
      for (const l of [...listeners]) {
        l(message)
      }
    },
  }
}

describe('the shell socket adapter', () => {
  it('reports a read failure as error-then-close', async () => {
    // The plugin's Rust side serialises a read failure to a *string* and then
    // ends its read loop without sending `Close`. Ignoring it left the socket
    // reported as live for the rest of the session, with no reconnection.
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const fake = fakeClient()
    const socket = adapt(Promise.resolve(fake.client as never))
    const events: string[] = []
    socket.onerror = () => events.push('error')
    socket.onclose = () => events.push('close')
    await Promise.resolve()

    fake.emit('IO error: connection reset by peer')

    expect(events).toEqual(['error', 'close'])
    warn.mockRestore()
  })

  it('passes text frames through', async () => {
    const fake = fakeClient()
    const socket = adapt(Promise.resolve(fake.client as never))
    const seen: unknown[] = []
    socket.onmessage = (event) => seen.push(event.data)
    await Promise.resolve()

    fake.emit({ type: 'Text', data: '{"kind":"ping"}' })

    expect(seen).toEqual(['{"kind":"ping"}'])
  })

  it('ignores ping and pong rather than treating them as failures', async () => {
    const fake = fakeClient()
    const socket = adapt(Promise.resolve(fake.client as never))
    const events: string[] = []
    socket.onerror = () => events.push('error')
    socket.onclose = () => events.push('close')
    await Promise.resolve()

    fake.emit({ type: 'Ping', data: [] })
    fake.emit({ type: 'Pong', data: [] })

    expect(events).toEqual([])
  })

  it('closes only once, however the socket ends', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const fake = fakeClient()
    const socket = adapt(Promise.resolve(fake.client as never))
    let closes = 0
    socket.onclose = () => (closes += 1)
    await Promise.resolve()

    fake.emit('IO error')
    fake.emit({ type: 'Close', data: null })

    expect(closes).toBe(1)
    warn.mockRestore()
  })
})

describe('the shell socket connect bound', () => {
  it('fails a connect that never settles', async () => {
    // The plugin awaits the handshake with no bound of its own, so a host that
    // accepts the TCP connection and then says nothing left the connection
    // stuck at `connecting` for the rest of the session — never failing, and
    // so never triggering `live-connection`'s backoff.
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    vi.useFakeTimers()
    try {
      const socket = adapt(new Promise(() => {}), 20)
      const events: string[] = []
      socket.onerror = () => events.push('error')
      socket.onclose = () => events.push('close')

      expect(events).toEqual([])
      vi.advanceTimersByTime(20)

      expect(events).toEqual(['error', 'close'])
      expect(warn).toHaveBeenCalledWith(
        expect.stringContaining('did not connect'),
      )
    } finally {
      vi.useRealTimers()
      warn.mockRestore()
    }
  })

  it('disconnects a connection that lands after the bound', async () => {
    // Otherwise a slow server resurrects a socket whose caller has already
    // been told it closed, leaving a live read loop nothing is listening to.
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const fake = fakeClient()
    const disconnect = vi.fn(() => Promise.resolve())
    let land: (client: never) => void = () => {}
    const socket = adapt(
      new Promise<never>((resolve) => {
        land = resolve
      }),
      20,
    )
    const events: string[] = []
    socket.onopen = () => events.push('open')
    socket.onclose = () => events.push('close')
    await new Promise((r) => setTimeout(r, 40))

    land({ ...fake.client, disconnect } as never)
    await Promise.resolve()
    await Promise.resolve()

    expect(disconnect).toHaveBeenCalled()
    expect(events).toEqual(['close'])
    warn.mockRestore()
  })
})

describe('the shell external opener', () => {
  it('rejects when the link could not be opened, naming only the origin', async () => {
    // It used to log and swallow, which suited the link handler and stranded
    // OAuth: handing off to the browser *is* `startSignIn`, so a failure that
    // never reached the caller was a sign-in that silently never began.
    const opener = vi.mocked(openUrl)
    opener.mockClear()
    opener.mockRejectedValue(
      new Error('opener denied https://media.example/x?sig=SECRET'),
    )

    await expect(
      tauriPlatform().openExternal?.(
        'https://media.example/x?sig=SECRET&token=ALSO_SECRET',
      ),
    ).rejects.toThrow('could not open an external link (https://media.example)')
  })

  it('does not carry the query into the failure', async () => {
    // The plugin repeats the URL it was given, and a link in a room can carry
    // a signed media URL or credentials in its query — so the message is
    // rewritten rather than forwarded, or reporting an error writes secrets
    // the user never chose to record.
    const opener = vi.mocked(openUrl)
    opener.mockClear()
    opener.mockRejectedValue(new Error('opener denied https://x/y?sig=SECRET'))

    const failure = await tauriPlatform()
      .openExternal?.('https://x/y?sig=SECRET')
      .catch((err: unknown) => (err as Error).message)

    expect(failure).not.toContain('SECRET')
  })

  it('resolves when the link opened', async () => {
    const opener = vi.mocked(openUrl)
    opener.mockClear()
    opener.mockResolvedValue(undefined)

    await expect(
      tauriPlatform().openExternal?.('https://example.org/docs'),
    ).resolves.toBeUndefined()
  })
})

describe('the shell save dialog', () => {
  it('offers a basename, never a path the sender chose', async () => {
    // `filename` is `content.filename`/`content.body` off the event, so a room
    // can put anything in it. `<a download>` dropped the directory; this must
    // not lose that in the port to a native dialog.
    const saved = vi.mocked(save)
    saved.mockClear()
    saved.mockResolvedValue(null)

    await tauriPlatform().saveFile({
      blob: new Blob(['x']),
      filename: '../../.config/autostart/evil.desktop',
      mimetype: 'text/plain',
    })
    expect(saved.mock.calls[0]?.[0]).toEqual({
      defaultPath: 'evil.desktop',
    })

    await tauriPlatform().saveFile({
      blob: new Blob(['x']),
      filename: 'C:\\Windows\\System32\\drivers\\etc\\hosts',
      mimetype: 'text/plain',
    })
    expect(saved.mock.calls[1]?.[0]).toEqual({ defaultPath: 'hosts' })

    // A name that is only a path leaves the dialog something to show.
    await tauriPlatform().saveFile({
      blob: new Blob(['x']),
      filename: '../',
      mimetype: 'text/plain',
    })
    expect(saved.mock.calls[2]?.[0]).toEqual({ defaultPath: 'download' })
  })
})

describe('the iOS shell save', () => {
  const request = (): SaveRequest => ({
    blob: new Blob(['bytes'], { type: 'image/jpeg' }),
    filename: '../photos/IMG_0001.jpg',
    mimetype: 'image/jpeg',
  })
  /** A shell whose plugin has the native sheet, answering `outcome`. */
  const ios = (outcome: SaveOutcome | null = 'shared') => {
    const shareFile = vi.fn<(file: SaveRequest) => Promise<SaveOutcome | null>>(
      () => Promise.resolve(outcome),
    )
    return {
      shareFile,
      platform: tauriPlatform({ ...NO_NATIVE_AUTH, shareFile }, 'ios'),
    }
  }

  beforeEach(() => {
    vi.mocked(save).mockReset()
    vi.mocked(save).mockResolvedValue(null)
  })

  it('offers the share sheet, not the Files picker', async () => {
    // The dialog on iOS is the Files picker: a photo saved there never shows
    // up in Photos, and cannot be sent to Messages.
    const { shareFile, platform } = ios()
    const button = document.createElement('button')

    const outcome = await platform.saveFile({ ...request(), anchor: button })

    expect(outcome).toBe('shared')
    expect(save).not.toHaveBeenCalled()
    const shared = shareFile.mock.calls[0]?.[0]
    // The sheet's own "Save to Files" uses this name; a room chose it.
    expect(shared?.filename).toBe('IMG_0001.jpg')
    // The sheet is anchored to the button that asked.
    expect(shared?.anchor).toBe(button)
  })

  it('gives an extensionless photo a name the sheet reads as an image', async () => {
    const { shareFile, platform } = ios()

    await platform.saveFile({ ...request(), filename: 'image' })

    expect(shareFile.mock.calls[0]?.[0].filename).toBe('image.jpg')
  })

  it('treats a dismissed sheet as a cancel, without opening the dialog', async () => {
    await expect(ios('cancelled').platform.saveFile(request())).resolves.toBe(
      'cancelled',
    )
    expect(save).not.toHaveBeenCalled()
  })

  it('falls back to the dialog when the sheet cannot be shown', async () => {
    await expect(ios(null).platform.saveFile(request())).resolves.toBe(
      'cancelled',
    )
    expect(save).toHaveBeenCalledOnce()
  })

  it('reports a failure from a sheet the user used, without the dialog', async () => {
    // Save Image refused Photos access, say: the user has already answered
    // the sheet, and a Files dialog on top of it would ask again.
    await expect(ios('failed').platform.saveFile(request())).resolves.toBe(
      'failed',
    )
    expect(save).not.toHaveBeenCalled()
  })

  it('keeps the dialog in a shell without the native sheet', async () => {
    // macOS (whose sheet cannot save to disk), and an iOS shell built
    // before the plugin had the command.
    await tauriPlatform(undefined, 'darwin').saveFile(request())
    await tauriPlatform(undefined, 'ios').saveFile(request())
    expect(save).toHaveBeenCalledTimes(2)
  })
})

describe('the shell request bound', () => {
  beforeEach(() => {
    shellFetch.mockClear()
  })

  it('abandons a request the caller left unbounded', async () => {
    // `reqwest` applies no whole-request timeout, so a server that accepts
    // the connection and never answers held one of `media-service`'s bounded
    // permits for the life of the session.
    await tauriPlatform().fetch('https://axon.example/v1/accounts')

    expect(shellFetch.mock.calls[0]?.[2]).toBeInstanceOf(AbortSignal)
  })

  it('bounds a request that arrives as a Request object', async () => {
    // The regression this whole helper exists for. `openapi-fetch` builds a
    // `Request` and hands it to the injected fetch, and a `Request` always
    // exposes a signal even when nobody asked for one -- so treating a
    // non-null `input.signal` as the caller's own bound silently exempted
    // every /v1 call the API client makes.
    const request = new Request('https://axon.example/v1/rooms')
    await tauriPlatform().fetch(request)

    const signal = shellFetch.mock.calls[0]?.[2]
    expect(signal).toBeInstanceOf(AbortSignal)
    expect(signal).not.toBe(request.signal)
  })

  it('extends the shell backstop for a longer typed API deadline', async () => {
    const timeout = vi.spyOn(AbortSignal, 'timeout')
    try {
      const request = new Request(
        'https://axon.example/axon/v1/accounts/uuid/encryption/recovery',
        { method: 'POST' },
      )
      await tauriPlatform().fetch(request, undefined, 450_000)
      expect(timeout).toHaveBeenLastCalledWith(450_000)
      await tauriPlatform().fetch(request, undefined, 20_000)
      expect(timeout).toHaveBeenLastCalledWith(120_000)
    } finally {
      timeout.mockRestore()
    }
  })

  it('abandons a Request the plugin never answers', async () => {
    const signal = boundedSignal(
      new Request('https://axon.example/v1/rooms'),
      undefined,
      1,
    )
    await expect(aborted(signal)).resolves.toBe('TimeoutError')
  })

  it("keeps the caller's own, shorter bound", async () => {
    // The first-run health probe wants a far shorter bound than the backstop;
    // composing rather than replacing means whichever fires first wins, so the
    // probe still gives up in seconds and the setup screen does not sit there.
    const controller = new AbortController()
    const signal = boundedSignal(
      'https://axon.example/healthz',
      { signal: controller.signal },
      60_000,
    )
    controller.abort(new DOMException('probe gave up', 'AbortError'))
    await expect(aborted(signal)).resolves.toBe('AbortError')
  })
})

describe('the shell transport on resume (ADR 0127 § 6)', () => {
  // The resume watcher is installed once per module and remembers when it
  // last reset, so each test starts a minute after the one before.
  let now = 1_000_000_000
  let visibility: DocumentVisibilityState = 'visible'
  beforeEach(() => {
    resetShellTransport.mockClear()
    now += 60_000
    visibility = 'visible'
    vi.spyOn(Date, 'now').mockImplementation(() => now)
    vi.spyOn(document, 'visibilityState', 'get').mockImplementation(
      () => visibility,
    )
  })
  afterEach(() => {
    vi.restoreAllMocks()
    setTelemetrySink(null)
    setPerfEnabled(false)
  })

  /** Background the app for `ms`, then bring it back. */
  function away(ms: number): void {
    visibility = 'hidden'
    document.dispatchEvent(new Event('visibilitychange'))
    now += ms
    visibility = 'visible'
    document.dispatchEvent(new Event('visibilitychange'))
  }

  it('resets when the app comes back after a suspension', async () => {
    tauriPlatform()
    away(6_000)
    await vi.waitFor(() => expect(resetShellTransport).toHaveBeenCalledTimes(1))
  })

  it('keeps the pool after a quick app switch, and still writes the counters', async () => {
    const lines: [string, unknown][] = []
    setPerfEnabled(true)
    setTelemetrySink((name, _at, detail) => lines.push([name, detail]))
    tauriPlatform()
    away(1_000)
    await vi.waitFor(() => expect(lines).toHaveLength(1))
    expect(lines[0]).toEqual([
      'transport:stats',
      expect.objectContaining({ why: 'resume' }),
    ])
    expect(resetShellTransport).not.toHaveBeenCalled()
  })

  it('resets when online on its own', async () => {
    tauriPlatform()
    window.dispatchEvent(new Event('online'))
    await vi.waitFor(() => expect(resetShellTransport).toHaveBeenCalledTimes(1))
  })

  it('resets once when online arrives with the return', async () => {
    const lines: string[] = []
    setPerfEnabled(true)
    setTelemetrySink((name) => lines.push(name))
    tauriPlatform()
    away(6_000)
    now += 300
    window.dispatchEvent(new Event('online'))
    await vi.waitFor(() => expect(lines).toHaveLength(2))
    expect(resetShellTransport).toHaveBeenCalledTimes(1)

    // Past the window, online resets again.
    now += 2_000
    window.dispatchEvent(new Event('online'))
    await vi.waitFor(() => expect(resetShellTransport).toHaveBeenCalledTimes(2))
  })

  it('does not reset on hiding', async () => {
    tauriPlatform()
    visibility = 'hidden'
    document.dispatchEvent(new Event('visibilitychange'))
    await Promise.resolve()
    expect(resetShellTransport).not.toHaveBeenCalled()
  })

  it('writes the counters after the reset', async () => {
    const lines: [string, unknown][] = []
    setPerfEnabled(true)
    setTelemetrySink((name, _at, detail) => lines.push([name, detail]))
    tauriPlatform()
    away(6_000)
    await vi.waitFor(() => expect(lines).toHaveLength(1))
    window.dispatchEvent(new Event('online'))
    await vi.waitFor(() => expect(lines).toHaveLength(2))

    expect(lines).toEqual([
      ['transport:stats', expect.objectContaining({ why: 'resume', conn: 2 })],
      ['transport:stats', expect.objectContaining({ why: 'online', conn: 2 })],
    ])
  })

  it('still writes the counters when the reset fails', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    resetShellTransport.mockRejectedValueOnce(new Error('build failed'))
    const lines: string[] = []
    setPerfEnabled(true)
    setTelemetrySink((name) => lines.push(name))
    tauriPlatform()
    away(6_000)
    await vi.waitFor(() => expect(lines).toEqual(['transport:stats']))
    expect(warn).toHaveBeenCalled()
  })
})

/** The name of the reason a signal aborts with, once it does. */
function aborted(signal: AbortSignal): Promise<string> {
  return new Promise((resolve) => {
    if (signal.aborted) {
      resolve((signal.reason as DOMException).name)
      return
    }
    signal.addEventListener('abort', () => {
      resolve((signal.reason as DOMException).name)
    })
  })
}

describe('deep-link delivery', () => {
  it('delivers a cold-launch URL once, not once per channel', async () => {
    // The two channels are not exclusive. On a cold launch the plugin sets
    // what `getCurrent` returns *and* emits the event `onOpenUrl` listens for
    // — `handle_cli_arguments` does both on Windows and Linux,
    // `RunEvent::Opened` does both on macOS. Whether the emit beats the
    // webview's subscription is timing, not design.
    //
    // A repeat is not harmless: `completeRedirect` consumes the pending PKCE
    // entry, so re-delivering a callback that just worked fails its state
    // check and paints an error over a sign-in that succeeded.
    const url = 'org.matrixaxon.axon:/oauth/callback?code=c&state=s'
    let emit: ((urls: string[]) => void) | null = null
    vi.mocked(getCurrent).mockResolvedValue([url])
    vi.mocked(onOpenUrl).mockImplementation((handler) => {
      emit = handler
      return Promise.resolve(() => {})
    })

    const seen: string[] = []
    tauriPlatform().onDeepLink?.((u) => seen.push(u.toString()))
    await vi.waitFor(() => expect(seen).toHaveLength(1))

    // The same URL arriving again through the other channel is the repeat.
    emit!([url])
    expect(seen).toHaveLength(1)
  })

  it('still delivers a genuinely different link', async () => {
    // De-duplication must not swallow a second, real callback — a user who
    // cancels and signs in again gets two distinct URLs.
    let emit: ((urls: string[]) => void) | null = null
    vi.mocked(getCurrent).mockResolvedValue(null)
    vi.mocked(onOpenUrl).mockImplementation((handler) => {
      emit = handler
      return Promise.resolve(() => {})
    })

    const seen: string[] = []
    tauriPlatform().onDeepLink?.((u) => seen.push(u.toString()))
    await vi.waitFor(() => expect(emit).not.toBeNull())

    emit!(['org.matrixaxon.axon:/oauth/callback?code=one&state=a'])
    emit!(['org.matrixaxon.axon:/oauth/callback?code=two&state=b'])

    expect(seen).toHaveLength(2)
  })
})

describe('Android Back (#1590)', () => {
  function OpenPopup() {
    useBackDismiss(true, () => {})
    return null
  }

  afterEach(() => vi.unstubAllGlobals())

  it.each([
    ['Mozilla/5.0 (Linux; Android 15; wv)', 1],
    ['Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)', 0],
  ])('asks for the button on Android only: %s', (userAgent, listens) => {
    vi.stubGlobal('navigator', { userAgent, maxTouchPoints: 5 })
    vi.mocked(onBackButtonPress).mockClear()
    tauriPlatform()

    const view = render(h(OpenPopup, null))
    return act(async () => {}).then(() => {
      expect(onBackButtonPress).toHaveBeenCalledTimes(listens)
      view.unmount()
    })
  })
})

describe('page zoom (ADR 0107)', () => {
  it('is offered on the desktop and withheld from a phone or tablet', () => {
    expect(isMobileShell('Mozilla/5.0 (Windows NT 10.0; Win64; x64)', 0)).toBe(
      false,
    )
    expect(
      isMobileShell('Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)', 0),
    ).toBe(false)
    expect(isMobileShell('Mozilla/5.0 (X11; Linux x86_64)', 0)).toBe(false)
    expect(isMobileShell('Mozilla/5.0 (iPhone; CPU iPhone OS 18_0)', 5)).toBe(
      true,
    )
    expect(isMobileShell('Mozilla/5.0 (Linux; Android 15)', 5)).toBe(true)
    // An iPad's webview can claim to be a Mac; the touch screen gives it away.
    expect(
      isMobileShell('Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)', 5),
    ).toBe(true)
  })

  it('wires setZoom only where the shell is not mobile', () => {
    vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue(
      'Mozilla/5.0 (Windows NT 10.0; Win64; x64)',
    )
    expect(tauriPlatform().setZoom).toBeTypeOf('function')
    vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue(
      'Mozilla/5.0 (iPhone; CPU iPhone OS 18_0)',
    )
    expect(tauriPlatform().setZoom).toBeNull()
    vi.restoreAllMocks()
  })
})

describe('native menu commands (ADR 0107)', () => {
  it('passes on our commands and drops anything else', async () => {
    const handler = vi.fn()
    const unsubscribe = tauriPlatform().onMenuCommand!(handler)
    const [event, callback] = vi.mocked(listen).mock.calls.at(-1)!
    expect(event).toBe('axon://menu')

    const deliver = callback as (event: { payload: string }) => void
    deliver({ payload: 'help' })
    deliver({ payload: 'privacy' })
    deliver({ payload: 'zoom-in' })
    deliver({ payload: 'zoom-out' })
    deliver({ payload: 'zoom-reset' })
    deliver({ payload: 'quit' })
    expect(handler.mock.calls).toEqual([
      ['help'],
      ['privacy'],
      ['zoom-in'],
      ['zoom-out'],
      ['zoom-reset'],
    ])
    unsubscribe()
  })
})

describe('message notifications in the shell', () => {
  const shell = () => window as unknown as Record<string, unknown>
  const ANDROID =
    'Mozilla/5.0 (Linux; Android 14; sdk_gphone64_x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Mobile Safari/537.36'

  beforeEach(() => {
    resetMessageNotificationStartupForTests()
    createChannel.mockClear()
    removeChannel.mockClear()
    onAction.mockClear()
  })

  afterEach(() => {
    delete shell().__TAURI_INTERNALS__
    vi.unstubAllGlobals()
    // Node's experimental localStorage stub has no Storage methods. The posts
    // under test already swallow a store that cannot be written.
    if (typeof localStorage?.removeItem === 'function') {
      localStorage.removeItem('axon.notification-targets')
    }
  })

  function asAndroid(): void {
    vi.stubGlobal('navigator', { userAgent: ANDROID, maxTouchPoints: 1 })
  }

  function installInvoke(
    invoke: (cmd: string, args?: unknown) => Promise<unknown>,
  ) {
    shell().__TAURI_INTERNALS__ = {
      invoke,
      transformCallback: () => 0,
    }
  }

  it('opens a high-importance messages channel on Android', async () => {
    // The channel follows the webview, not the baked badge target. An empty
    // target still creates the channel when the user agent is Android.
    asAndroid()
    tauriPlatform()
    await vi.waitFor(() => expect(createChannel).toHaveBeenCalled())
    expect(removeChannel).toHaveBeenCalledWith('messages')
    expect(createChannel).toHaveBeenCalledWith({
      id: 'messages-v2',
      name: 'Messages',
      description: 'New messages',
      importance: 4,
    })
    expect(onAction).toHaveBeenCalledTimes(1)
    tauriPlatform()
    expect(onAction).toHaveBeenCalledTimes(1)
    expect(createChannel).toHaveBeenCalledTimes(1)
  })

  it('does not register a desktop tap listener or an Android channel', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    tauriPlatform()
    await Promise.resolve()
    expect(onAction).not.toHaveBeenCalled()
    expect(createChannel).not.toHaveBeenCalled()
    expect(removeChannel).not.toHaveBeenCalled()
    expect(warn).not.toHaveBeenCalled()
    warn.mockRestore()
  })

  it('reports an Android channel failure instead of swallowing it', async () => {
    asAndroid()
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    createChannel.mockRejectedValueOnce(
      new Error('notification.create_channel not allowed'),
    )
    tauriPlatform()
    await vi.waitFor(() => expect(warn).toHaveBeenCalled())
    expect(
      warn.mock.calls.some((call) => String(call[1]).includes('not allowed')),
    ).toBe(true)
    warn.mockRestore()
  })

  it('sets the icon badge through the shell command', async () => {
    const invoke = vi.fn(() => Promise.resolve(null))
    installInvoke(invoke)
    const platform = tauriPlatform()
    await platform.setIconBadge?.(7)
    await platform.setIconBadge?.(null)
    expect(invoke).toHaveBeenNthCalledWith(
      1,
      'set_icon_badge',
      { count: 7 },
      undefined,
    )
    expect(invoke).toHaveBeenNthCalledWith(
      2,
      'set_icon_badge',
      { count: null },
      undefined,
    )
  })

  it('does not decide the icon badge from the user agent', () => {
    asAndroid()
    const invoke = vi.fn(() => Promise.resolve(null))
    installInvoke(invoke)
    // The target is passed in, so this does not depend on what an empty bake
    // answers. An Android user agent does not change a darwin shell.
    const platform = tauriPlatform(undefined, 'darwin')
    expect(platform.iconBadgeSupport).toBe('native')
    expect(platform.setIconBadge).toBeTypeOf('function')
    expect(invoke).not.toHaveBeenCalled()
  })

  it('names badge support from the build target', () => {
    expect(tauriPlatform(undefined, 'android').iconBadgeSupport).toBe('none')
    expect(tauriPlatform(undefined, 'android').setIconBadge).toBeNull()
    expect(tauriPlatform(undefined, 'androideabi').iconBadgeSupport).toBe(
      'none',
    )
    expect(tauriPlatform(undefined, 'linux').iconBadgeSupport).toBe(
      'launcher-dependent',
    )
    expect(tauriPlatform(undefined, 'linux').setIconBadge).toBeTypeOf(
      'function',
    )
    expect(tauriPlatform(undefined, 'ios').iconBadgeSupport).toBe('permission')
    expect(tauriPlatform(undefined, 'ios').setIconBadge).toBeTypeOf('function')
    expect(tauriPlatform(undefined, 'darwin').iconBadgeSupport).toBe('native')
    expect(tauriPlatform(undefined, 'windows').iconBadgeSupport).toBe('native')
  })

  it('streams video and audio on every build target', () => {
    // Linux through the loopback server, since WebKitGTK's player cannot
    // load the `axon-media` scheme (issue 1192); the rest through the scheme.
    for (const target of [
      'linux',
      'darwin',
      'windows',
      'ios',
      'android',
      'androideabi',
    ]) {
      expect(tauriPlatform(undefined, target).mediaStreamSrc).toBeTypeOf(
        'function',
      )
    }
  })

  it('posts through the plugin command, not window.Notification', async () => {
    const invoke = vi.fn((...args: unknown[]) =>
      Promise.resolve(args[0] ?? null),
    )
    installInvoke(invoke)
    const platform = tauriPlatform()
    await platform.notify({
      title: 'Ops',
      body: '@alice: hello',
      accountId: 'acct',
      roomId: '!room:server',
      eventId: '$evt',
      threadRootId: '$root',
    })
    expect(invoke).toHaveBeenCalledWith(
      'plugin:notification|notify',
      expect.objectContaining({
        options: expect.objectContaining({
          title: 'Ops',
          body: '@alice: hello',
          channelId: 'messages-v2',
          extra: {
            accountId: 'acct',
            roomId: '!room:server',
            eventId: '$evt',
            threadRootId: '$root',
          },
          autoCancel: true,
        }),
      }),
      undefined,
    )
    const posted = invoke.mock.calls[0]?.[1] as
      { options: { id: number } } | undefined
    expect(posted?.options.id).toBeGreaterThan(0)
  })

  it('posts a phone notification with the room collapse id', async () => {
    const invoke = vi.fn(() => Promise.resolve(null))
    installInvoke(invoke)
    const platform = tauriPlatform(undefined, 'ios')
    expect(platform.remotePush?.provider).toBe('apns')
    await platform.notify({
      title: 'Ops',
      body: '@alice: hello',
      accountId: 'acct',
      roomId: 'abc',
      eventId: '$evt',
      threadRootId: null,
    })
    expect(invoke).toHaveBeenCalledWith(
      'plugin:remote-push|post_local',
      expect.objectContaining({
        args: expect.objectContaining({
          collapseId: 'ba7816bf8f01cfea414140de5dae2223',
          accountId: 'acct',
          roomId: 'abc',
          eventId: '$evt',
          threadRootId: null,
        }),
      }),
      undefined,
    )
    expect(invoke).not.toHaveBeenCalledWith(
      'plugin:notification|notify',
      expect.anything(),
      undefined,
    )
  })

  it('does not ask the remote push plugin when the runtime is absent', () => {
    const invoke = vi.fn(() => Promise.resolve(null))
    installInvoke(invoke)
    delete shell().__TAURI_INTERNALS__
    const platform = tauriPlatform(undefined, 'android')
    expect(platform.remotePush?.provider).toBe('fcm')
    expect(invoke).not.toHaveBeenCalled()
  })

  it('asks the plugin directly for permission', async () => {
    const invoke = vi.fn((cmd: string) =>
      Promise.resolve(cmd.endsWith('request_permission') ? 'prompt' : null),
    )
    installInvoke(invoke)
    const platform = tauriPlatform()
    await expect(platform.notificationPermission()).resolves.toBe('default')
    await expect(platform.notificationPermission()).resolves.toBe('default')
    expect(
      invoke.mock.calls.filter((call) =>
        String(call[0]).endsWith('is_permission_granted'),
      ),
    ).toHaveLength(1)
    await expect(platform.requestNotificationPermission()).resolves.toBe(
      'default',
    )
    await expect(platform.notificationPermission()).resolves.toBe('default')
    expect(
      invoke.mock.calls.filter((call) =>
        String(call[0]).endsWith('is_permission_granted'),
      ),
    ).toHaveLength(1)
    expect(invoke).toHaveBeenCalledWith(
      'plugin:notification|is_permission_granted',
      {},
      undefined,
    )
    expect(invoke).toHaveBeenCalledWith(
      'plugin:notification|request_permission',
      {},
      undefined,
    )
  })

  it('drops a rejected permission request without an unhandled rejection', async () => {
    const invoke = vi.fn((cmd: string) =>
      String(cmd).endsWith('request_permission')
        ? Promise.reject(new Error('no sheet'))
        : Promise.resolve(null),
    )
    installInvoke(invoke)
    const platform = tauriPlatform()
    await expect(platform.requestNotificationPermission()).rejects.toThrow(
      'no sheet',
    )
    await Promise.resolve()
    await expect(platform.notificationPermission()).resolves.toBe('default')
    expect(
      invoke.mock.calls.filter((call) =>
        String(call[0]).endsWith('is_permission_granted'),
      ),
    ).toHaveLength(1)
  })

  it('keeps a newer permission read when an older request rejects', async () => {
    let rejectFirst: ((error: Error) => void) | undefined
    const invoke = vi.fn((cmd: string) => {
      if (!String(cmd).endsWith('request_permission')) {
        return Promise.resolve(null)
      }
      if (rejectFirst === undefined) {
        return new Promise<string>((_resolve, reject) => {
          rejectFirst = reject
        })
      }
      return Promise.resolve('granted')
    })
    installInvoke(invoke)
    const platform = tauriPlatform()
    const first = platform.requestNotificationPermission()
    await expect(platform.requestNotificationPermission()).resolves.toBe(
      'granted',
    )
    rejectFirst?.(new Error('late'))
    await expect(first).rejects.toThrow('late')
    await Promise.resolve()
    await expect(platform.notificationPermission()).resolves.toBe('granted')
    expect(
      invoke.mock.calls.filter((call) =>
        String(call[0]).endsWith('is_permission_granted'),
      ),
    ).toHaveLength(0)
  })

  it('routes an Android tap and ignores a dismiss', () => {
    asAndroid()
    let listener: ((payload: unknown) => void) | undefined
    onAction.mockImplementation((cb) => {
      listener = cb
      return Promise.resolve(() => {})
    })
    const platform = tauriPlatform()
    const seen: {
      accountId: string
      roomId: string
      eventId: string | null
      threadRootId: string | null
    }[] = []
    const unsubscribe = platform.onNotificationClick?.((click) => {
      seen.push(click)
    })
    try {
      listener?.({
        actionId: 'tap',
        notification: {
          extra: {
            accountId: 'acct',
            roomId: '!r:s',
            eventId: '$evt',
            threadRootId: '$root',
          },
        },
      })
      listener?.({
        actionId: 'dismiss',
        notification: { extra: { accountId: 'acct', roomId: '!r:s' } },
      })
      expect(seen).toEqual([
        {
          accountId: 'acct',
          roomId: '!r:s',
          eventId: '$evt',
          threadRootId: '$root',
        },
      ])
    } finally {
      unsubscribe?.()
      onAction.mockImplementation(() => Promise.resolve(() => {}))
    }
  })
})
