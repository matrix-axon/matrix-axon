import { onBackButtonPress } from '@tauri-apps/api/app'
import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import { getCurrentWebview } from '@tauri-apps/api/webview'
import { getCurrent, onOpenUrl } from '@tauri-apps/plugin-deep-link'
import { save } from '@tauri-apps/plugin-dialog'
import { writeFile } from '@tauri-apps/plugin-fs'
import {
  createChannel,
  Importance,
  onAction,
  removeChannel,
} from '@tauri-apps/plugin-notification'
import { openUrl } from '@tauri-apps/plugin-opener'
import WebSocketClient from '@tauri-apps/plugin-websocket'
import { fileFromPath } from '../media/dropped-file'
import { MAX_UPLOAD_BYTES } from '../media/media-service'
import { basename, withMediaExtension } from '../media/filename'
import {
  iconBadgeSupportFor,
  isMenuCommand,
  isMobileShell,
  isTauriRuntime,
} from './index'
import { remotePushFor } from './remote-push'
import { perfMarkTransportStats, setTransportStatsSource } from '../perf'
import {
  resetShellTransport,
  shellFetch,
  shellTransportStats,
  shellUpload,
} from './shell-http'
import type { LiveSocket, Platform, SaveOutcome, SaveRequest } from './index'
import { NO_NATIVE_AUTH, type NativeAuth } from './native-auth'
import { nativeIncomingShare } from './incoming-share'
import { shellLinkPreview } from './link-preview'
import { mediaStreamSrcFor } from './media-stream'
import {
  deliverNotificationClick,
  notificationClickFromPayload,
  notificationPermissionState,
  readNotificationTargets,
  rememberNotificationTarget,
  subscribeNotificationClicks,
  type NotificationPermissionState,
} from './notifications'
import { appLocalStorage } from '../app-base'
import { bindBackButton } from '../back-dismiss'

export { loadNativeAuth } from './native-auth'
export { isMobileShell }

/**
 * The packaged-build platform (ADR 0102 § 2).
 *
 * Both transports run in the shell process rather than the webview, which is
 * the whole point: the page loads from a custom scheme, so a webview `fetch`
 * at the user's server would be a cross-origin request against a server that
 * sends no CORS headers, and a webview reaching a plain-http LAN server from a
 * secure origin would be blocked as mixed content besides. Going through Rust
 * means self-hosters configure nothing and a LAN server just works.
 */

/**
 * How long a shell request may run before it is abandoned.
 *
 * A backstop, not a latency target — generous enough that a large attachment on
 * a slow link finishes, short enough that a blackholed server cannot hold
 * resources for the life of the session. A browser applies its own network
 * timeouts; the shell's transport applies none to a whole request, so
 * without this a request to a host that accepts the connection and never
 * answers simply never settles. `media-service.ts` runs downloads through a
 * bounded permit pool, so
 * such a request does not merely hang itself: it retains a permit, and enough
 * of them stall media for everything else.
 *
 * Uploads do not take it: `upload` ends one that stops moving, not one that is
 * large (ADR 0150 § 3).
 */
const REQUEST_TIMEOUT_MS = 120_000

/**
 * How long to wait for the live socket to connect.
 *
 * Shorter, because this is a handshake rather than a transfer, and because the
 * cost of giving up is small: `live-connection.ts` backs off and retries. With
 * no bound, a blackholed server left the connection reported as `connecting`
 * for the rest of the session, never failing and so never retrying.
 */
const SOCKET_CONNECT_TIMEOUT_MS = 20_000

/**
 * Adapt the plugin's socket to the four handlers `live-connection.ts` uses.
 *
 * The plugin delivers messages through one `addListener` callback and has no
 * DOM events, so the handlers are invoked with synthesized ones. Only `data`
 * is ever read (`typeof event.data === 'string'`), so the rest of a real
 * `MessageEvent` does not need faking.
 *
 * Connecting is async while `new WebSocket()` is not, so this returns the
 * socket object immediately and fires `onopen` once the connection lands —
 * which is the same ordering the DOM gives, where the constructor returns
 * before the handshake completes.
 */
export function adapt(
  connect: Promise<WebSocketClient>,
  timeoutMs: number = SOCKET_CONNECT_TIMEOUT_MS,
): LiveSocket {
  const socket: LiveSocket = {
    onopen: null,
    onmessage: null,
    onclose: null,
    onerror: null,
    close: () => {
      closed = true
      clearTimeout(timer)
      void connect.then((client) => client.disconnect()).catch(() => {})
    },
  }
  let closed = false
  let ended = false

  // The plugin's `connect` awaits the handshake with no bound of its own, so a
  // host that accepts the TCP connection and then says nothing leaves this
  // promise pending forever. `closed` is set alongside the failure so that a
  // connection which does eventually arrive is disconnected by the branch
  // below rather than resurrecting a socket the caller has been told is dead.
  const timer = setTimeout(() => {
    closed = true
    fail(`websocket did not connect within ${String(timeoutMs)}ms`)
  }, timeoutMs)

  /** Close once, whatever ends the socket — `live-connection` backs off on it. */
  function finish(): void {
    if (ended) {
      return
    }
    ended = true
    socket.onclose?.(new CloseEvent('close'))
  }

  /** A fatal condition: error then close, the order the DOM uses. */
  function fail(reason: string): void {
    if (ended) {
      return
    }
    console.warn(reason)
    socket.onerror?.(new Event('error'))
    finish()
  }

  void connect.then(
    (client) => {
      clearTimeout(timer)
      if (closed) {
        void client.disconnect().catch(() => {})
        return
      }
      client.addListener((message) => {
        // The plugin forwards whatever its Rust side puts on the channel. A
        // read failure — a reset connection, a server that went away — arrives
        // as the error *serialised to a string*, and the read loop then ends
        // without sending `Close`. Anything not recognised as a frame is
        // therefore treated as fatal: ignoring it left a dead socket reported
        // as `live` for the rest of the session, with the UI insisting it was
        // connected and no reconnection ever attempted.
        if (
          typeof message !== 'object' ||
          message === null ||
          !('type' in message)
        ) {
          fail(`websocket read failed: ${String(message)}`)
          return
        }
        switch (message.type) {
          case 'Close':
            finish()
            return
          case 'Text':
            socket.onmessage?.(
              new MessageEvent('message', { data: message.data }),
            )
            return
          // Real frames the live protocol does not use (ADR 0020 is
          // server→client text). Not errors; nothing to do with them.
          case 'Binary':
          case 'Ping':
          case 'Pong':
            return
          default:
            // Unreachable per the plugin's declared `Message` union, and that
            // is exactly the assumption being defended: the union describes
            // what the Rust side is *supposed* to send.
            fail(
              `websocket sent an unknown frame: ${String(
                (message as { type?: unknown }).type,
              )}`,
            )
        }
      })
      socket.onopen?.(new Event('open'))
    },
    () => {
      clearTimeout(timer)
      // A failed connection is an error then a close, as the DOM does it —
      // `live-connection.ts` drives its backoff off the close.
      fail('websocket could not connect')
    },
  )

  return socket
}

/**
 * Ask the OS where to put the file, then write it.
 *
 * `<a download>` cannot do this from a custom scheme — the shell has no
 * download manager — so a packaged build that kept the browser path would show
 * a Download button that silently did nothing.
 *
 * `save()` resolves to `null` when the dialog is dismissed, which is a cancel
 * and not a failure: the caller shows an error for `'failed'`, and someone who
 * changed their mind should not see one.
 */
async function saveViaDialog(file: SaveRequest): Promise<SaveOutcome> {
  let path: string | null
  try {
    path = await save({ defaultPath: basename(file.filename) })
  } catch {
    return 'failed'
  }
  if (path === null) {
    return 'cancelled'
  }
  try {
    await writeFile(path, new Uint8Array(await file.blob.arrayBuffer()))
    return 'saved'
  } catch {
    return 'failed'
  }
}

/**
 * iOS and iPadOS: the native share sheet, with the save dialog behind it.
 *
 * The dialog there is the Files picker, so a saved photo lands in Files and
 * never appears in Photos, and there is no way to hand it to Messages. The
 * sheet offers "Save Image", Messages and AirDrop, and "Save to Files" too, so
 * nothing the dialog did is lost.
 *
 * Native (`native-auth`'s `share_file`) rather than `navigator.share`, which
 * was tried first: WebKit gives the page no way to anchor its sheet and pins
 * it to the middle of the screen — floating on iPad, half off-screen on an
 * iOS 26 iPhone — and it needs transient activation a slow fetch outlasts.
 * The dialog runs only when the sheet could not be shown at all.
 *
 * The name is reduced to a basename for the sheet's own "Save to Files", for
 * the reason `saveViaDialog` gives, and given an extension if it lacks one:
 * the sheet offers "Save Image" only for a file it can tell is an image, and
 * only when Info.ios.plist carries `NSPhotoLibraryAddUsageDescription`.
 */
async function shareThenSave(
  file: SaveRequest,
  share: (file: SaveRequest) => Promise<SaveOutcome | null>,
): Promise<SaveOutcome> {
  const outcome = await share({
    ...file,
    filename: withMediaExtension(
      basename(file.filename),
      file.mimetype ?? file.blob.type,
    ),
  })
  // `null` only when the sheet never appeared. A `failed` came from a sheet the
  // user already used, and the dialog on top of it would be a second ask.
  return outcome ?? saveViaDialog(file)
}

function saveWith(
  share: ((file: SaveRequest) => Promise<SaveOutcome | null>) | null,
): (file: SaveRequest) => Promise<SaveOutcome> {
  return share === null ? saveViaDialog : (file) => shareThenSave(file, share)
}

/** `https://host:port` for logging, or a placeholder if it will not parse. */
function originOf(url: string): string {
  try {
    return new URL(url).origin
  } catch {
    return '(unparseable url)'
  }
}

/**
 * The caller's own deadline, if it has one, plus the backstop.
 *
 * Composed rather than chosen. The obvious shape — leave a request alone if it
 * already carries a signal — cannot be written, because there is no way to ask
 * whether a `Request` carries one: `new Request(url)` with no `signal` option
 * still exposes a live `AbortSignal` that simply never fires, so "has a signal"
 * is true of every `Request` ever made. Reading it as consent to skip the
 * backstop exempted the whole openapi-fetch path, which is most of `/v1`, since
 * `openapi-fetch` calls its injected fetch with a `Request` it built itself.
 *
 * Composing needs no such question: whichever bound is shorter aborts first, so
 * the first-run health probe keeps its own few seconds and everything else
 * inherits the backstop.
 */
export function boundedSignal(
  input: RequestInfo | URL,
  init?: RequestInit,
  timeoutMs: number = REQUEST_TIMEOUT_MS,
): AbortSignal {
  const caller =
    init?.signal ?? (input instanceof Request ? input.signal : null)
  const backstop = AbortSignal.timeout(timeoutMs)
  return caller === null || caller === undefined
    ? backstop
    : AbortSignal.any([caller, backstop])
}

/**
 * How this shell identifies itself to the Axon authorization server.
 *
 * `clientId` and `redirectUri` are one registration, not two settings: the
 * server allow-lists URIs per client id, so `axon-desktop` with the browser's
 * callback — or `axon-web` with this one — is an unregistered *pair* and is
 * refused -- the server names which half is wrong, and logs the pair it was
 * sent (#399). The shell previously set
 * only the URI and kept the build-time `axon-web`, which is precisely that.
 *
 * The redirect is a reverse-domain scheme per RFC 8252 § 7.1 and ADR 0102 § 4,
 * not a short `axon:`. A private-use scheme is claimed first-come and
 * unauthenticated on every desktop OS, so a generic one is both easy to collide
 * with and easy to impersonate: any application registering `axon` could
 * receive an authorization code meant for this one (§ 8.4, § 8.6). Single
 * slash, because there is no authority component and `://` would make `oauth`
 * look like a host.
 *
 * It is *not* the scheme the bundle is served from. `APP_SCHEME` in
 * `src-tauri/src/lib.rs` stays `axon`: that is an in-webview protocol handler,
 * never registered with the OS, and takes no part in OAuth.
 *
 * The scheme must also match `plugins.deep-link.desktop.schemes` in
 * `tauri.conf.json`, and the operator's server needs the matching entry:
 *
 * ```toml
 * [[oauth.clients]]
 * client_id = "axon-desktop"
 * redirect_uris = ["org.matrixaxon.axon:/oauth/callback"]
 * ```
 */
const OAUTH_CLIENT = {
  clientId: 'axon-desktop',
  redirectUri: 'org.matrixaxon.axon:/oauth/callback',
}

/**
 * Read the files behind a set of dropped paths.
 *
 * `read_dropped_file` is this app's own command rather than the fs plugin's
 * `readFile`, and that is a deliberate narrowing. A dropped file can be
 * anywhere, so an fs-plugin route would need a scope wide enough to cover the
 * whole filesystem — a standing grant to read any file, held by the webview,
 * for the sake of a gesture. The command instead reads only paths the shell
 * has just seen the user drop on this window, so the grant lasts exactly as
 * long as the drag and covers exactly what was dragged.
 *
 * Sequential, not `Promise.all`: the batch is at most a handful of files
 * (`MAX_BATCH_FILES`), and staging order is the order they are sent in
 * (ADR 0081), so it should be the order the OS listed them.
 *
 * A path that cannot be read is skipped rather than failing the whole drop.
 * Dropping five images should not be lost to one of them being a broken
 * symlink, and the caller reports an empty result honestly.
 *
 * `MAX_UPLOAD_BYTES` goes over the bridge so the shell can refuse an oversized
 * file from its metadata instead of reading it. Staging applies the same limit
 * again on this side, which is the one that reports it to the user; this only
 * avoids spending a multi-gigabyte read to reach that verdict.
 */
async function readDroppedFiles(paths: readonly string[]): Promise<File[]> {
  const files: File[] = []
  for (const path of paths) {
    try {
      const bytes = await invoke<ArrayBuffer>('read_dropped_file', {
        path,
        maxBytes: MAX_UPLOAD_BYTES,
      })
      files.push(fileFromPath(path, bytes))
    } catch (error) {
      console.error('could not read a dropped file', path, error)
    }
  }
  return files
}

/**
 * `native` is what `loadNativeAuth` found: the Keychain and the Apple sheet on
 * iOS, neither anywhere else. Passed in rather than loaded here because loading
 * it is async and this is not; `main.tsx` awaits it before the first render.
 *
 * `shellPlatform` is `TAURI_ENV_PLATFORM` for the target this bundle was built
 * for, baked as `__AXON_TAURI_PLATFORM__`. Tests pass it. Empty is a browser
 * build or vitest; a running shell throws in `main.tsx` before it gets here.
 * The user agent is not a source for the icon badge: an iPad shell is `ios`
 * at build time, even when its webview claims to be a Mac.
 */
export function tauriPlatform(
  native: NativeAuth = NO_NATIVE_AUTH,
  shellPlatform: string = __AXON_TAURI_PLATFORM__,
): Platform {
  const iconBadgeSupport = iconBadgeSupportFor(shellPlatform)
  const remotePush = remotePushFor(shellPlatform)
  watchShellTransport()
  if (remotePush !== null && isTauriRuntime()) {
    // The plugin stores a cold-start wake and also emits it. The listener
    // dedupes those two deliveries. Desktop never reaches this: it has no
    // remote push, and a quit Mac app is not woken.
    remotePush.onWake((click) => {
      deliverNotificationClick(click)
    })
  }
  startMessageNotifications()
  closePopupsOnBack()
  // One read per platform object. A Settings request replaces it, so a grant
  // applies to the next message and a denial does not stick across that request.
  let permissionRead: Promise<NotificationPermissionState> | null = null
  const readPermission = (): Promise<NotificationPermissionState> => {
    if (permissionRead !== null) {
      return permissionRead
    }
    const cached = invoke<boolean | null>(
      'plugin:notification|is_permission_granted',
    )
      .then((granted) => {
        if (granted === true) {
          return 'granted' as const
        }
        if (granted === false) {
          return 'denied' as const
        }
        return 'default' as const
      })
      .catch((error: unknown) => {
        if (permissionRead === cached) {
          permissionRead = null
        }
        throw error
      })
    permissionRead = cached
    return cached
  }
  return {
    secureStorage: native.secureStorage,
    incomingShare: native.secureStorage === null ? null : nativeIncomingShare(),
    // Every shell platform: the plugin carries its own resolver per OS.
    linkPreview: shellLinkPreview,
    appleSignIn: native.appleSignIn,
    // The shell's transport has no whole-request timeout of its own; see
    // `REQUEST_TIMEOUT_MS`. It takes the bounded signal as an argument.
    fetch: (input, init, deadlineMs = 0) =>
      shellFetch(
        input,
        init,
        boundedSignal(input, init, Math.max(REQUEST_TIMEOUT_MS, deadlineMs)),
      ),
    // No backstop: its own watchdog bounds it, by progress (ADR 0150 § 3).
    upload: shellUpload,
    openSocket: (url, token) =>
      adapt(
        // A real `Authorization` header, not the `Sec-WebSocket-Protocol`
        // smuggling a browser is forced into (ADR 0029). This socket is opened
        // outside the webview, so the limitation does not apply — and the
        // header is the branch `crates/axon-api/src/ws.rs` tries first, the
        // same one the TUI uses. The plugin's ConnectionConfig has no
        // `protocols` field anyway; it takes headers.
        WebSocketClient.connect(url, {
          headers: { Authorization: `Bearer ${token}` },
        }),
      ),
    // Only the iOS plugin has the sheet. macOS keeps the dialog: its share
    // sheet has no "save to disk" option, so a file attachment would have
    // nowhere to go.
    saveFile: saveWith(native.shareFile),
    // Hand the link to the user's real browser. Left to itself, an external
    // anchor navigates the *app window* to that page, and the shell has no
    // back button to return with — the app is simply gone until restarted.
    // The failure is returned, not swallowed. It used to be logged here and
    // discarded, which suited the link handler — the click is already
    // `preventDefault`ed, so there is nothing left to fall back to — and
    // stranded OAuth, where handing off to the browser *is* the sign-in and a
    // failure that never reaches the caller is a sign-in that silently never
    // begins. This is also exactly how a mis-scoped capability presents: the
    // opener denies every URL unless its scope says so, and the first version
    // of this granted the command without one.
    //
    // The message is rewritten rather than passed on. A link in a room can
    // carry a signed media URL or credentials in its query, and the plugin's
    // error text repeats the URL it was given — so forwarding it writes
    // secrets a user never chose to record into wherever the caller reports
    // errors. The origin is enough to tell a denied scope from an absent
    // handler, which is all anyone has ever needed from it.
    openExternal: (url) =>
      openUrl(url).catch(() => {
        throw new Error(`could not open an external link (${originOf(url)})`)
      }),
    oauthClient: OAUTH_CLIENT,
    onDeepLink: (handler) => {
      // Delivered once per URL, however many channels report it.
      //
      // The two below are not exclusive: on a cold launch the plugin sets the
      // value `getCurrent` returns *and* emits the event `onOpenUrl` listens
      // for — `handle_cli_arguments` does both on Windows and Linux, and
      // `RunEvent::Opened` does both on macOS. Today the emit happens during
      // plugin setup, before the webview has subscribed, so only `getCurrent`
      // reaches us; that is a matter of timing rather than of design, and
      // `tauri-plugin-single-instance` forwarding a URL into a running process
      // puts a second delivery on the same footing.
      //
      // A repeat is not harmless. `completeRedirect` consumes the pending PKCE
      // entry on success, so re-delivering a callback that just worked fails
      // its state check and paints "OAuth sign-in state did not match" over a
      // sign-in that succeeded a moment earlier — a bug the user cannot act on
      // and we would struggle to reproduce.
      const delivered = new Set<string>()
      const deliver = (raw: string) => {
        if (delivered.has(raw)) {
          return
        }
        delivered.add(raw)
        try {
          handler(new URL(raw))
        } catch {
          // The OS can hand us anything registered to the scheme; a URL we
          // cannot parse is not ours to act on.
        }
      }

      // The URL that *launched* this process, if any. `onOpenUrl` below only
      // reports links that arrive while the app is already up — on Windows and
      // Linux a cold launch carries the URL in argv instead, and the plugin
      // exposes it here rather than replaying it as an event. Without this, a
      // callback that starts the app (rather than returning to a running one)
      // is silently dropped: the app opens on the sign-in screen as if nothing
      // had happened.
      void getCurrent()
        .then((urls) => {
          for (const raw of urls ?? []) {
            deliver(raw)
          }
        })
        .catch(() => {})

      // `onOpenUrl` resolves to its own unlisten function; the subscription is
      // established asynchronously, so unsubscribing has to wait for it rather
      // than race it.
      const ready = onOpenUrl((urls) => {
        for (const raw of urls) {
          deliver(raw)
        }
      })
      return () => {
        void ready.then((unlisten) => unlisten()).catch(() => {})
      }
    },
    onNativeFileDrop: (handler) => {
      // Only ever fires where the shell left its drag-drop handler enabled,
      // which is Linux alone (`src-tauri/src/lib.rs`). Windows and macOS keep
      // the handler disabled so the page's own HTML5 events work — Tauri's own
      // docs require that on Windows — and there this subscription is simply
      // never called, which is why no platform check is needed here.
      const ready = getCurrentWebview().onDragDropEvent((event) => {
        const drag = event.payload
        if (drag.type === 'leave') {
          handler({ kind: 'leave' })
          return
        }
        // Used as-is, *not* run through `toLogical(devicePixelRatio)`, though
        // the payload types it as a physical position. On Linux — the only
        // platform this fires on — the number is what GTK handed wry from its
        // `drag-motion`/`drag-drop` signals (`wry/src/webkitgtk/drag_drop.rs`),
        // and GTK3 widget coordinates are already logical pixels; the runtime
        // wraps them in `PhysicalPosition` without multiplying by the scale
        // factor (`tauri-runtime-wry/src/lib.rs`). Dividing again would land a
        // drop at logical (800, 600) on a 2x display at (400, 300), in a
        // different pane or none, and the first version of this did exactly
        // that — unnoticed because it was only ever exercised at scale 1.
        const { x, y } = drag.position
        if (drag.type !== 'drop') {
          // `enter` and `over` are the same thing to a drop target: the cursor
          // is here, with a file.
          handler({ kind: 'over', x, y })
          return
        }
        // Read on demand and at most once, not eagerly. Every pane with a
        // composer subscribes here — the room and the thread panel at least —
        // and only the one under the cursor wants the bytes; a drop on the
        // sidebar is wanted by none of them. Reading up front would pull every
        // file over IPC once per subscriber and throw most of it away.
        let read: Promise<readonly File[]> | undefined
        handler({
          kind: 'drop',
          x,
          y,
          files: () => (read ??= readDroppedFiles(drag.paths)),
        })
      })
      // The subscription is established asynchronously, so unsubscribing has
      // to wait for it rather than race it.
      return () => {
        void ready.then((unlisten) => unlisten()).catch(() => {})
      }
    },
    // A packaged build has no same-origin API to assume: it must be told.
    defaultApiBaseUrl: null,
    // The CSP cannot list the server's origin in `media-src`, so a ticket
    // URL goes through the shell's `axon-media` scheme (ADR 0139 § 7), or
    // on Linux, whose player cannot load a custom scheme, through the
    // shell's loopback server (`media-stream.ts`).
    mediaStreamSrc: mediaStreamSrcFor(shellPlatform),
    // `dist` is compiled into this binary, so there is nothing for a reload to
    // fetch that is not already running. See the field's own note.
    updatesFromOrigin: false,
    // This *is* the installed app. Nothing to add to a home screen, and the
    // scheme it handles is declared in the bundle, not asked for at runtime.
    browserCanAdoptApp: false,
    // Desktop only: a phone or tablet zooms by pinching, and Tauri documents
    // page zoom as unsupported on iOS and Android.
    setZoom: isMobileShell()
      ? null
      : (factor) => getCurrentWebview().setZoom(factor),
    // Only the macOS shell builds a menu (`app_menu` in src-tauri/src/lib.rs);
    // elsewhere this subscription simply never fires.
    onMenuCommand: (handler) => {
      const ready = listen<string>(MENU_EVENT, (event) => {
        if (isMenuCommand(event.payload)) {
          handler(event.payload)
        }
      })
      // The subscription is established asynchronously, so unsubscribing has
      // to wait for it rather than race it.
      return () => {
        void ready.then((unlisten) => unlisten()).catch(() => {})
      }
    },
    notificationPermission() {
      return readPermission()
    },
    requestNotificationPermission() {
      // The invoke starts before this function awaits anything. iOS and
      // Android only count a permission sheet that begins inside the click.
      const pending = invoke<string>(
        'plugin:notification|request_permission',
      ).then((state) => notificationPermissionState(state))
      // A second chain so a rejection can drop this cache entry. The caller
      // handles `pending`; this one must not reject on its own, and it must
      // not clear a newer read that replaced it.
      const cached = pending.then(
        (state) => state,
        (error: unknown) => {
          if (permissionRead === cached) {
            permissionRead = null
          }
          throw error
        },
      )
      permissionRead = cached
      void cached.catch(() => {})
      return pending
    },
    notify(message) {
      if (remotePush !== null) {
        // The same collapse id as the remote alert, so a local toast and a
        // banner for one room replace each other. The stock plugin's numeric
        // id cannot carry that value.
        return remotePush.postCollapsed(message)
      }
      // Remember the id before the post. An iOS tap returns the id and not
      // `extra`; the map turns it back into a room. Desktop 2.5 ignores both.
      const id = rememberNotificationTarget(appLocalStorage(), {
        accountId: message.accountId,
        roomId: message.roomId,
        eventId: message.eventId,
        threadRootId: message.threadRootId,
      })
      return invoke<void>('plugin:notification|notify', {
        options: {
          id,
          title: message.title,
          body: message.body,
          channelId: MESSAGE_CHANNEL_ID,
          extra: {
            accountId: message.accountId,
            roomId: message.roomId,
            eventId: message.eventId,
            threadRootId: message.threadRootId,
          },
          autoCancel: true,
        },
      })
    },
    onNotificationClick: subscribeNotificationClicks,
    // The notification plugin has no badge command. `set_icon_badge` is the
    // shell's own: Dock, Unity launcher, iOS icon number, or a Windows
    // taskbar overlay. Android (`iconBadgeSupport === 'none'`) has no
    // launcher-badge API here, so the setter is `null` and the page does not
    // call the command. The note Settings shows is the capability, not a
    // guess from the user agent.
    iconBadgeSupport,
    setIconBadge:
      iconBadgeSupport === 'none'
        ? null
        : (count) => invoke('set_icon_badge', { count }),
    remotePush,
  }
}

/**
 * Listen for a tap on the phones, and make sure Android has a channel to
 * post into. Runs once: each call used to register another listener.
 *
 * The shared bus holds a tap that reaches the page before the signed-in
 * shell subscribes. It does not recover one the plugin already fired.
 * Android emits the launch tap inside plugin load, before the page listens,
 * and an iOS cold start drops the event when its in-memory map is empty.
 * Desktop 2.5 does not emit a tap at all — notify-rust drops the payload and
 * the handle — so this does not register a listener there. That registration
 * is also the command desktop rejects, and the rejection is not a failure.
 *
 * An installed macOS build still registers under System Settings, because
 * that happens inside the plugin's own show.
 *
 * `create_channel` exists only on Android. The other targets are not asked.
 * A failure on Android is reported, including an ACL denial: swallowing it
 * left every later post with nowhere to go.
 *
 * High importance is the level a person-to-person message uses: a sound, a
 * banner, and a higher place in the shade. The same channel covers a visible
 * window and a hidden one. The open room is skipped before anything is posted,
 * and only while that window is focused.
 *
 * Android keeps the importance from the first time a channel id is created.
 * The first builds created `messages` at Default, which cannot be raised, so
 * posts use a new id. The old id is deleted so it does not stay behind as a
 * second category.
 */
const MESSAGE_CHANNEL_ID = 'messages-v2'
const RETIRED_MESSAGE_CHANNEL_ID = 'messages'

/**
 * Make Android's Back button close an open pop-up (#1590). Only Android has
 * the button, and `register_listener` is what tells the shell to send it here.
 */
function closePopupsOnBack(): void {
  disconnectBackButton?.()
  disconnectBackButton = isAndroidShell()
    ? bindBackButton(onBackButtonPress)
    : null
}

let disconnectBackButton: (() => void) | null = null

let messageNotificationsStarted = false

/** Tests build the platform more than once. A page does not. */
export function resetMessageNotificationStartupForTests(): void {
  messageNotificationsStarted = false
}

function startMessageNotifications(): void {
  if (messageNotificationsStarted) {
    return
  }
  messageNotificationsStarted = true

  // iOS and Android have `register_listener`. Desktop does not, and calling
  // it logs a rejection on every launch.
  if (isMobileShell()) {
    void onAction((notification) => {
      const click = notificationClickFromPayload(
        notification,
        readNotificationTargets(appLocalStorage()),
      )
      if (click !== null) {
        deliverNotificationClick(click)
      }
    }).catch((error: unknown) => {
      console.warn(
        'could not listen for notification taps',
        errorMessage(error),
      )
    })
  }

  if (!isAndroidShell()) {
    return
  }

  void removeChannel(RETIRED_MESSAGE_CHANNEL_ID).catch((error: unknown) => {
    console.warn(
      'could not remove the retired messages channel',
      errorMessage(error),
    )
  })

  void createChannel({
    id: MESSAGE_CHANNEL_ID,
    name: 'Messages',
    description: 'New messages',
    importance: Importance.High,
  }).catch((error: unknown) => {
    console.warn(
      'could not create the messages notification channel',
      errorMessage(error),
    )
  })
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

/**
 * Channel commands exist only on the Android binary. iOS is a mobile shell
 * and is not.
 *
 * This reads the user agent, not `iconBadgeSupport`. The badge follows the
 * frontend's build target, because an iPad webview can claim to be a Mac.
 * The channel follows the running webview, because a `dist` built without
 * `TAURI_ENV_PLATFORM` can still be embedded in an Android shell, and the
 * plugin command is in that binary. `'none'` means this stack has no
 * launcher badge, not "this process is Android", so the channel must not
 * follow it.
 */
function isAndroidShell(userAgent = navigator.userAgent): boolean {
  return /Android/i.test(userAgent)
}

/**
 * The shell transport's upkeep: a fresh client on resume, and its counters
 * for the readout (ADR 0127 §§ 5–6).
 */
function watchShellTransport(): void {
  setTransportStatsSource(shellTransportStats)
  watchResume()
}

let watchingResume = false

/**
 * How long the page must have been hidden for a return to reset the
 * transport: about when iOS suspends an app it has backgrounded. A shorter
 * absence, an app switch and straight back, keeps the pool.
 */
const RESET_AFTER_HIDDEN_MS = 5_000

/**
 * How soon after one reset another is skipped. A return and `online` often
 * arrive back to back, and the second would discard the connection the
 * first just opened.
 */
const RESET_COALESCE_MS = 2_000

/**
 * Swap in a fresh client when the app comes back to the foreground after a
 * suspension, or the webview says it is online again (ADR 0127 § 6).
 *
 * iOS tears down sockets while an app is suspended, and a WiFi-to-cellular
 * handoff strands connections on the old interface. A pooled connection that
 * died silently still looks open, so the first request after resume would
 * wait on it until a keepalive or the deadline gave up. A reset costs one
 * handshake per resume.
 *
 * Measured with `Date.now()`, since iOS stops `performance.now()` while the
 * app is suspended, which is the absence being measured. The counters are
 * written on every return, reset or not.
 */
function watchResume(): void {
  if (watchingResume) {
    return
  }
  watchingResume = true
  let hiddenAt: number | null = null
  let lastResetAt = -Infinity
  const resume = (why: 'resume' | 'online', wanted: boolean) => {
    const now = Date.now()
    const due = wanted && now - lastResetAt >= RESET_COALESCE_MS
    if (due) {
      lastResetAt = now
    }
    const reset = due ? resetShellTransport() : Promise.resolve()
    void reset
      .catch((error: unknown) => {
        console.warn(
          "could not reset the shell's transport",
          errorMessage(error),
        )
      })
      .then(() => {
        perfMarkTransportStats(why)
      })
  }
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'hidden') {
      hiddenAt = Date.now()
      return
    }
    if (document.visibilityState === 'visible') {
      const away = hiddenAt === null ? 0 : Date.now() - hiddenAt
      hiddenAt = null
      resume('resume', away >= RESET_AFTER_HIDDEN_MS)
    }
  })
  window.addEventListener('online', () => {
    resume('online', true)
  })
}

/** The event `forward_menu_command` in src-tauri/src/lib.rs emits. */
const MENU_EVENT = 'axon://menu'
