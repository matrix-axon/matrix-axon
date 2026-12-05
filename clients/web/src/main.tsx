import { render } from 'preact'
import './index.css'
import { installAbortSignalAny } from './abort-signal-any.ts'
import { moveIntoBase } from './app-base.ts'
import { AppRoot } from './app-root.tsx'
import {
  assertBakedShellTarget,
  browserPlatform,
  isTauriRuntime,
} from './platform/index.ts'
import { BUILD_INFO } from './build-info.ts'
import {
  browserReloadEnvironment,
  CHUNK_TARGET,
  initReloadGuard,
  reloadOnce,
} from './reload.ts'

// Before anything composes a signal: the first request does, on the first paint.
installAbortSignalAny(AbortSignal)

// Before anything reads the address: a page the server served outside this
// instance's base (browsed directly, at `/rooms/x` under `/axon`) is moved
// under it, so the router, the OAuth callback and every `?param` read see
// one shape of URL (ADR 0144 § 4). Inert at the root.
moveIntoBase()

const reloadEnv = browserReloadEnvironment()

// Settle any reload we did on the way here, before anything can ask for another.
initReloadGuard(BUILD_INFO.version, reloadEnv)

/**
 * Recover from a chunk that a redeploy deleted (ADR 0087).
 *
 * The app is code-split — every highlight.js language, the PDF viewer, the
 * emoji picker, the licenses page — so a session that outlives a deploy will
 * eventually `import()`
 * a hashed chunk the origin no longer has. Vite raises `vite:preloadError` for
 * exactly this case, and its own guidance is to reload: the failure is not
 * retryable, and the stale thing is the document naming the missing chunk.
 *
 * Registered before `render` so it is in place ahead of the first lazy import.
 * `preventDefault` suppresses Vite's default rethrow — we are handling it.
 * `reloadOnce` is what keeps a chunk that 404s for some *other* reason from
 * turning this into a reload loop; if it declines, the failure surfaces as the
 * feature not loading, which is where we already were.
 */
window.addEventListener('vite:preloadError', (event) => {
  event.preventDefault()
  reloadOnce(BUILD_INFO.version, CHUNK_TARGET, reloadEnv)
})

const root = document.getElementById('app')!

/**
 * Pick the transport before the first render, because `createServices()` builds
 * the whole graph around it (ADR 0102 § 2).
 *
 * The browser branch is deliberately synchronous — no promise, no dynamic
 * import — so the boot path ADR 0085 and ADR 0087 measure is byte-for-byte what
 * it was. Only the shell pays for its own plugins, and only it waits a tick.
 */
if (isTauriRuntime()) {
  // Before the shell platform is built. An empty bake claims `'native'`
  // and would hide the Android note. The browser branch leaves this unset.
  assertBakedShellTarget(__AXON_TAURI_PLATFORM__)
  void import('./platform/tauri.ts').then(
    async ({ tauriPlatform, loadNativeAuth }) => {
      // The Keychain is read before the first render, because auth reads its
      // tokens synchronously while the service graph is built. Never rejects;
      // off iOS it is one IPC round trip that answers "nothing here".
      render(<AppRoot platform={tauriPlatform(await loadNativeAuth())} />, root)
    },
  )
} else {
  render(<AppRoot platform={browserPlatform()} />, root)
}
