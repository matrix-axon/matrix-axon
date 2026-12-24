import {
  deliverNotificationClick,
  notificationPermissionState,
  publishNotificationPermission,
  subscribeNotificationClicks,
  type MessageNotification,
  type NotificationClick,
  type NotificationPermissionState,
} from './notifications'
import type { RemotePush } from './remote-push'
import type { Upload } from './upload-watchdog'
import { browserUpload } from './xhr-upload'
import { appBaseHref } from '../app-base'

export type {
  MessageNotification,
  NotificationClick,
  NotificationPermissionState,
} from './notifications'

/**
 * The platform seam (ADR 0102 § 2).
 *
 * Everything the client does that leaves the page goes through here, so a
 * packaged build can do it in the shell process instead of the webview: the
 * HTTP client, the media service, the OAuth token exchange, the live socket,
 * and local message notifications. `browserPlatform()` is the web
 * implementation and is what every existing call site gets by default, so the
 * browser build behaves exactly as it did before this seam existed.
 *
 * Why the shell needs it at all: a packaged app loads from a custom scheme, so
 * every `/v1` call is cross-origin, and the server serves no CORS headers
 * (ADR 0046's M-W1.5 was designed and never built; ADR 0052 § 5 chose a
 * same-origin front door instead). Rather than make every self-hoster maintain
 * an origin allow-list — and still fail against the plain-http LAN server
 * `deploy/web/Caddyfile` explicitly supports, which a secure custom-scheme
 * origin refuses as mixed content — the shell routes this traffic through
 * Rust. ADR 0102 § 2 has the full reasoning.
 *
 * The Tauri implementation lands in M-W12 and is selected at runtime, so the
 * same `dist` still runs unmodified in a browser.
 */

/**
 * The subset of `WebSocket` the live connection actually uses
 * (`stores/live-connection.ts`): four handlers and `close()`. It never calls
 * `send()` — the frame protocol is server→client only (ADR 0020) — and never
 * reads `readyState`.
 *
 * Narrow on purpose. A real `WebSocket` satisfies it structurally, and a shell
 * transport that is not a `WebSocket` at all only has to produce these five
 * members rather than impersonate the whole DOM interface.
 */
export interface LiveSocket {
  onopen: ((event: Event) => void) | null
  onmessage: ((event: MessageEvent) => void) | null
  onclose: ((event: CloseEvent) => void) | null
  onerror: ((event: Event) => void) | null
  close(): void
}

/** What `saveFile` is handed. */
export interface SaveRequest {
  blob: Blob
  filename: string
  /** Falls back to the blob's own type, then to a generic binary type. */
  mimetype?: string | null
  /**
   * The control that asked for the save. A share sheet that presents as a
   * popover (iPad, and iPhone on iOS 26) points at it; measured when the sheet
   * opens rather than when the button was tapped, since a fetch sits between.
   */
  anchor?: Element | null
}

/**
 * How a save ended. `shared` means a share sheet took the file rather than the
 * filesystem; `cancelled` means the user dismissed the sheet or dialog.
 */
export type SaveOutcome = 'saved' | 'shared' | 'cancelled' | 'failed'

/**
 * One stage of a drag the OS reported to the window rather than to the page.
 *
 * `x`/`y` are CSS pixels in the webview's own viewport coordinates, so they can
 * be handed straight to `document.elementFromPoint`. Whatever unit the OS
 * reports in, the platform is responsible for delivering this one; on Linux,
 * the only platform with this channel, GTK already reports logical pixels and
 * the platform passes them through (`platform/tauri.ts`).
 */
export type NativeDrag =
  /** The cursor is over the window with a drag in progress. */
  | { kind: 'over'; x: number; y: number }
  /** The drag left the window, or was cancelled. It has no position. */
  | { kind: 'leave' }
  /**
   * `files` reads the dropped files, once, and hands back the same promise
   * to every caller. It is a function rather than a value so that only the
   * pane the drop actually landed on pays for the read: every composer
   * subscribes to this channel, and a drop on the sidebar is wanted by none of
   * them. The result is empty when every path failed to read, which is a real
   * outcome worth reporting rather than a reason to stay silent.
   */
  | {
      kind: 'drop'
      x: number
      y: number
      files: () => Promise<readonly File[]>
    }

/**
 * Thrown by `Platform.appleSignIn` when the user dismissed the Apple sheet.
 *
 * A deliberate choice, not a failure: the sign-in screen goes back to how it
 * was and shows nothing, rather than an error for someone who changed their
 * mind.
 */
export class NativeSignInCancelled extends Error {
  readonly name = 'NativeSignInCancelled'
}

/**
 * Credential storage the OS protects (the iOS Keychain), presented as a
 * synchronous `Storage` so `auth/persistence.ts` needs no second shape.
 *
 * Reads are served from a copy loaded once before the app renders; writes
 * update that copy immediately and reach the OS store in order, afterwards.
 * `settled` resolves once every write issued so far has landed, for the one
 * caller that must not outrun them: a full document load straight after
 * signing out, which would otherwise race the Keychain delete and could come
 * back up still holding the token it was meant to forget.
 */
export interface SecureStorage extends Storage {
  settled(): Promise<void>
}

/** Why a lookup produced no preview (`Kind` in `axon-link-preview/src/error.rs`). */
export type LinkPreviewFailure =
  | 'unsupported_url'
  | 'public_ipv4_required'
  | 'timeout'
  | 'no_metadata'
  | 'unavailable'
  | 'busy'
  /**
   * The plugin stopped the lookup itself: the page reloaded, or its window
   * closed. Not a property of the link, so never a reason to show an error
   * or to remember the link as having no preview. A caller's own abort
   * rejects with the signal's reason instead.
   */
  | 'cancelled'

/**
 * Thrown by `Platform.linkPreview` when this device built no preview. A
 * closed set with no free text, so nothing that names the link reaches a
 * trace.
 */
export class LinkPreviewError extends Error {
  readonly name = 'LinkPreviewError'
  readonly kind: LinkPreviewFailure
  constructor(kind: LinkPreviewFailure) {
    super(`Link preview: ${kind}`)
    this.kind = kind
  }
}

/** A preview this device built. Text fields are already within the send contract's limits. */
export interface DeviceLinkPreview {
  /** Where the page was read from, after redirects. */
  url: string
  title?: string
  description?: string
  siteName?: string
  /** Re-encoded by the plugin: at most 1200 px on its longest side, no metadata. */
  image?: {
    bytes: Uint8Array<ArrayBuffer>
    mimeType: 'image/jpeg' | 'image/png'
    width: number
    height: number
  }
  /** The page named an image, and it could not be fetched or decoded. */
  imageUnavailable: boolean
}

export interface Platform {
  incomingShare?: import('../incoming-share/types').IncomingSharePort | null

  /**
   * Build a link preview on this device (ADR 0132 § 3), or absent where the
   * page cannot read another site.
   *
   * Absent in a browser: CORS hides another origin's response from the page,
   * and Axon's server does not crawl websites, so the composer's only source
   * there is the homeserver, asked per link. The shell supplies it on every
   * platform, through its own restricted fetcher (`src-tauri/axon-link-preview/`),
   * never through `fetch`, whose reach is the user's Axon server.
   *
   * Rejects with a `LinkPreviewError` when there is no preview to show, and
   * with the signal's reason, at once, when `signal` aborts.
   */
  linkPreview?: (
    url: string,
    signal?: AbortSignal,
  ) => Promise<DeviceLinkPreview>
  /**
   * The HTTP transport. Signature-compatible with the global, because
   * `openapi-fetch` takes it as its `fetch` option and the media service calls
   * it directly. The typed API client can also pass its deadline so a longer
   * server operation outlives the shell's usual backstop.
   */
  fetch: (
    input: RequestInfo | URL,
    init?: RequestInit,
    deadlineMs?: number,
  ) => Promise<Response>

  /**
   * `POST` a file, reporting progress (ADR 0150). Only media staging uses it;
   * everything else keeps `fetch`, which reports none.
   *
   * It resolves with the server's `Response`, whatever its status, once the
   * whole of that has been read. It rejects with a `TypeError` on a network
   * failure and with the signal's reason when the caller aborts.
   *
   * It has no total deadline, and is always bounded all the same: it rejects
   * with a `TimeoutError` when the body stops moving or the server does not
   * answer it, or sooner if the transport finds the connection dead. That
   * bound is `withUploadWatchdog`, which every implementation
   * must be made with, a test's fake included.
   *
   * `onProgress` hears only increases, never more than the total, and nothing
   * once the promise has settled.
   */
  upload: Upload

  /**
   * Open the live-event socket, authenticated with `token`.
   *
   * The *credential* is the contract here, not how it is carried. A browser
   * cannot set `Authorization` on an upgrade, so it smuggles the token through
   * `Sec-WebSocket-Protocol` (ADR 0029, `bearerSubprotocols` below) — but that
   * is a browser limitation, not a property of `/v1/ws`. A transport that can
   * set headers should send one, which is the branch
   * `crates/axon-api/src/ws.rs` tries *first* and the TUI already uses.
   *
   * Passing the encoded subprotocol list across this seam instead would bake
   * one platform's workaround into every platform, and oblige a shell to parse
   * `bearer.<token>` back apart to do the right thing.
   */
  openSocket(url: string, token: string): LiveSocket

  /**
   * Write a file to wherever this platform puts files.
   *
   * `<a download>` is the browser's answer and is *inert* from a custom
   * scheme — the shell has no download manager to honour it — so a packaged
   * build has to ask the OS for a path and write the bytes itself. Returning
   * the outcome rather than a boolean keeps "the user dismissed the save
   * dialog" distinguishable from "the save failed"; showing an error for
   * someone who simply changed their mind is worse than showing nothing.
   */
  saveFile(file: SaveRequest): Promise<SaveOutcome>

  /**
   * Open a link outside the app, or `null` when the anchor's own behaviour is
   * already right.
   *
   * `null` in a browser: `target="_blank"` opens a tab, and `window.open` is
   * banned repo-wide (`clients/web/AGENTS.md`), so there is nothing better to
   * do and intercepting would only break middle-click and modifiers. A shell
   * must supply one — an unhandled external link navigates the app window away
   * from the app, with no back button to return.
   *
   * Resolves once the link has been handed to the browser, and **rejects if it
   * could not be**. A caller that only wants the link opened may discard the
   * promise; OAuth cannot, because handing off is the whole of `startSignIn`
   * and a failure there is a sign-in that silently never begins.
   */
  openExternal: ((url: string) => Promise<void>) | null

  /**
   * How this build identifies itself to the Axon authorization server, or
   * `null` to use the build-time client id and a callback composed from the
   * page origin.
   *
   * One object because the two halves are one registration. The server
   * allow-lists redirect URIs *per client id*
   * (`OAuthClients::redirect_uri_allowed`), so a client id paired with the
   * wrong URI is not a partial configuration — it is an unregistered pair, and
   * `/v1/oauth/authorize` rejects it with "unknown client_id" or
   * "redirect_uri is not registered for this client_id".
   * Setting one without the other is exactly the shape of that mistake, so
   * they cannot be set separately.
   *
   * A shell's callback also cannot be composed from a base: resolving
   * `/oauth/callback` against `org.matrixaxon.axon:/oauth` yields
   * `org.matrixaxon.axon:/oauth/oauth/callback`. It is carried whole.
   */
  oauthClient: { clientId: string; redirectUri: string } | null

  /**
   * Subscribe to URLs the OS hands this app, or `null` where there is no such
   * channel.
   *
   * This is how the authorization code comes back: the sign-in happens in the
   * user's real browser (RFC 8252 — never in an embedded webview, which would
   * hand the app the user's IdP credentials), and the browser redirects to the
   * registered scheme, which the OS routes here. Returns an unsubscribe.
   */
  onDeepLink: ((handler: (url: URL) => void) => () => void) | null

  /**
   * Subscribe to file drags the *OS* delivers to this window, or `null` where
   * the webview's own HTML5 drag-and-drop already works.
   *
   * Not a nicety: on Linux there is no other channel. WebKitGTK hands the page
   * a `text/uri-list` and no `File` for a file-manager drag, so
   * `dataTransfer.files` is empty and there is nothing to stage — the symptom
   * reported was a drop that was accepted and then did nothing. The shell takes
   * the drag at the window instead and reports the *paths*, which it can read.
   *
   * The event carries a viewport point rather than a target element, because
   * it never went through the DOM. `media/use-file-drop.ts` hit-tests it, which
   * is what keeps a drop on the thread panel out of the room's composer
   * (ADR 0065) now that the event no longer knows what it landed on.
   *
   * Returns an unsubscribe.
   */
  onNativeFileDrop: ((handler: (drag: NativeDrag) => void) => () => void) | null

  /**
   * Whether reloading could produce a different build.
   *
   * `true` in a browser, which is the premise the whole update path rests on
   * (ADR 0087): the origin serves the bundle, a deploy replaces it, so
   * `version.json` can disagree with `BUILD_INFO` and a reload picks the new
   * one up.
   *
   * `false` in a packaged build, where `dist` is compiled into the binary. The
   * manifest it would fetch is the one it shipped with — served by the shell's
   * own scheme handler out of the same bundle — so the comparison is an
   * identity check that can only ever answer "current", and a reload brings
   * back exactly what was already running. Polling it costs a timer and a
   * request to say nothing, "Check for updates" asserts a currency the build
   * cannot know, and the banner would offer a Reload that cannot deliver.
   *
   * The desktop updater (ADR 0102 § 8) replaces this with a real check when
   * there are desktop artifacts to update *to*; until then the honest answer
   * is to say nothing rather than something false.
   */
  updatesFromOrigin: boolean

  /**
   * Whether the browser can adopt this page as an app of its own: add it to a
   * home screen, or register it as the handler for a URL scheme.
   *
   * `true` in a browser, where both are things the user may want and only the
   * browser can grant. `false` in a packaged shell, where the OS has already
   * installed the app — there is no page for a browser to adopt, `matrix:` is
   * claimed by the bundle rather than at runtime, and the APIs behind both
   * (`beforeinstallprompt`, `navigator.registerProtocolHandler`) do not exist
   * in a webview at all.
   *
   * Without this the settings for them still render, disabled, explaining that
   * "this browser" does not support something — in an application that is not
   * a browser and would not use the answer.
   */
  browserCanAdoptApp: boolean

  /**
   * Where auth credentials live when the platform has something better than
   * `localStorage`, or `null` to use `localStorage` as a browser must.
   *
   * The iOS shell's Keychain (ADR 0054). Only credentials go here — Axon's own
   * access and refresh tokens, never an upstream provider's — and only the
   * persistent tier: "Remember me" off still means the session tier.
   */
  secureStorage: SecureStorage | null

  /**
   * Run the platform's own Sign in with Apple sheet with the Axon server's
   * challenge `nonce`, resolving to Apple's identity token, or `null` where
   * there is no native Apple sign-in and Apple (if offered) goes through the
   * browser like any other provider.
   *
   * The nonce is passed to Apple exactly as the server issued it. It is already
   * a digest of server randomness, and the server checks the signed claim
   * against that exact string (`docs/apple-oauth-native.md`).
   *
   * Rejects with `NativeSignInCancelled` when the user dismisses the sheet.
   */
  appleSignIn: ((nonce: string) => Promise<string>) | null

  /**
   * The API base to fall back on when the user has configured none and no
   * `VITE_AXON_SERVER_URL` was baked in (ADR 0102 § 3).
   *
   * `'/'` in a browser, where the SPA and the API are served from one origin
   * by construction (`deploy/web/Caddyfile`) and so the question never needs
   * asking. `null` in a shell, which is distributed to people whose servers we
   * have never heard of and must therefore ask before it can do anything.
   */
  defaultApiBaseUrl: string | null

  /**
   * Turn a stream-ticket URL (`<server base>/v1/media-stream/<ticket>`) into
   * a `src` this platform's `<video>` and `<audio>` elements can load, or
   * `null` where they cannot load it at all (ADR 0139 § 6).
   *
   * The URL itself in a browser, where the server is the page's own origin.
   * In a shell, an `axon-media` scheme URL that the shell proxies to the
   * ticket route (ADR 0139 § 7), since the shell CSP cannot list a
   * self-hosted server's origin in `media-src`, and a plain-http server is
   * mixed content from the custom-scheme page. It may resolve asynchronously,
   * and a rejection is reported as a failed ticket. With `null`, video and
   * audio keep the blob path and its size ceiling.
   */
  mediaStreamSrc: ((ticketUrl: string) => string | Promise<string>) | null

  /**
   * Set the page zoom factor (1 is 100%), or `null` where the client must not.
   *
   * `null` in a browser, which already zooms on the standard keys and keeps
   * the level per site; taking those keys over would only fight it. Also
   * `null` in a mobile shell, where pinch is the zoom and the webview has no
   * page zoom to set. Only a desktop shell gets a function (ADR 0107).
   */
  setZoom: ((factor: number) => Promise<void>) | null

  /**
   * Subscribe to commands from a native menu bar; returns an unsubscribe.
   *
   * `null` wherever there is no such menu: a browser, and every shell but
   * macOS, whose View menu carries the zoom items and whose Help menu carries
   * "Axon Help" and "Privacy Policy" (ADR 0107).
   * The menu only relays: the commands open what the page already has.
   */
  onMenuCommand:
    ((handler: (command: MenuCommand) => void) => () => void) | null

  /**
   * Whether this app may post a local notification right now.
   *
   * `'default'` means the user has not been asked. A desktop shell is granted
   * without a prompt. A browser with no Notification API reports `'denied'`.
   */
  notificationPermission(): Promise<NotificationPermissionState>

  /**
   * Ask for notification permission.
   *
   * Must be called from a click, with no `await` before it: iOS, Android and
   * Safari only count the request as a user gesture when it starts inside the
   * click. A desktop shell resolves `'granted'` without a sheet.
   */
  requestNotificationPermission(): Promise<NotificationPermissionState>

  /**
   * Post a local notification for one new message.
   *
   * A no-op when permission is not granted or this platform cannot post.
   * The shell must not construct `window.Notification`: on Linux the webview
   * denies that permission request, and the plugin's own helper is that
   * constructor. The shell invokes the plugin command instead.
   */
  notify(message: MessageNotification): Promise<void>

  /**
   * Subscribe to a tap on a notification this app posted, or `null` when a
   * tap cannot be observed.
   *
   * The shell registers its listener when the platform is built, not when a
   * page effect runs, and keeps a tap that reaches the page before the
   * signed-in shell subscribes. A cold start can still drop the tap: Android
   * fires it before the page listens, and iOS drops it when its in-memory
   * map is empty. Desktop 2.5 does not emit a tap. Returns an unsubscribe.
   */
  onNotificationClick:
    ((handler: (click: NotificationClick) => void) => () => void) | null

  /**
   * How this platform paints an unread count, and which Settings note that
   * calls for.
   *
   * The shell sets this from the target it was built for. Settings reads it
   * and does not sniff the user agent. `'web'` is a browser, which uses the
   * Badging API (ADR 0080). `'native'` is a desktop shell that paints with no
   * caveat (the macOS Dock, the Windows overlay). `'launcher-dependent'` is
   * Linux. `'permission'` is iOS. `'none'` is Android.
   */
  iconBadgeSupport: IconBadgeSupport

  /**
   * Set the OS icon badge to `count`, or clear it when `count` is `null`.
   *
   * `null` exactly when `iconBadgeSupport` is `'web'` or `'none'`.
   * Every other value has a setter. Both fields stay on `Platform` so a
   * test can pass a partial, and so `applyAppBadge` can follow the setter
   * without reading the note. This app builds no platform that pairs
   * `'native'` with null, or `'none'` with a setter.
   *
   * A browser returns null, and so does the Android shell: this stack has
   * no launcher-badge API there. `applyAppBadge` then uses the Badging API
   * (ADR 0080). The other packaged webviews either omit that API or resolve
   * it without painting, so those shells set the icon in-process. Which note
   * to show is `iconBadgeSupport`, not this null.
   */
  setIconBadge: IconBadgeSetter | null

  /**
   * APNs or FCM for a suspended phone or tablet (ADR 0113).
   *
   * `null` in a browser and on desktop, including a Mac app. Those builds do
   * not request a device token. Web Push, Windows push, and waking a quit Mac
   * app are a later cut.
   */
  remotePush: RemotePush | null
}

/**
 * Paint `count` on the OS icon, or clear it when `count` is `null`.
 *
 * `void` covers a Badging API implementation that returns nothing. The shell
 * command returns a promise. Callers treat both the same way.
 */
export type IconBadgeSetter = (count: number | null) => void | Promise<void>

/**
 * Which note Settings shows for the app-icon badge.
 *
 * `'none'`, `'launcher-dependent'`, and `'permission'` are the shell caveats
 * (Android, Linux, iOS). `'native'` is a desktop shell that paints with
 * nothing to explain. `'web'` is a browser.
 */
export type IconBadgeSupport =
  'none' | 'launcher-dependent' | 'permission' | 'native' | 'web'

/**
 * Badge support for one Tauri build target.
 *
 * `target` is `TAURI_ENV_PLATFORM`: the OS field of the triple the CLI is
 * building. That is `linux`, `windows`, `darwin`, `ios`, `android`, or
 * `androideabi` (the armv7 Android triple keeps that OS name). An empty
 * string is a browser build or a unit test, and answers `'native'`.
 * A running shell does not use that answer: `assertBakedShellTarget`
 * throws first. Any other OS field throws, so a typo cannot claim a
 * desktop badge.
 */
export function iconBadgeSupportFor(target: string): IconBadgeSupport {
  switch (target) {
    case 'android':
    case 'androideabi':
      return 'none'
    case 'linux':
      return 'launcher-dependent'
    case 'ios':
      return 'permission'
    case 'darwin':
    case 'windows':
      return 'native'
    case '':
      return 'native'
    default:
      throw new Error(`unknown TAURI_ENV_PLATFORM '${target}'`)
  }
}

/**
 * Refuse a shell whose frontend was built without `TAURI_ENV_PLATFORM`.
 *
 * That bundle would otherwise claim `'native'` and hide the Android note.
 * Browser builds and vitest leave the variable unset on purpose, so
 * `main.tsx` calls this only after `isTauriRuntime()`.
 */
export function assertBakedShellTarget(target: string): void {
  if (target !== '') {
    return
  }
  throw new Error(
    'This shell was built without TAURI_ENV_PLATFORM, so it could not tell which icon badge it has. Build it with pnpm tauri build or pnpm tauri dev.',
  )
}

/** What a native menu item asks the page to do. */
export const MENU_COMMANDS = [
  'help',
  'privacy',
  'zoom-in',
  'zoom-out',
  'zoom-reset',
] as const
export type MenuCommand = (typeof MENU_COMMANDS)[number]

export function isMenuCommand(value: unknown): value is MenuCommand {
  return (MENU_COMMANDS as readonly unknown[]).includes(value)
}

/**
 * The web implementation: the page's own `fetch` and `WebSocket`.
 *
 * `fetch` forwards rather than being captured, for two reasons. An unbound
 * `globalThis.fetch` reference throws "Illegal invocation" in a browser once
 * it is passed around as a value, which this seam does (into `openapi-fetch`,
 * into the media service) — and a `.bind()` would fix that but introduce a
 * subtler problem: it resolves the global *once*, at construction. The code
 * this replaced read the global on every call, and msw installs its
 * interceptor by swapping `globalThis.fetch`, so a service graph built before
 * `server.listen()` would hold the unintercepted function and quietly make
 * real network requests. Forwarding keeps the original late-binding
 * semantics, so "the browser build is unchanged" stays literally true.
 */
/**
 * The `Sec-WebSocket-Protocol` entries a browser offers: the benign `axon`
 * entry the server echoes to keep the 101 RFC 6455-compliant, then the
 * `bearer.<token>` entry carrying the credential (ADR 0029). `axon` is first so
 * the server has a non-secret protocol to negotiate; the token-bearing entry is
 * accepted but never echoed back.
 *
 * Lives here, beside the platform that needs it, rather than in `api/ws.ts`:
 * it is one platform's way of carrying a credential, not a property of the
 * `/v1/ws` protocol.
 */
export function bearerSubprotocols(token: string): string[] {
  return ['axon', `bearer.${token}`]
}

export function browserPlatform(): Platform {
  // Latched for this platform object. Probing with `new Notification` while
  // permission is already granted would show a toast, so that case is learned
  // from the first real post instead.
  let constructable: boolean | null = null
  let warnedConstructor = false

  const canConstruct = (): boolean => {
    if (typeof Notification === 'undefined') {
      return false
    }
    if (constructable !== null) {
      return constructable
    }
    if (Notification.permission === 'granted') {
      return true
    }
    try {
      const probe = new Notification('')
      probe.close()
      constructable = true
    } catch (error) {
      constructable = !illegalNotificationConstructor(error)
    }
    return constructable
  }

  const readPermission = (): NotificationPermissionState => {
    if (typeof Notification === 'undefined' || !canConstruct()) {
      return 'unsupported'
    }
    return notificationPermissionState(Notification.permission)
  }

  return {
    fetch: (input, init) =>
      init === undefined
        ? globalThis.fetch(input)
        : globalThis.fetch(input, init),
    upload: browserUpload,
    openSocket: (url, token) => new WebSocket(url, bearerSubprotocols(token)),
    saveFile: saveInBrowser,
    // The anchor already does the right thing here; see `openExternal`.
    openExternal: null,
    // The build-time client id, and a callback composed from this origin.
    oauthClient: null,
    // A browser has no OS-level URL channel; the callback arrives as a
    // navigation to `/oauth/callback` instead.
    onDeepLink: null,
    // The page's own drag-and-drop events are the channel here, and they carry
    // the files. Nothing to add.
    onNativeFileDrop: null,
    // A browser has no OS credential store it can reach, and no native Apple
    // sheet; Apple, where offered, is a browser redirect like the others.
    secureStorage: null,
    appleSignIn: null,
    // Same-origin, at this instance's own base (ADR 0144 § 3): the deployment
    // that serves this bundle at `/axon/` serves the API at `/axon/v1/`.
    defaultApiBaseUrl: appBaseHref(),
    // Same origin again, so a media element loads a ticket URL as it is.
    mediaStreamSrc: (ticketUrl) => ticketUrl,
    // A deploy replaces what this origin serves, which is what makes the
    // version manifest, the banner and the auto-reload meaningful.
    updatesFromOrigin: true,
    // A page in a browser: installable to a home screen, and able to offer
    // itself as a `matrix:` handler.
    browserCanAdoptApp: true,
    // The browser's own zoom already answers the standard keys.
    setZoom: null,
    // The browser's menus are its own.
    onMenuCommand: null,
    notificationPermission: () => Promise.resolve(readPermission()),
    requestNotificationPermission: () => {
      // Called synchronously. An `async` function would be fine only until
      // its first await; keeping the request itself out of one makes the
      // gesture impossible to regress by inserting a line above it.
      if (typeof Notification === 'undefined' || !canConstruct()) {
        return Promise.resolve('unsupported')
      }
      return Promise.resolve(Notification.requestPermission()).then((state) =>
        notificationPermissionState(state),
      )
    },
    notify: (message) => {
      if (
        typeof Notification === 'undefined' ||
        !canConstruct() ||
        Notification.permission !== 'granted'
      ) {
        return Promise.resolve()
      }
      try {
        // `tag` is the event id, so two tabs posting the same message
        // collapse to one toast instead of stacking.
        const shown = new Notification(message.title, {
          body: message.body,
          tag: message.eventId,
        })
        shown.onclick = () => {
          window.focus()
          deliverNotificationClick({
            accountId: message.accountId,
            roomId: message.roomId,
            eventId: message.eventId,
            threadRootId: message.threadRootId,
          })
        }
      } catch (error) {
        if (illegalNotificationConstructor(error)) {
          constructable = false
          publishNotificationPermission('unsupported')
          if (!warnedConstructor) {
            warnedConstructor = true
            console.warn(
              'this browser cannot show a page notification',
              error instanceof Error ? error.message : String(error),
            )
          }
          return Promise.resolve()
        }
        return Promise.reject(
          error instanceof Error ? error : new Error(String(error)),
        )
      }
      return Promise.resolve()
    },
    onNotificationClick: subscribeNotificationClicks,
    // The page badges through `navigator` here. See `setIconBadge`.
    iconBadgeSupport: 'web',
    setIconBadge: null,
    remotePush: null,
  }
}

function illegalNotificationConstructor(error: unknown): boolean {
  return (
    error instanceof TypeError && /illegal constructor/i.test(error.message)
  )
}

/**
 * Whether this page runs as a home-screen web app rather than in a browser tab.
 *
 * iOS predates `display-mode` and reports it only through the non-standard
 * `navigator.standalone`, so both are read. `media` lets a caller that also
 * listens for changes pass the query it already holds.
 */
export function isInstalledDisplay(
  media: MediaQueryList | undefined = window.matchMedia?.(
    '(display-mode: standalone)',
  ),
): boolean {
  const navigatorStandalone = (
    navigator as Navigator & { standalone?: boolean }
  ).standalone
  return navigatorStandalone === true || media?.matches === true
}

/**
 * Whether this bundle is running inside the native shell.
 *
 * Feature-detected rather than compiled in, so one `dist` serves both targets —
 * ADR 0046's stated exit criterion for the shell, and what keeps the browser
 * build from needing a pipeline of its own.
 *
 * Kept synchronous, and kept separate from constructing the shell platform.
 * `main.tsx` branches on this and only then imports `./tauri`, so the plugin
 * code never enters the browser's boot path — which ADR 0085 and ADR 0087
 * measure, and which should not grow an `await` to support a target the
 * browser is not.
 */
export function isTauriRuntime(): boolean {
  return (
    typeof window !== 'undefined' &&
    '__TAURI_INTERNALS__' in (window as unknown as Record<string, unknown>)
  )
}

/**
 * Whether this shell is the iOS or Android build. An iPad's webview may report
 * a desktop Mac user agent, so a Mac with a touch screen counts as one.
 *
 * Lives here, not in `tauri.ts`, so a browser page can ask without pulling
 * the Tauri plugins into its boot path.
 */
export function isMobileShell(
  userAgent = navigator.userAgent,
  touchPoints = navigator.maxTouchPoints ?? 0,
): boolean {
  return (
    /Android|iPhone|iPad|iPod/.test(userAgent) ||
    (/Macintosh/.test(userAgent) && touchPoints > 1)
  )
}

/**
 * Whether the composer has to supply its own camera buttons: the packaged
 * Android app, and nowhere else.
 *
 * The attach button opens a file input, and what a platform adds to that
 * chooser is its own business. iOS builds a Photo Library / Take Photo / Choose
 * Files sheet from a bare `<input type="file">`; Chrome on Android adds a camera
 * entry. Android System WebView, which is what a Tauri shell runs on, offers
 * only the document picker, and offers the camera solely for an input with
 * `capture`, in which case it goes straight to the camera and skips the files.
 * Measured on a Galaxy S20 FE (WebView 155): the paperclip opened the picker
 * and nothing else. So the shell needs a second, `capture`, input; this says
 * when.
 *
 * Keyed on the shell plus `Android` in the user agent (`Linux; Android 13;
 * SM-G781U1 ...; wv`, same on the emulator's WebView 109) and not on the
 * `capture` feature, which every browser accepts and ignores.
 */
export function needsCameraCaptureButtons(): boolean {
  return (
    isTauriRuntime() &&
    typeof navigator !== 'undefined' &&
    /\bAndroid\b/.test(navigator.userAgent)
  )
}

/**
 * How long the object URL is held after the anchor is clicked. Revoking
 * immediately races the browser's own read of the blob, and the download then
 * silently produces an empty file.
 */
const REVOKE_DELAY_MS = 60_000

/**
 * Offer the file to the platform share sheet, or `null` when there is no sheet
 * that takes files, so the caller falls back to the anchor.
 *
 * On a phone the anchor lands the file in Files rather than Photos, which reads
 * as the save having failed — so where the platform can share files, the sheet
 * is offered first and gives "Save Image" and AirDrop. Detected by capability,
 * never by user agent, and the anchor stays the path that must keep working.
 */
async function shareInBrowser(file: SaveRequest): Promise<SaveOutcome | null> {
  const share = navigator.share?.bind(navigator)
  const canShare = navigator.canShare?.bind(navigator)
  if (share === undefined || canShare === undefined) {
    return null
  }
  const shareable = new File([file.blob], file.filename, {
    type: file.mimetype ?? file.blob.type ?? 'application/octet-stream',
  })
  if (!canShare({ files: [shareable] })) {
    return null
  }
  try {
    await share({ files: [shareable] })
    return 'shared'
  } catch (error) {
    // Dismissing the sheet throws `AbortError`. That is a deliberate cancel,
    // not a failure — surfacing it as one would show an error for a user who
    // simply changed their mind. Anything else means the sheet could not take
    // the file, so fall back to the anchor rather than leave them with nothing.
    if (error instanceof DOMException && error.name === 'AbortError') {
      return 'cancelled'
    }
    return null
  }
}

/**
 * The browser save: share sheet where one takes files, transient anchor
 * otherwise. `window.open` is banned repo-wide, so there is no "open it in a
 * tab and let them save from there" fallback to lean on.
 */
async function saveInBrowser(file: SaveRequest): Promise<SaveOutcome> {
  const shared = await shareInBrowser(file)
  if (shared !== null) {
    return shared
  }
  const url = URL.createObjectURL(file.blob)
  const anchor = document.createElement('a')
  anchor.href = url
  anchor.download = file.filename
  document.body.appendChild(anchor)
  anchor.click()
  anchor.remove()
  setTimeout(() => URL.revokeObjectURL(url), REVOKE_DELAY_MS)
  return 'saved'
}
