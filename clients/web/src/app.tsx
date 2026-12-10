import { Route, Router, lazy, useLocation } from 'preact-iso'
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'preact/hooks'
import { ConnectionIndicator } from './components/ConnectionIndicator'
import { PerfOverlay } from './components/PerfOverlay'
import { RoomList } from './components/RoomList'
import { RoomPreview, useRoomPreview } from './components/RoomPreview'
import { SpaceList } from './components/SpaceList'
import { SearchOverlay } from './components/SearchOverlay'
import { ShortcutsHelp } from './components/ShortcutsHelp'
import { UnreadThreadsPanel } from './components/UnreadThreadsPanel'
import { SasModal } from './components/SasModal'
import { DevicePicker } from './components/DevicePicker'
import { VerificationInboxPanel } from './components/VerificationInboxPanel'
import { UpdateBanner } from './components/UpdateBanner'
import { useModalFocus } from './components/use-modal-focus'
import { layoutMode, SINGLE_PANE_QUERY, useMediaQuery } from './layout'
import {
  isInstalledDisplay,
  isTauriRuntime,
  type NotificationClick,
  type Platform,
} from './platform'
import {
  localRoomPath,
  localThreadEventPath,
  parseMatrixRoomReference,
  resolveMatrixToRoomLink,
  type MatrixRoomReference,
} from './matrix-to'
import {
  currentRoomFromPath,
  serializeSearchTokens,
  withoutSearchParam,
  withSearchParam,
} from './search-tokens'
import { ShellActionsContext } from './shell-actions'
import {
  PinnedMessagesToggle,
  type PinnedMessagesToggleProps,
} from './components/PinnedMessages'
import { NotFound } from './pages/NotFound'
import { RoomPage } from './pages/RoomPage'
import { InvitesPage } from './pages/InvitesPage'
import { RoomsIndex } from './pages/RoomsIndex'
import {
  LegacyAccountsRedirect,
  SettingsPage,
} from './pages/settings/SettingsPage'
import {
  LEGACY_ACCOUNTS_PATH,
  SETTINGS_ACCOUNTS_PATH,
  settingsPageOf,
} from './settings-paths'
import { PendingSharesPage } from './pages/PendingSharesPage'
import { applyAppBadge } from './app-badge'
import { BUILD_INFO } from './build-info'
import { autoRefreshApplies, startAutoRefresh } from './update-refresh'
import {
  perfEnabled,
  perfMark,
  perfMarkFrames,
  setPerfEnabled,
  setPerfOverlay,
} from './perf'
import { setupInstallPromptCapture } from './install-prompt'
import { preventStrayFileDrops } from './media/use-file-drop'
import { SLASH_COMMAND } from './slash-commands'
import {
  createServices,
  resolveApiBaseUrl,
  ROOM_ROUTE,
  ServicesContext,
  useServices,
  type AppServices,
} from './services'
import { disconnectFromServer } from './server-url'
import { usePageZoom } from './page-zoom'
import { useExternalLinks } from './external-links'
import {
  PrivacyPage,
  usePrivacyInPlace,
  useShowPrivacyRequest,
} from './pages/PrivacyPage'
import {
  hint,
  isApplePlatform,
  isPrimaryModifier,
  keyAria,
  keyLabel,
  KEYS,
  SHOW_HELP_EVENT,
  useShortcuts,
} from './shortcuts'
import {
  applyTheme,
  connectSettingsPersistence,
  SIDEBAR_WIDTH_MAX,
  SIDEBAR_WIDTH_MIN,
  SPACES_PANE_WIDTH_MAX,
  SPACES_PANE_WIDTH_MIN,
} from './stores/settings'
import { adjacentSpace } from './stores/spaces'
import { awaitingFirstAccount, type Account } from './stores/accounts'
import { flowKey } from './stores/verification'
import type { RoomEntryResult, RoomsStore } from './stores/rooms'
import {
  appLocalStorage,
  appSessionStorage,
  appUrl,
  BaseLocationProvider,
  currentAppPathname,
} from './app-base'

/**
 * License texts are generated at build time (~84 KB of JSON) and are only
 * read on `/licenses`. A static import would put them in the main chunk and
 * trip Vite's 500 kB warning on every `pnpm build`; the rest of the app is
 * already code-split the same way (highlight.js grammars, pdf.js, the emoji
 * picker). `lazy` throws a thenable until the chunk lands — preact-iso's
 * suspense hook catches it.
 */
const LicensesPage = lazy(() =>
  import('./pages/LicensesPage').then((mod) => mod.LicensesPage),
)

const PAGE_SCROLL_RESET_KEY = 'axon.pagescrollreset'

/**
 * Harness override for the iOS soft-keyboard drift experiment:
 * `?pagescrollreset=0` observes the drift without correcting it,
 * `?pagescrollreset=1` re-arms, absent defers to the Settings checkbox
 * (`pageScrollReset`, on by default).
 *
 * Latched at module scope and mirrored into `sessionStorage` for the same
 * reason `perfEnabled()` is (ADR 0077): the SSO callback replaces the URL
 * with its `returnTo` (`navigate(…, { replace: true })`), so a param read any later — from inside an
 * effect, after mount — sees a URL the query is already gone from. A first
 * attempt read it in the effect and silently ran armed while the recording it
 * was meant to control said `?pagescrollreset=0`; the mirror also survives the
 * in-tab navigations that reaching a room involves.
 */
const pageScrollResetOverride = ((): boolean | null => {
  let armed: boolean | null = null
  try {
    const param = new URLSearchParams(window.location.search).get(
      'pagescrollreset',
    )
    if (param !== null) {
      armed = param !== '0'
      appSessionStorage().setItem(PAGE_SCROLL_RESET_KEY, armed ? '1' : '0')
    } else {
      const stored = appSessionStorage().getItem(PAGE_SCROLL_RESET_KEY)
      armed = stored === null ? null : stored !== '0'
    }
  } catch {
    // Private-mode storage failures must not change the default.
  }
  return armed
})()

interface PendingMatrixJoin {
  accountId: string
  accountUserId: string | null
  reference: MatrixRoomReference
  joining: boolean
  error: string | null
}

/**
 * App root (ADR 0046, M-W3). History routing — signed off under ADR 0046
 * open question 5 — with the URL shape that is the deep-link contract:
 * `/:accountId/rooms/:roomId` plus `?thread=` / `?event=` query params.
 * A Tauri-conditional hash fallback is M-W12's problem if the `file://`
 * WebView needs one.
 *
 * `services` is injectable for tests; the app builds the real graph once.
 */
export function App({
  services,
  platform,
  storage,
}: {
  services?: AppServices
  /**
   * The transport `createServices` should build on. Threaded from `AppRoot`
   * rather than defaulted here: the shell selects its platform at boot, and a
   * default would silently rebuild the graph on the browser's `fetch` — the
   * server probe would succeed and every request after it would go through the
   * webview, failing on CORS or as mixed content (ADR 0102 § 2). The symptom
   * is a "Load failed" banner and a socket stuck reconnecting, with nothing
   * naming the cause.
   */
  platform?: Platform
  storage?: Storage
}) {
  const [oauthDeepLinkError, setOauthDeepLinkError] = useState<string | null>(
    null,
  )
  const svc = useMemo(
    // Positional: (storage, sessionStorage, platform). Passing the platform
    // second would land it in the sessionStorage slot.
    () => services ?? createServices(storage, undefined, platform),
    // eslint-disable-next-line react-hooks/exhaustive-deps -- build the real graph exactly once
    [],
  )

  useEffect(() => applyTheme(svc.settings, document.documentElement), [svc])
  useEffect(() => connectSettingsPersistence(svc.settings), [svc])
  // Above the sign-in gate, so the signed-out screen's links (the privacy
  // policy's) open in the browser too, not only the shell's.
  useExternalLinks(svc.platform)
  // Likewise page zoom (ADR 0107): applied and bound on the sign-in screen too.
  usePageZoom(svc.platform.setZoom, {
    level: svc.settings.zoom.value,
    get: () => svc.settings.zoom.value,
    set: (level) => {
      svc.settings.zoom.value = level
    },
  })
  useEffect(
    () => applyAppBadge(svc.settings, svc.rooms, svc.platform.setIconBadge),
    [svc],
  )
  // The stored preference drives instrumentation; `?perf=1` still wins for a
  // single session, since `perfEnabled` latches it before this runs.
  useEffect(() => {
    if (!perfEnabled()) {
      setPerfEnabled(svc.settings.perfMarks.value)
    }
  }, [svc, svc.settings.perfMarks.value])
  // The readout is a separate choice from recording, and unlike recording it
  // is not latched: it can be shown and hidden within a session.
  useEffect(() => {
    setPerfOverlay(svc.settings.perfOverlay.value)
  }, [svc, svc.settings.perfOverlay.value, svc.settings.perfMarks.value])
  // A file dropped outside a drop target must not navigate the window away
  // from the app (see `preventStrayFileDrops`).
  useEffect(() => preventStrayFileDrops(), [])
  useVisualViewportShell(svc.settings)
  useStandaloneKeyboardAccessoryInset()
  useInstallPromptCapture()

  // Notice a new build and, when it costs the user nothing, apply it (ADR
  // 0087). Runs signed out too: the sign-in screen is as capable of being a
  // stale bundle as any other, and the manifest needs no auth. Which builds
  // this applies to, and why it excludes two of them, is `autoRefreshApplies`.
  useEffect(() => {
    if (
      !autoRefreshApplies({
        isDev: import.meta.env.DEV,
        updatesFromOrigin: svc.platform.updatesFromOrigin,
      })
    ) {
      return
    }
    return startAutoRefresh({
      updates: svc.updates,
      currentVersion: BUILD_INFO.version,
      flush: () => svc.deviceState.flushPending(),
      hasUnsentWork: () => svc.timelines.hasUnsentWork,
    })
  }, [svc])

  // A browser's OAuth callback is redeemed whether or not a session already
  // exists. Signed out, it is the sign-in. Signed in, it is the sign-in a
  // credential change asked for (ADR 0109 `recent_sign_in_required`), and
  // routing it into the shell instead would drop the code on a 404 page.
  // State rather than a read of `location`: `completeRedirect` rewrites the
  // URL, and with a session already live nothing else would re-render.
  const [completingCallback, setCompletingCallback] = useState(
    () => currentAppPathname() === '/oauth/callback',
  )
  // Stable, because `OAuthCallback` redeems in an effect that depends on it,
  // and an authorization code can be redeemed exactly once.
  const finishCallback = useCallback(() => setCompletingCallback(false), [])

  // Take the OAuth authorization code back off the OS (ADR 0102 § 3).
  //
  // A browser gets it as a navigation to `/oauth/callback`, handled by the
  // route branch below. A packaged build has no origin a browser can redirect
  // to, so the sign-in happens in the user's real browser (RFC 8252) and the
  // code arrives as a deep link on the app's registered scheme. `onDeepLink`
  // is null wherever there is no such channel, which is what makes this inert
  // in a browser rather than a second, competing callback path.
  useEffect(() => {
    const subscribe = svc.platform.onDeepLink
    if (subscribe === undefined || subscribe === null) {
      return
    }
    return subscribe((url) => {
      // Only the callback. The same scheme carries anything else the OS routes
      // to this app, and handing an unrelated URL to the token exchange would
      // burn the pending PKCE verifier for no reason.
      // A deep link on the app's own scheme, not a page URL: no base applies.
      // eslint-disable-next-line no-restricted-syntax -- see above
      if (!url.pathname.endsWith('/callback')) {
        return
      }
      // A new callback supersedes whatever the last one said. Without this the
      // banner outlives the attempt it describes: nothing else ever cleared
      // it, so a failure stayed on screen through the retry that followed and
      // reappeared on the next sign-out.
      setOauthDeepLinkError(null)
      void svc.auth.completeOAuthRedirect(url).then((result) => {
        if (!result.ok) {
          setOauthDeepLinkError(result.message)
        }
      })
    })
  }, [svc])

  // Signing in ends whatever the last callback failed at. The banner lives on
  // this component, which outlives the signed-out screen, so without this a
  // failure from before a successful sign-in is still in state and renders
  // again the moment the user signs out.
  useEffect(() => {
    if (svc.auth.signedIn.value) {
      setOauthDeepLinkError(null)
    }
  }, [svc, svc.auth.signedIn.value])

  // Hold the live socket open only while signed in; sign-out tears it down
  // (M-W6, ADR 0061). Reconnect/backoff on unexpected drops arrives in step 3.
  useEffect(() => {
    if (!svc.auth.signedIn.value) {
      return
    }
    svc.live.start()
    return () => svc.live.stop()
  }, [svc, svc.auth.signedIn.value])

  return (
    <ServicesContext.Provider value={svc}>
      {completingCallback ? (
        <OAuthCallback onDone={finishCallback} />
      ) : svc.auth.signedIn.value ? (
        <Shell />
      ) : (
        <SignedOut error={oauthDeepLinkError} />
      )}
      <PerfOverlay />
    </ServicesContext.Provider>
  )
}

function useInstallPromptCapture(): void {
  useEffect(() => setupInstallPromptCapture(window), [])
}

function useVisualViewportShell(settings: AppServices['settings']): void {
  useEffect(() => {
    const root = document.documentElement
    const viewport = window.visualViewport
    const clear = () => {
      root.style.removeProperty('--app-viewport-top')
      root.style.removeProperty('--app-viewport-left')
      root.style.removeProperty('--app-viewport-width')
      root.style.removeProperty('--app-viewport-height')
      delete root.dataset.keyboard
    }
    if (viewport == null) {
      clear()
      return
    }
    /** The visual viewport's height with no keyboard, at its current width. */
    let resting: { width: number; height: number } | null = null
    const update = () => {
      // A short visual viewport is only legitimate while the keyboard is up or
      // the page is pinch-zoomed. When neither holds, the reading is stale:
      // iOS does not reliably fire a viewport `resize` when the keyboard goes
      // away *with* the element that had focus — closing a thread panel or
      // following a link unmounts the focused composer, and the dismissal
      // arrives with no event. Pinning the fixed shell to that stale height
      // would leave it covering only the top of the screen with bare
      // background below, so fall back to the CSS `100dvh` sizing and let the
      // next real event take over.
      if (isViewportHeightStale(viewport)) {
        perfMark('timeline:keyboard:viewport-stale', {
          height: viewport.height,
          innerHeight: window.innerHeight,
          editableFocused: isEditableFocused(),
        })
        clear()
        return
      }
      perfMark('timeline:keyboard:viewport-update', {
        height: Math.round(viewport.height),
        offsetTop: Math.round(viewport.offsetTop),
        innerHeight: window.innerHeight,
        editableFocused: isEditableFocused(),
      })
      root.style.setProperty('--app-viewport-top', `${viewport.offsetTop}px`)
      root.style.setProperty('--app-viewport-left', `${viewport.offsetLeft}px`)
      root.style.setProperty('--app-viewport-width', `${viewport.width}px`)
      root.style.setProperty('--app-viewport-height', `${viewport.height}px`)
      // With the soft keyboard up the shell ends at the keyboard, which covers
      // the home indicator, so the bottom inset has nothing left to clear.
      // WebKit does not zero `safe-area-inset-bottom` for it: measured in the
      // shell on an iPhone 18 Pro Max, the inset read 34px throughout, and
      // the composer floated that far above the keyboard. `index.css` zeroes
      // `--safe-bottom` under this flag instead.
      //
      // The keyboard is judged against the tallest height seen at this width,
      // not `innerHeight`: WebKit shrinks the layout viewport to match about a
      // frame after the keyboard lands (`vvH=541 innerH=541`), so
      // `innerHeight` loses sight of it. The keyboard and pinch zoom only ever
      // make the visual viewport shorter, so the tallest reading is the one
      // with neither.
      //
      // A new width (a rotation, an iPad window resize) starts again, seeded
      // from the screen rather than from its own first reading: that reading
      // can already be keyboard-short — rotating mid-typing — and a seed that
      // low would never see the keyboard at that width at all.
      const width = Math.round(viewport.width)
      if (resting === null || resting.width !== width) {
        resting = { width, height: screenHeightAcross(width) }
      }
      resting.height = Math.max(
        resting.height,
        window.innerHeight,
        viewport.height,
      )
      if (isSoftKeyboardUp(viewport, resting.height)) {
        root.dataset.keyboard = 'open'
      } else {
        delete root.dataset.keyboard
      }
    }
    // The keyboard leaves over about a frame, and a blur that comes from the
    // focused node being removed reports the pre-dismissal size, so re-measure
    // once the event loop has drained (the `focusout` idiom used for the
    // accessory inset below).
    const updateAfterBlur = () => setTimeout(update)
    update()
    viewport.addEventListener('resize', update)
    viewport.addEventListener('scroll', update)
    window.addEventListener('orientationchange', update)
    window.addEventListener('resize', update)
    window.addEventListener('pageshow', update)
    document.addEventListener('focusin', update)
    document.addEventListener('focusout', updateAfterBlur)
    // `html`/`body`/`#app` are `height: 100%; overflow: hidden` — the page
    // itself is never meant to scroll; `.timeline` is the one scrollable
    // region. iOS Safari's own "keep the focused control visible" heuristic
    // does not know that: focusing the composer (fixed/sticky, not in normal
    // flow) while the keyboard is up, then dragging inside `.timeline`, can
    // make Safari nudge the *document's* scroll position regardless — moving
    // everything positioned off `--app-viewport-top` (composer included) away
    // from the keyboard it's meant to sit on, with a gap of plain page
    // background left behind. Snap it back the instant it happens.
    // A 60fps capture showed `offsetTop` oscillating every frame (57 → 9 → 28 →
    // 16 → 32 → 14) with a reset interleaved through it, and since `scrollTo`
    // moves `visualViewport.offsetTop`, which is what `--app-viewport-top`
    // positions the shell from, the correction may be driving the oscillation
    // rather than damping it. `pageScrollResetArmed` (module scope) gates the
    // experiment; disarmed, the mark is renamed rather than dropped, so a
    // recording proves which arm is live and still reports the same numbers.
    // Read per event, not per render: the listeners below must not be torn
    // down and re-added when the checkbox flips mid-session.
    const isArmed = () =>
      pageScrollResetOverride ?? settings.pageScrollReset.value
    const resetPageScroll = () => {
      if (window.scrollX !== 0 || window.scrollY !== 0) {
        const armed = isArmed()
        perfMark(
          armed
            ? 'timeline:keyboard:page-scroll-reset'
            : 'timeline:keyboard:page-scroll-observed',
          { scrollX: window.scrollX, scrollY: window.scrollY },
        )
        if (armed) {
          window.scrollTo(0, 0)
        }
      }
    }
    window.addEventListener('scroll', resetPageScroll)
    return () => {
      viewport.removeEventListener('resize', update)
      viewport.removeEventListener('scroll', update)
      window.removeEventListener('orientationchange', update)
      window.removeEventListener('resize', update)
      window.removeEventListener('pageshow', update)
      document.removeEventListener('focusin', update)
      document.removeEventListener('focusout', updateAfterBlur)
      window.removeEventListener('scroll', resetPageScroll)
      clear()
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps -- `pageScrollReset` is read per event inside `isArmed`, so the listeners must not be rebound when it flips
  }, [])
}

/** How far under the layout viewport counts as a shrink, not rounding (px). */
const VIEWPORT_SHRINK_EPSILON = 1
/** How far `scale` may drift from 1 and still count as un-zoomed. */
const VIEWPORT_ZOOM_EPSILON = 0.01

/**
 * Whether `viewport.height` is shorter than the window for no reason we can
 * see — no editable focused (so no keyboard) and no pinch zoom. Browsers that
 * do not report `scale` are left alone: without it a zoom cannot be told from
 * a stale reading, and the event listeners still correct the common cases.
 */
function isViewportHeightStale(viewport: VisualViewport): boolean {
  return (
    !isEditableFocused() &&
    typeof viewport.scale === 'number' &&
    viewport.scale <= 1 + VIEWPORT_ZOOM_EPSILON &&
    viewport.height < window.innerHeight - VIEWPORT_SHRINK_EPSILON
  )
}

/**
 * How far the visual viewport must shrink before it counts as a soft keyboard
 * rather than a hardware keyboard's shortcut bar, which leaves the home
 * indicator exposed (px).
 */
const SOFT_KEYBOARD_MIN_PX = 120

/**
 * The screen's extent along the vertical axis for a viewport `width` wide.
 * iOS reports `screen` in portrait whatever the orientation, so this is the
 * side the width is not. `0` where the screen is not reported (jsdom), which
 * leaves the resting height to the viewport's own readings.
 */
function screenHeightAcross(width: number): number {
  const { width: screenWidth, height: screenHeight } = window.screen ?? {
    width: 0,
    height: 0,
  }
  return Math.abs(width - screenWidth) <= Math.abs(width - screenHeight)
    ? screenHeight
    : screenWidth
}

/**
 * Whether the soft keyboard is covering the bottom of the screen, given the
 * height the viewport has with no keyboard at all.
 */
function isSoftKeyboardUp(
  viewport: VisualViewport,
  restingHeight: number,
): boolean {
  return (
    isEditableFocused() &&
    (typeof viewport.scale !== 'number' ||
      viewport.scale <= 1 + VIEWPORT_ZOOM_EPSILON) &&
    viewport.height < restingHeight - SOFT_KEYBOARD_MIN_PX
  )
}

/** Whether focus sits in a text field — the app's proxy for "keyboard up". */
function isEditableFocused(): boolean {
  const active = document.activeElement
  return (
    active instanceof HTMLElement &&
    (active.matches('textarea, input') ||
      active.getAttribute('contenteditable') === 'true')
  )
}

function useStandaloneKeyboardAccessoryInset(): void {
  useEffect(() => {
    const root = document.documentElement
    const standaloneMedia = window.matchMedia?.('(display-mode: standalone)')
    const clear = () => {
      root.style.removeProperty('--app-keyboard-accessory-inset')
      root.style.removeProperty('--app-standalone-composer-bottom-padding')
    }
    const update = () => {
      const editableFocused = isEditableFocused()
      if (isApplePlatform() && isInstalledDisplay(standaloneMedia)) {
        root.style.setProperty(
          '--app-standalone-composer-bottom-padding',
          '4px',
        )
        if (editableFocused) {
          root.style.setProperty('--app-keyboard-accessory-inset', '4px')
        } else {
          root.style.removeProperty('--app-keyboard-accessory-inset')
        }
      } else {
        clear()
      }
    }

    update()
    document.addEventListener('focusin', update)
    const updateAfterBlur = () => setTimeout(update)
    document.addEventListener('focusout', updateAfterBlur)
    standaloneMedia?.addEventListener?.('change', update)
    return () => {
      document.removeEventListener('focusin', update)
      document.removeEventListener('focusout', updateAfterBlur)
      standaloneMedia?.removeEventListener?.('change', update)
      clear()
    }
  }, [])
}

function isReloadOrRestoreNavigation(): boolean {
  const [entry] = performance.getEntriesByType(
    'navigation',
  ) as PerformanceNavigationTiming[]
  if (entry !== undefined) {
    return entry.type === 'reload' || entry.type === 'back_forward'
  }

  const legacyNavigation = (
    performance as Performance & {
      navigation?: {
        type: number
        TYPE_RELOAD: number
        TYPE_BACK_FORWARD: number
      }
    }
  ).navigation
  return (
    legacyNavigation !== undefined &&
    (legacyNavigation.type === legacyNavigation.TYPE_RELOAD ||
      legacyNavigation.type === legacyNavigation.TYPE_BACK_FORWARD)
  )
}

/** The signed-out state: the auth provider's bootstrap UI. */
function SignedOut({ error }: { error?: string | null }) {
  const { auth } = useServices()
  const [privacyOpen, setPrivacyOpen] = useState(false)
  const privacy = usePrivacyInPlace(privacyOpen, setPrivacyOpen)
  // The form stays mounted under the policy, only hidden: unmounting it lost
  // a half-typed token, an SSO choice or an error the user came back for.
  return (
    <>
      {privacy.page}
      <main class="signin" hidden={privacy.page !== null}>
        <h1>axon</h1>
        <p>Sign in with SSO or a server-issued access token.</p>
        {error != null && (
          <p class="server-setup-error" role="alert">
            {error}
          </p>
        )}
        <auth.LoginBootstrap />
        <ServerFooter />
        {privacy.link}
      </main>
    </>
  )
}

/**
 * Which server this is, and a way off it.
 *
 * Signing out clears the credential but keeps the server, so without this a
 * packaged build has no route back to the setup screen: Settings is behind the
 * signed-in shell, and the sign-in form itself cannot help. Pointing the app at
 * the wrong address — or at one that has stopped answering — left the only
 * remedy as deleting the app's data directory by hand.
 *
 * Absent in a browser, where the server is the origin and not a choice.
 */
function ServerFooter() {
  const { auth, platform } = useServices()
  const [failed, setFailed] = useState(false)
  if (platform.defaultApiBaseUrl !== null) {
    return null
  }
  // The graph's platform, not a fresh `browserPlatform()` — that one answers
  // `'/'` for its default, so with nothing stored this would read "Connected
  // to /." in the one build that has no same-origin server to be connected to.
  const current = resolveApiBaseUrl(undefined, platform)
  return (
    <p class="signin-server muted">
      {current === null ? 'No server configured.' : `Connected to ${current}.`}{' '}
      <button
        type="button"
        class="link-button"
        onClick={() => {
          setFailed(false)
          void disconnectFromServer(
            appLocalStorage(),
            () => auth.clearToken(),
            undefined,
            undefined,
            platform.secureStorage,
          ).then((reloaded) => setFailed(!reloaded))
        }}
      >
        Use a different server
      </button>
      {failed && (
        <span class="error" role="alert">
          {' '}
          Could not finish signing out, so the server was not changed. Try
          again.
        </span>
      )}
    </p>
  )
}

function OAuthCallback({ onDone }: { onDone: () => void }) {
  const { auth } = useServices()
  const [message, setMessage] = useState('Completing sign-in...')
  const [failed, setFailed] = useState(false)

  useEffect(() => {
    let cancelled = false
    void auth
      .completeOAuthRedirect(new URL(window.location.href))
      .then((result) => {
        if (cancelled) {
          return
        }
        if (result.ok) {
          onDone()
          return
        }
        setFailed(true)
        setMessage(result.message)
      })
    return () => {
      cancelled = true
    }
  }, [auth, onDone])

  return (
    <main class="signin">
      <h1>axon</h1>
      <p class={failed ? 'error' : 'muted'}>{message}</p>
      {failed && (
        <a href={appUrl('/')}>
          {auth.signedIn.value ? 'Back to Axon' : 'Back to sign in'}
        </a>
      )}
    </main>
  )
}

/**
 * The signed-in shell. The location provider wraps the chrome, not the
 * reverse. It is preact-iso's, speaking app paths under this instance's base
 * (ADR 0144 § 4).
 */
function Shell() {
  return (
    <BaseLocationProvider>
      <ShellChrome />
    </BaseLocationProvider>
  )
}

const MIN_TIMELINE_WIDTH = 320
const MIN_ROOM_LIST_WIDTH = 192

function availableSidebarWidthMaximum(): number {
  return Math.max(
    SIDEBAR_WIDTH_MIN,
    Math.min(SIDEBAR_WIDTH_MAX, window.innerWidth - MIN_TIMELINE_WIDTH),
  )
}

interface PaneResize {
  width: number
  minimum: number
  maximum: () => number
  onResize: (width: number) => void
}

/** One pane-edge control: click to collapse, drag or arrow-key to resize. */
function PaneHandle({
  pane,
  collapsed,
  resize,
  onToggle,
}: {
  pane: 'rooms' | 'spaces'
  collapsed: boolean
  resize?: PaneResize
  onToggle: () => void
}) {
  const drag = useRef<{
    pointerId: number
    startX: number
    startWidth: number
    moved: boolean
  } | null>(null)
  const suppressClick = useRef(false)
  const isRooms = pane === 'rooms'
  const shortcut = isRooms ? KEYS.toggleSidebar : KEYS.toggleSpaces
  const label = `${collapsed ? 'Show' : 'Hide'} ${pane}`
  const resizable = !collapsed && resize !== undefined
  const clamp = (width: number, bounds: PaneResize) =>
    Math.round(Math.max(bounds.minimum, Math.min(bounds.maximum(), width)))

  return (
    <button
      type="button"
      class={`pane-collapse-tab ${isRooms ? 'sidebar-collapse-tab' : 'space-pane-collapse-tab'}${resizable ? ' pane-resize-tab' : ''}`}
      aria-expanded={!collapsed}
      aria-controls={isRooms ? 'room-sidebar' : 'spaces-pane'}
      aria-label={label}
      title={`${hint(label, shortcut)}${resizable ? '; drag or use arrow keys to resize' : ''}`}
      aria-keyshortcuts={keyAria(shortcut)}
      onPointerDown={(event) => {
        if (event.button !== 0 || drag.current !== null) return
        suppressClick.current = false
        if (!resizable) return
        drag.current = {
          pointerId: event.pointerId,
          startX: event.clientX,
          startWidth: clamp(resize.width, resize),
          moved: false,
        }
        event.currentTarget.setPointerCapture(event.pointerId)
      }}
      onPointerMove={(event) => {
        const start = drag.current
        if (!resizable || start?.pointerId !== event.pointerId) return
        const distance = event.clientX - start.startX
        if (!start.moved && Math.abs(distance) <= 2) return
        start.moved = true
        resize.onResize(clamp(start.startWidth + distance, resize))
      }}
      onPointerUp={(event) => {
        const start = drag.current
        if (start?.pointerId !== event.pointerId) return
        suppressClick.current = start.moved
        drag.current = null
        event.currentTarget.releasePointerCapture(event.pointerId)
      }}
      onLostPointerCapture={(event) => {
        if (drag.current?.pointerId === event.pointerId) drag.current = null
      }}
      onKeyDown={(event) => {
        if (!resizable) return
        const width = clamp(resize.width, resize)
        let next: number | null = null
        if (event.key === 'ArrowLeft') next = width - 16
        if (event.key === 'ArrowRight') next = width + 16
        if (event.key === 'Home') next = resize.minimum
        if (event.key === 'End') next = resize.maximum()
        if (next === null) return
        event.preventDefault()
        resize.onResize(clamp(next, resize))
      }}
      onClick={(event) => {
        const dragged = suppressClick.current
        suppressClick.current = false
        if (!dragged || event.detail === 0) onToggle()
      }}
    >
      <span aria-hidden="true">{collapsed ? '›' : '‹'}</span>
    </button>
  )
}

/**
 * Header plus the two panes (ADR 0062). Separate from `Shell` because
 * `useLocation` reads the context `Shell` itself only *renders* — a hook call
 * up there would see no provider — and both the topbar and the panes need the
 * current layout mode.
 *
 * The sidebar stays mounted in every mode and is hidden with CSS. Unmounting
 * it on a room switch would throw away its scroll position and the room list's
 * session-only name/account filters.
 */
/** Where a notification tap lands. A thread reply opens that thread. */
function notificationPath(click: NotificationClick): string {
  const eventId = click.eventId ?? null
  const threadRootId = click.threadRootId ?? null
  if (threadRootId !== null && eventId !== null) {
    return localThreadEventPath(
      click.accountId,
      click.roomId,
      threadRootId,
      eventId,
    )
  }
  return localRoomPath(click.accountId, click.roomId, eventId)
}

function ShellChrome() {
  const location = useLocation()
  const { path, query } = location
  const {
    incomingShares,
    accounts,
    favourites,
    rooms,
    search,
    settings,
    spaces,
    threadUnread,
    verification,
    platform: svcPlatform,
    timelineMediaExpanded,
  } = useServices()
  const pendingShareCount = incomingShares?.pending.value.length ?? 0
  const pendingSharesUnavailable = incomingShares?.unavailable.value ?? false
  const sharingSessionError = incomingShares?.sessionError.value ?? null
  const firstRun = awaitingFirstAccount(accounts)
  const mode = layoutMode(path, firstRun)
  perfMark('shell:render', { path, mode })
  const collapsed = settings.sidebarCollapsed.value
  const sidebarWidth = settings.sidebarWidth.value
  const spacesPaneWidth = settings.spacesPaneWidth.value
  const roomSidebar = useRef<HTMLElement>(null)
  const [helpOpen, setHelpOpen] = useState(false)
  const [unreadThreadsOpen, setUnreadThreadsOpen] = useState(false)
  const [verificationInboxOpen, setVerificationInboxOpen] = useState(false)
  const [jumpAction, setJumpActionState] = useState<(() => void) | null>(null)
  const [roomLinkJoinError, setRoomLinkJoinError] = useState<string | null>(
    null,
  )
  const [pendingMatrixJoin, setPendingMatrixJoin] =
    useState<PendingMatrixJoin | null>(null)
  const [roomChrome, setRoomChromeState] = useState<{
    title: string | null
    action: (() => void) | null
    pinned: PinnedMessagesToggleProps | null
  }>({ title: null, action: null, pinned: null })
  const singlePane = useMediaQuery(SINGLE_PANE_QUERY)
  // The search overlay is URL-addressed (ADR 0066): mounted while `?search=`
  // is present (even empty), so a shared link restores it and Back closes it.
  const searchOpen = typeof query.search === 'string'
  const sasOpen = verification.openFlow.value !== null
  const pickerTarget = verification.picker.value
  const pickerOpen = pickerTarget !== null
  const exclusiveModal = sasOpen || pickerOpen
  const verificationInboxCount = verification.inboxCount.value

  // Open the room a notification tap names. A thread reply is not on the main
  // timeline, so that tap keeps the thread open. The platform holds a tap that
  // reached the page before this shell mounted, and delivers it on subscribe.
  useEffect(() => {
    const subscribe = svcPlatform.onNotificationClick
    if (subscribe === null) {
      return
    }
    return subscribe((click) => {
      location.route(notificationPath(click))
    })
  }, [svcPlatform, location])

  useEffect(() => {
    if (!exclusiveModal) {
      return
    }
    setHelpOpen(false)
    setUnreadThreadsOpen(false)
    setVerificationInboxOpen(false)
    if (searchOpen) {
      // Replace, not push: the user did not close search, an exclusive modal
      // (SAS or the device picker) did. A pushed entry would make Back re-open
      // the overlay.
      location.route(withoutSearchParam(location.url), true)
    }
  }, [exclusiveModal, searchOpen, location])
  const accountsLoading = accounts.loading.value
  const accountsError = accounts.error.value
  const roomListLoading = rooms.loading.value
  const roomEntries = rooms.rooms.value
  const roomTitles = rooms.titles.value
  const joinedSpaces = useMemo(
    () => roomEntries.filter((room) => room.room_type === 'm.space'),
    [roomEntries],
  )
  const hasSpaces = joinedSpaces.length > 0
  // Auto-hiding a lone space is tracked separately from a deliberate collapse:
  // single-pane widths have no toggle at all, so a persisted manual collapse
  // would otherwise be unrecoverable there (see index.css).
  const spacesPaneAutoHidden =
    !settings.spacesPaneCollapsed.value &&
    settings.spacesPaneAutoHide.value &&
    joinedSpaces.length <= 1
  const spacesPaneCollapsed =
    settings.spacesPaneCollapsed.value || spacesPaneAutoHidden
  const unreadThreadCount = threadUnread.count.value
  const roomTitleButton = useRef<HTMLButtonElement>(null)
  const startupThreadScrubbed = useRef(false)
  const inboundMatrixHandled = useRef<string | null>(null)
  const priorRoom = useRef(currentRoomFromPath(path))

  useEffect(() => {
    const current = currentRoomFromPath(path)
    const previous = priorRoom.current
    if (previous === null && current !== null) {
      // A search result can be opened from settings, accounts, or the room
      // list. Consume its one-shot preservation here so it cannot leak into a
      // later unrelated room switch.
      search.consumeResultJumpPreservation()
    }
    if (
      previous !== null &&
      (current === null ||
        current.accountId !== previous.accountId ||
        current.roomId !== previous.roomId)
    ) {
      if (!search.consumeResultJumpPreservation()) {
        search.clear()
      }
    }
    priorRoom.current = current
  }, [path, search])

  const openHelp = (event: KeyboardEvent) => {
    if (sasOpen) {
      event.preventDefault()
      return
    }
    event.preventDefault()
    verification.closePicker()
    setHelpOpen(true)
  }

  const toggleSidebar = (event: KeyboardEvent) => {
    if (mode === 'utility' || singlePane) {
      return // no sidebar here to collapse
    }
    event.preventDefault()
    settings.sidebarCollapsed.value = !collapsed
  }

  const openSearch = (event?: KeyboardEvent) => {
    if (sasOpen) {
      event?.preventDefault()
      return
    }
    event?.preventDefault()
    verification.closePicker()
    if (!searchOpen) {
      const lastQuery = search.lastQuery.value
      location.route(
        withSearchParam(
          location.url,
          lastQuery === null ? '' : serializeSearchTokens(lastQuery),
          search.lastSort.value,
        ),
      )
    }
  }
  const toggleSpacesPane = useCallback(() => {
    settings.spacesPaneAutoHide.value = false
    settings.spacesPaneCollapsed.value = !spacesPaneCollapsed
  }, [settings, spacesPaneCollapsed])
  const stepSpace = useCallback(
    (direction: -1 | 1) => {
      const next = adjacentSpace(
        spaces,
        settings.spaceOrder.value,
        rooms.titles.value,
        direction,
      )
      if (next === undefined) return
      settings.spacesPaneAutoHide.value = false
      settings.spacesPaneCollapsed.value = false
      spaces.selected.value = next
    },
    [rooms, settings, spaces],
  )
  const setJumpAction = useCallback((action: (() => void) | null) => {
    setJumpActionState(() => action)
  }, [])
  const setRoomChrome = useCallback(
    (
      title: string | null,
      action: (() => void) | null,
      pinned: PinnedMessagesToggleProps | null = null,
    ) => {
      setRoomChromeState({ title, action, pinned })
    },
    [],
  )
  const shellActions = useMemo(
    () => ({
      jumpAction,
      setJumpAction,
      openUnreadThreads: () => {
        if (sasOpen) {
          return
        }
        verification.closePicker()
        setUnreadThreadsOpen(true)
      },
      roomTitle: roomChrome.title,
      roomInfoAction: roomChrome.action,
      setRoomChrome,
    }),
    [
      jumpAction,
      roomChrome,
      sasOpen,
      setJumpAction,
      setRoomChrome,
      verification,
    ],
  )
  const mobileRoomChrome = mode === 'room' && singlePane

  useLayoutEffect(() => {
    perfMark('shell:layout-effect', { path, mode })
    perfMarkFrames('shell:post-layout')
    if (startupThreadScrubbed.current) {
      return
    }
    startupThreadScrubbed.current = true
    if (typeof query.thread !== 'string' || !isReloadOrRestoreNavigation()) {
      return
    }
    const params = new URLSearchParams(window.location.search)
    params.delete('thread')
    const nextQuery = params.toString()
    location.route(`${path}${nextQuery === '' ? '' : `?${nextQuery}`}`, true)
  }, [location, mode, path, query.thread])

  useEffect(() => {
    if (mobileRoomChrome) {
      roomTitleButton.current?.focus()
    }
  }, [mobileRoomChrome, path])

  useEffect(() => {
    const onShowHelp = () => {
      if (verification.openFlow.value !== null) {
        return
      }
      verification.closePicker()
      setHelpOpen(true)
    }
    window.addEventListener(SHOW_HELP_EVENT, onShowHelp)
    return () => window.removeEventListener(SHOW_HELP_EVENT, onShowHelp)
  }, [verification])
  useShowPrivacyRequest(() => {
    setHelpOpen(false)
    location.route('/privacy')
  })
  useEffect(() => {
    if (accountsLoading) {
      void accounts.refresh()
    }
  }, [accounts, accountsLoading])
  // First run (ADR 0148 § 4). `/accounts` is exempt as well as the page
  // itself: its own redirect carries the query string (`?recover=…`) across,
  // and this one would drop it. The query of any other path is dropped on
  // purpose: it belonged to a page the user could not open.
  useEffect(() => {
    if (
      firstRun &&
      path !== SETTINGS_ACCOUNTS_PATH &&
      path !== LEGACY_ACCOUNTS_PATH
    ) {
      location.route(SETTINGS_ACCOUNTS_PATH, true)
    }
  }, [firstRun, location, path])
  useEffect(() => {
    const raw =
      typeof query.matrixLink === 'string'
        ? query.matrixLink
        : typeof query.matrix === 'string'
          ? query.matrix
          : null
    if (
      raw === null ||
      raw === inboundMatrixHandled.current ||
      accountsLoading ||
      accountsError !== null ||
      roomListLoading
    ) {
      return
    }
    const accountId = accountIdForRoomEntry(
      path,
      accounts.accounts.value,
      settings.activeAccountId.value,
    )
    if (accountId === null) {
      return
    }
    inboundMatrixHandled.current = raw
    const reference = parseMatrixRoomReference(raw)
    if (reference === null) {
      scrubMatrixQuery(location)
      return
    }
    const resolved = resolveMatrixToRoomLink(raw, {
      accountId,
      rooms: roomEntries,
      roomTitles,
    })
    if (resolved?.action === 'open') {
      // The app path: `href` already carries the base, which `route()` adds.
      location.route(resolved.path, true)
      return
    }
    const account = accounts.accounts.value.find(
      (candidate) => candidate.account_id === accountId,
    )
    scrubMatrixQuery(location)
    setPendingMatrixJoin({
      accountId,
      accountUserId: account?.user_id ?? null,
      reference,
      joining: false,
      error: null,
    })
  }, [
    accounts.accounts.value,
    accountsError,
    accountsLoading,
    location,
    path,
    query.matrix,
    query.matrixLink,
    roomEntries,
    roomListLoading,
    roomTitles,
    rooms,
    settings.activeAccountId.value,
  ])
  const cancelPendingMatrixJoin = useCallback(() => {
    setPendingMatrixJoin(null)
  }, [])
  const confirmPendingMatrixJoin = useCallback(() => {
    const pending = pendingMatrixJoin
    if (pending === null || pending.joining) {
      return
    }
    setPendingMatrixJoin({ ...pending, joining: true, error: null })
    void rooms
      .joinRoom(
        pending.accountId,
        pending.reference.roomIdOrAlias,
        pending.reference.serverNames,
      )
      .then((result) => {
        if (!result.ok) {
          setPendingMatrixJoin((current) =>
            current?.accountId === pending.accountId &&
            current.reference === pending.reference
              ? { ...current, joining: false, error: result.message }
              : current,
          )
          return
        }
        setPendingMatrixJoin((current) =>
          current?.accountId === pending.accountId &&
          current.reference === pending.reference
            ? null
            : current,
        )
        location.route(
          localRoomPath(
            pending.accountId,
            result.roomId,
            pending.reference.eventId,
          ),
        )
      })
  }, [location, pendingMatrixJoin, rooms])
  useEffect(() => {
    // `openExternal` is null exactly when the browser's own defaults are right,
    // which makes it the honest test for "this build has tabs". A packaged
    // build has one window, no tabs and no back button.
    const hasTabs = svcPlatform.openExternal === null
    const onClick = (event: MouseEvent) => {
      if (event.defaultPrevented) {
        return
      }
      // `auxclick` covers every non-primary button, right-click included, and
      // a context menu is not a request to open anything. Only the middle
      // button is a navigation gesture.
      if (event.type === 'auxclick' && event.button !== 1) {
        return
      }
      // A modified or non-primary click belongs to the browser: ctrl/cmd opens
      // a tab, shift a window, and taking those here would break both — see
      // `app.test.tsx`. None of that exists in the shell, where the same click
      // instead sends the only window to the page and strands the user with no
      // way back, so there every click is ours to answer.
      if (
        hasTabs &&
        (event.button !== 0 ||
          event.ctrlKey ||
          event.metaKey ||
          event.altKey ||
          event.shiftKey)
      ) {
        return
      }
      const anchor = (event.target as Element | null)?.closest?.('a[href]')
      if (!(anchor instanceof HTMLAnchorElement)) {
        return
      }
      if (anchor.download !== '') {
        return
      }
      const reference = parseMatrixRoomReference(anchor.href)
      if (reference === null) {
        // Not a room link: `useExternalLinks`, mounted above every screen,
        // owns the rest.
        return
      }
      const accountId = accountIdForRoomEntry(
        path,
        accounts.accounts.value,
        settings.activeAccountId.value,
      )
      if (accountId === null) {
        return
      }
      event.preventDefault()
      setRoomLinkJoinError(null)
      void joinMatrixRoomReference(location, rooms, accountId, reference).then(
        (result) => {
          if (!result.ok) {
            setRoomLinkJoinError(
              `Could not join ${reference.roomIdOrAlias}: ${result.message}`,
            )
          }
        },
      )
    }
    document.addEventListener('click', onClick)
    // A middle click raises `auxclick`, not `click`, in every engine this runs
    // on. In a browser that is the tab-opening gesture and must be left alone;
    // in the shell it is one more way to lose the window, so listen for it
    // there and nowhere else.
    if (!hasTabs) {
      document.addEventListener('auxclick', onClick)
    }
    return () => {
      document.removeEventListener('click', onClick)
      document.removeEventListener('auxclick', onClick)
    }
  }, [
    accounts.accounts.value,
    location,
    path,
    rooms,
    svcPlatform,
    settings.activeAccountId.value,
  ])

  useShortcuts({
    // Bare characters, so `useShortcuts` already withholds them while typing.
    '?': openHelp,
    '/': openSearch,
  })
  // The native shell (ADR 0107) is not a browser, so it can take the
  // platform's standard chords that a page never could. Only the primary
  // modifier counts: on macOS `Ctrl-F`/`Ctrl-N` are text-field cursor keys.
  const native = isTauriRuntime()
  const setTimelineMediaVisibility =
    (expanded: boolean) => (event: KeyboardEvent) => {
      event.preventDefault()
      timelineMediaExpanded.value = expanded
    }
  useShortcuts(
    {
      // Search's modifier twin (ADR 0066), reachable from the composer.
      'mod+shift+f': (event) => {
        if (isApplePlatform()) {
          return
        }
        openSearch(event)
      },
      'mod+g': (event) => {
        // In a native Mac app ⌘-G means Find Next, not Find; the shell has ⌘-F.
        if (!isApplePlatform() || native) {
          return
        }
        openSearch(event)
      },
      'mod+f': (event) => {
        if (!native || !isPrimaryModifier(event)) {
          return
        }
        openSearch(event)
      },
      'mod+n': (event) => {
        if (!native || !isPrimaryModifier(event)) {
          return
        }
        event.preventDefault()
        location.route('/rooms/dm')
      },
      'mod+,': (event) => {
        if (!native || !isPrimaryModifier(event)) {
          return
        }
        event.preventDefault()
        location.route('/settings')
      },
      F1: (event) => {
        if (!native) {
          return
        }
        openHelp(event)
      },
      // The composer claims plain `mod+b` for bold before this runs (ADR 0123),
      // so the shifted twin is the sidebar toggle that survives typing.
      'mod+b': toggleSidebar,
      'mod+shift+b': toggleSidebar,
      'mod+alt+c': setTimelineMediaVisibility(false),
      'mod+alt+e': setTimelineMediaVisibility(true),
      'mod+alt+s': (event) => {
        if (mode === 'utility' || singlePane || !hasSpaces) return
        event.preventDefault()
        toggleSpacesPane()
      },
      // Safari reserves Command+Option+R for reload.
      [isApplePlatform() ? 'mod+alt+shift+s' : 'mod+alt+r']: (event) => {
        // Require the platform's primary modifier because `mod` folds
        // Command and Control together.
        // Unlike the other space chords this one is useful in single-pane mode,
        // where the picker is a horizontal strip and drag-and-drop is absent.
        if (!isPrimaryModifier(event) || mode === 'utility' || !hasSpaces)
          return
        event.preventDefault()
        spaces.reordering.value = !spaces.reordering.value
      },
      'mod+alt+shift+r': (event) => {
        // The room list is still on screen in single-pane chat. Utility pages
        // have no list to reorder.
        if (mode === 'utility') return
        event.preventDefault()
        favourites.toggleReordering()
      },
      'mod+alt+[': (event) => {
        if (mode === 'utility' || singlePane || !hasSpaces) return
        event.preventDefault()
        stepSpace(-1)
      },
      'mod+alt+]': (event) => {
        if (mode === 'utility' || singlePane || !hasSpaces) return
        event.preventDefault()
        stepSpace(1)
      },
      'mod+alt+m': (event) => {
        event.preventDefault()
        location.route('/rooms/dm')
      },
      // Closes Settings from any of its pages, not one step back to the phone
      // menu (ADR 0148 § 3). Not in first run, where `/` sends the user
      // straight back.
      Escape: (event) => {
        if (settingsPageOf(path) === null || firstRun) {
          return
        }
        event.preventDefault()
        location.route('/')
      },
      // Help must be reachable from the composer, where focus usually is, and
      // `?` never can be — it has to reach the textarea as a character.
      // Ctrl+Shift+/ reports `event.key === '?'` on a US layout and `/` on
      // others, so accept every spelling rather than guess the layout.
      'mod+/': openHelp,
      'mod+shift+/': openHelp,
      'mod+shift+?': openHelp,
    },
    { whileTyping: true },
  )

  return (
    <ShellActionsContext.Provider value={shellActions}>
      <div class={`shell${mobileRoomChrome ? ' mobile-room-shell' : ''}`}>
        <header class="topbar">
          {!mobileRoomChrome && (
            <div class="topbar-brand-lockup">
              <a href={appUrl('/')} class="brand topbar-brand">
                axon
              </a>
              <ConnectionIndicator />
            </div>
          )}
          {mobileRoomChrome && (
            <a
              href={appUrl('/')}
              class="ghost topbar-icon-button topbar-rooms-button"
              aria-label="Rooms"
              title="Rooms"
            >
              <MenuIcon />
            </a>
          )}
          {mobileRoomChrome && (
            <div class="topbar-room-heading">
              <button
                ref={roomTitleButton}
                type="button"
                class="topbar-room-title"
                aria-label="Open room information"
                title={`Room information (${SLASH_COMMAND.whereami})`}
                onClick={() => roomChrome.action?.()}
              >
                <span>{roomChrome.title ?? 'Room'}</span>
              </button>
              <ConnectionIndicator />
              {roomChrome.pinned !== null && (
                <PinnedMessagesToggle {...roomChrome.pinned} />
              )}
            </div>
          )}
          {mode === 'room' && jumpAction !== null && !singlePane && (
            <button
              type="button"
              class="ghost"
              aria-haspopup="dialog"
              title={`Jump to a date (${SLASH_COMMAND.jump})`}
              onClick={jumpAction}
            >
              Jump
            </button>
          )}
          <div class="topbar-actions">
            {verificationInboxCount > 0 && (
              <button
                type="button"
                class="ghost topbar-icon-button verification-chip"
                title="Device verification"
                aria-label={`Device verification, ${verificationInboxCount} pending`}
                aria-haspopup="dialog"
                onClick={() => {
                  const live = verification.inbox.value.filter(
                    (flow) => flow.stage !== 'done',
                  )
                  if (live.length === 1) {
                    verification.open(flowKey(live[0]))
                    return
                  }
                  if (sasOpen) {
                    return
                  }
                  verification.closePicker()
                  setVerificationInboxOpen(true)
                }}
              >
                <span class="topbar-count-badge">{verificationInboxCount}</span>
                <span class="topbar-label">Verification</span>
              </button>
            )}
            <button
              type="button"
              class="ghost topbar-icon-button unread-threads-button"
              title={`Unread threads (${SLASH_COMMAND.unreadthreads})`}
              aria-label={
                unreadThreadCount === 0
                  ? 'Unread threads'
                  : `Unread threads, ${unreadThreadCount}`
              }
              aria-haspopup="dialog"
              onClick={() => {
                if (sasOpen) {
                  return
                }
                verification.closePicker()
                setUnreadThreadsOpen(true)
              }}
            >
              <ThreadIcon />
              {unreadThreadCount > 0 && (
                <span class="topbar-count-badge">{unreadThreadCount}</span>
              )}
              <span class="topbar-label">Threads</span>
            </button>
            <button
              type="button"
              class="ghost topbar-icon-button"
              title={`Search messages (${SLASH_COMMAND.search}; ${keyLabel(KEYS.search)})`}
              aria-label="Search messages"
              aria-keyshortcuts={keyAria(KEYS.search)}
              aria-haspopup="dialog"
              onClick={() => openSearch()}
            >
              <SearchIcon />
              <span class="topbar-label">Search</span>
            </button>
            {(pendingShareCount > 0 ||
              pendingSharesUnavailable ||
              sharingSessionError !== null) && (
              <a
                href={appUrl('/pending-shares')}
                class="ghost topbar-icon-button"
                aria-label={
                  sharingSessionError !== null
                    ? 'Sharing needs sign-in refresh'
                    : pendingSharesUnavailable
                      ? 'Pending shares unavailable'
                      : `Pending shares, ${pendingShareCount}`
                }
                title={
                  sharingSessionError !== null
                    ? 'Sharing credentials are unavailable. Open to refresh sign-in.'
                    : pendingSharesUnavailable
                      ? 'Unable to load pending shares. Open to retry.'
                      : `Pending shares (${pendingShareCount})`
                }
              >
                <svg
                  width="20"
                  height="20"
                  viewBox="0 0 24 24"
                  fill="none"
                  stroke="currentColor"
                  stroke-width="1.7"
                  aria-hidden="true"
                >
                  <path d="M4 14v6h16v-6M12 3v12m-5-5 5 5 5-5" />
                </svg>
                <span class="topbar-count-badge" aria-hidden="true">
                  {pendingSharesUnavailable || sharingSessionError !== null
                    ? '!'
                    : pendingShareCount}
                </span>
                <span class="topbar-label">Pending shares</span>
              </a>
            )}
            <a
              href={appUrl('/settings')}
              class="ghost topbar-icon-button"
              title={native ? hint('Settings', KEYS.openSettings) : 'Settings'}
              aria-label="Settings"
              aria-keyshortcuts={
                native ? keyAria(KEYS.openSettings) : undefined
              }
            >
              <SettingsIcon />
              <span class="topbar-label">Settings</span>
            </a>
            {/* Keyboard-free discovery: nothing else tells you the chords exist. */}
            <button
              type="button"
              class="ghost help-button topbar-icon-button"
              title={`Keyboard shortcuts (${SLASH_COMMAND.help}; ${keyLabel(KEYS.showHelp)})`}
              aria-label="Keyboard shortcuts"
              aria-keyshortcuts={keyAria(KEYS.showHelp)}
              aria-haspopup="dialog"
              onClick={() => {
                if (sasOpen) {
                  return
                }
                verification.closePicker()
                setHelpOpen(true)
              }}
            >
              ?
            </button>
          </div>
        </header>

        <UpdateBanner />

        {roomLinkJoinError !== null && (
          <div class="banner error shell-banner" role="alert">
            <span>{roomLinkJoinError}</span>
            <button
              type="button"
              class="ghost"
              onClick={() => setRoomLinkJoinError(null)}
            >
              Dismiss
            </button>
          </div>
        )}

        <div
          class={`shell-body mode-${mode}${collapsed ? ' sidebar-collapsed' : ''}${spacesPaneCollapsed ? ' spaces-pane-collapsed' : ''}${spacesPaneAutoHidden ? ' spaces-pane-auto-hidden' : ''}`}
        >
          <nav
            id="room-sidebar"
            class="sidebar"
            aria-label="Rooms"
            ref={roomSidebar}
            style={{
              flexBasis: `${sidebarWidth}px`,
              '--spaces-pane-width': `${spacesPaneWidth}px`,
              '--spaces-pane-min-width': `${SPACES_PANE_WIDTH_MIN}px`,
              '--room-list-min-width': `${MIN_ROOM_LIST_WIDTH}px`,
            }}
          >
            {hasSpaces && (
              <>
                <SpaceList />
                <PaneHandle
                  pane="spaces"
                  collapsed={spacesPaneCollapsed}
                  onToggle={toggleSpacesPane}
                  resize={
                    !singlePane && settings.showSpaceNames.value
                      ? {
                          width: spacesPaneWidth,
                          minimum: SPACES_PANE_WIDTH_MIN,
                          maximum: () =>
                            Math.max(
                              SPACES_PANE_WIDTH_MIN,
                              Math.min(
                                SPACES_PANE_WIDTH_MAX,
                                (roomSidebar.current?.clientWidth ??
                                  sidebarWidth) - MIN_ROOM_LIST_WIDTH,
                              ),
                            ),
                          onResize: (width) =>
                            (settings.spacesPaneWidth.value = width),
                        }
                      : undefined
                  }
                />
              </>
            )}
            <div class="room-list-pane">
              <RoomList />
            </div>
          </nav>
          {mode !== 'utility' && !singlePane && (
            <PaneHandle
              pane="rooms"
              collapsed={collapsed}
              onToggle={() => (settings.sidebarCollapsed.value = !collapsed)}
              resize={{
                width: sidebarWidth,
                minimum: SIDEBAR_WIDTH_MIN,
                maximum: availableSidebarWidthMaximum,
                onResize: (width) => (settings.sidebarWidth.value = width),
              }}
            />
          )}
          <main>
            <Router>
              <Route path="/" component={RoomsIndex} />
              <Route path="/rooms/discover" component={RoomsIndex} />
              <Route path="/rooms/create" component={RoomsIndex} />
              <Route path="/rooms/dm" component={RoomsIndex} />
              <Route path="/invites" component={InvitesPage} />
              <Route
                path={LEGACY_ACCOUNTS_PATH}
                component={LegacyAccountsRedirect}
              />
              <Route path="/settings" component={SettingsPage} />
              <Route path="/settings/general" component={SettingsPage} />
              <Route path="/settings/accounts" component={SettingsPage} />
              <Route path="/settings/notifications" component={SettingsPage} />
              <Route path="/settings/advanced" component={SettingsPage} />
              <Route path="/pending-shares" component={PendingSharesPage} />
              <Route path="/licenses" component={LicensesPage} />
              <Route path="/privacy" component={PrivacyPage} />
              <Route path={ROOM_ROUTE} component={RoomPage} />
              <Route default component={NotFound} />
            </Router>
          </main>
        </div>

        {sasOpen && <SasModal />}
        {pickerOpen && !sasOpen && pickerTarget !== null && (
          <DevicePicker
            accountId={pickerTarget.accountId}
            ownDeviceId={pickerTarget.ownDeviceId}
            onClose={() => verification.closePicker()}
            onStarted={(key) => verification.open(key)}
          />
        )}
        {searchOpen && !exclusiveModal && <SearchOverlay />}
        {unreadThreadsOpen && !exclusiveModal && (
          <UnreadThreadsPanel onClose={() => setUnreadThreadsOpen(false)} />
        )}
        {verificationInboxOpen && !exclusiveModal && (
          <VerificationInboxPanel
            onClose={() => setVerificationInboxOpen(false)}
          />
        )}
        {pendingMatrixJoin !== null && !exclusiveModal && (
          <MatrixJoinPrompt
            pending={pendingMatrixJoin}
            onCancel={cancelPendingMatrixJoin}
            onJoin={confirmPendingMatrixJoin}
          />
        )}
        {helpOpen && !exclusiveModal && (
          <ShortcutsHelp
            mobile={singlePane}
            onClose={() => setHelpOpen(false)}
          />
        )}
      </div>
    </ShellActionsContext.Provider>
  )
}

function MatrixJoinPrompt({
  pending,
  onCancel,
  onJoin,
}: {
  pending: PendingMatrixJoin
  onCancel: () => void
  onJoin: () => void
}) {
  const { containerRef } = useModalFocus<HTMLDivElement>()
  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        if (!pending.joining) {
          onCancel()
        }
      },
    },
    { whileTyping: true, capture: true },
  )
  // A room ID can be previewed with one `/discovery` read (ADR 0133 decision
  // 8); an alias cannot, and the server refuses rooms no joined space links.
  const roomId = pending.reference.roomIdOrAlias
  const previewable = roomId.startsWith('!')
  useRoomPreview(pending.accountId, roomId, previewable)

  return (
    <div
      ref={containerRef}
      class="overlay"
      role="dialog"
      aria-modal="true"
      aria-labelledby="matrix-join-title"
    >
      <section class="overlay-panel matrix-join-dialog">
        <div class="overlay-head">
          <h2 id="matrix-join-title">Join room?</h2>
          <button
            type="button"
            class="ghost"
            disabled={pending.joining}
            onClick={onCancel}
          >
            Close
          </button>
        </div>
        <p>
          Another app or link requested that Axon join{' '}
          <code>{pending.reference.roomIdOrAlias}</code>.
        </p>
        {pending.accountUserId !== null && (
          <p class="muted">Account: {pending.accountUserId}</p>
        )}
        {previewable && (
          <RoomPreview
            accountId={pending.accountId}
            roomId={roomId}
            seed={null}
            requireAvailable
          />
        )}
        {pending.error !== null && <p class="error">{pending.error}</p>}
        <div class="dialog-actions">
          <button
            type="button"
            class="ghost"
            disabled={pending.joining}
            onClick={onCancel}
          >
            Cancel
          </button>
          <button type="button" disabled={pending.joining} onClick={onJoin}>
            {pending.joining ? 'Joining...' : 'Join'}
          </button>
        </div>
      </section>
    </div>
  )
}

export function accountIdForRoomEntry(
  path: string,
  accounts: readonly Account[],
  activeAccountId: string | null,
): string | null {
  const route = /^\/([^/]+)\/rooms\//.exec(path)
  if (route !== null) {
    return safeDecodeURIComponent(route[1])
  }
  const active = accounts.find(
    (account) =>
      account.state === 'active' && account.account_id === activeAccountId,
  )
  if (active !== undefined) {
    return active.account_id
  }
  return (
    accounts.find((account) => account.state === 'active')?.account_id ?? null
  )
}

function safeDecodeURIComponent(value: string): string | null {
  try {
    return decodeURIComponent(value)
  } catch {
    return null
  }
}

async function joinMatrixRoomReference(
  location: ReturnType<typeof useLocation>,
  rooms: RoomsStore,
  accountId: string,
  reference: MatrixRoomReference,
): Promise<RoomEntryResult> {
  const result = await rooms.joinRoom(
    accountId,
    reference.roomIdOrAlias,
    reference.serverNames,
  )
  if (!result.ok) {
    return result
  }
  location.route(localRoomPath(accountId, result.roomId, reference.eventId))
  return result
}

function scrubMatrixQuery(location: ReturnType<typeof useLocation>): void {
  const params = new URLSearchParams(window.location.search)
  params.delete('matrix')
  params.delete('matrixLink')
  const nextQuery = params.toString()
  location.route(
    `${location.path}${nextQuery === '' ? '' : `?${nextQuery}`}`,
    true,
  )
}

function ThreadIcon() {
  return (
    <svg class="topbar-icon" viewBox="0 0 24 24" aria-hidden="true">
      <path
        d="M21 12a8 8 0 0 1-8 8H7l-4 3v-7a8 8 0 1 1 18-4Z"
        fill="none"
        stroke="currentColor"
        stroke-linecap="round"
        stroke-linejoin="round"
        stroke-width="2"
      />
      <path
        d="M8 11h8M8 15h5"
        fill="none"
        stroke="currentColor"
        stroke-linecap="round"
        stroke-width="2"
      />
    </svg>
  )
}

function MenuIcon() {
  return (
    <svg class="topbar-icon" viewBox="0 0 24 24" aria-hidden="true">
      <path
        d="M4 7h16M4 12h16M4 17h16"
        fill="none"
        stroke="currentColor"
        stroke-linecap="round"
        stroke-width="2"
      />
    </svg>
  )
}

function SearchIcon() {
  return (
    <svg class="topbar-icon" viewBox="0 0 24 24" aria-hidden="true">
      <path
        d="m21 21-4.35-4.35M11 18a7 7 0 1 1 0-14 7 7 0 0 1 0 14Z"
        fill="none"
        stroke="currentColor"
        stroke-linecap="round"
        stroke-linejoin="round"
        stroke-width="2"
      />
    </svg>
  )
}

function SettingsIcon() {
  return (
    <svg class="topbar-icon" viewBox="0 0 24 24" aria-hidden="true">
      <path
        d="M12 15.5a3.5 3.5 0 1 0 0-7 3.5 3.5 0 0 0 0 7Z"
        fill="none"
        stroke="currentColor"
        stroke-width="2"
      />
      <path
        d="M19.4 15a1.8 1.8 0 0 0 .36 1.98l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06A1.8 1.8 0 0 0 15 19.4a1.8 1.8 0 0 0-1 .55V20a2 2 0 1 1-4 0v-.09a1.8 1.8 0 0 0-1-.55 1.8 1.8 0 0 0-1.98.36l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06A1.8 1.8 0 0 0 4.6 15a1.8 1.8 0 0 0-.55-1H4a2 2 0 1 1 0-4h.09a1.8 1.8 0 0 0 .55-1 1.8 1.8 0 0 0-.36-1.98l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06A1.8 1.8 0 0 0 9 4.6a1.8 1.8 0 0 0 1-.55V4a2 2 0 1 1 4 0v.09a1.8 1.8 0 0 0 1 .55 1.8 1.8 0 0 0 1.98-.36l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06A1.8 1.8 0 0 0 19.4 9c.2.34.39.68.55 1H20a2 2 0 1 1 0 4h-.09a1.8 1.8 0 0 0-.55 1Z"
        fill="none"
        stroke="currentColor"
        stroke-linecap="round"
        stroke-linejoin="round"
        stroke-width="2"
      />
    </svg>
  )
}
