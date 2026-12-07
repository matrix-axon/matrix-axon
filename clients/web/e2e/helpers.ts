import { expect, test, type Page } from '@playwright/test'
import { withWebKitCrashSignature } from './webkit-infra'

/**
 * The base path the prefixed lane serves the app under (ADR 0144 § 8), as the
 * mock was given it: `/axon` (no trailing slash), or empty at the root. Set by
 * `AXON_E2E_BASE_PATH`, which the runner, its workers and the mock share.
 */
export const BASE_PATH = (process.env.AXON_E2E_BASE_PATH ?? '').replace(
  /\/+$/,
  '',
)

/** `path`, an app path, as a URL on this lane: `/axon/settings` under `/axon`. */
export function appUrl(path: string): string {
  return `${BASE_PATH}${path}`
}

/** A browser storage key as this lane's client names it (`axon.token@/axon`). */
export function storageKey(key: string): string {
  return BASE_PATH === '' ? key : `${key}@${BASE_PATH}`
}

/** The durable cache's IndexedDB database on this lane. */
export const CACHE_DATABASE = storageKey('axon-cache')

export const ACCOUNT_ID = '11111111-1111-4111-8111-111111111111'
export const ROOM_ID = '!room:hs'
export const ROOM_URL = appUrl(
  `/${ACCOUNT_ID}/rooms/${encodeURIComponent(ROOM_ID)}`,
)

/**
 * The oldest room in the fixture, and so the last row under the default
 * recent-first sort — where "previous room" wraps to from the first row. It is
 * unnamed, so its rendered title is its room id.
 */
export const ACCOUNT_ID_2 = '22222222-2222-4222-8222-222222222222'
export const LAST_ROOM_ID = '!vQZGkFhTnLxWpRdCmYbA:hs'
export const LAST_ROOM_URL = appUrl(
  `/${ACCOUNT_ID_2}/rooms/${encodeURIComponent(LAST_ROOM_ID)}`,
)

/** Seed the token before app scripts run, so the shell renders signed in. */
export async function signIn(page: Page): Promise<void> {
  await page.addInitScript(
    (key) => localStorage.setItem(key, 'e2e-token'),
    storageKey('axon.token'),
  )
}

/**
 * Stop this spec's route handlers from failing a test they outlive.
 *
 * A `page.route` handler that calls `route.fetch()` and then awaits more work
 * (`response.json()`, a `fulfill`) can still be running when its test ends. The
 * context is torn down under it, the handler throws `apiResponse.json: Response
 * has been disposed`, and Playwright files that against whichever test is
 * current: the handler's own, or the next one in the worker. Measured on WebKit
 * with a handler that outlives its test by 20-250ms: every test that follows an
 * unprotected one failed, and none failed once each was unrouted. In CI this
 * was `nested-spaces.spec.ts` flaking on both WebKit lanes.
 *
 * `unrouteAll({ behavior: 'ignoreErrors' })` is the documented remedy: it
 * removes the handlers and drops errors from ones still in flight. A page's
 * `unrouteAll` leaves its context's handlers alone, so both are cleared: a
 * `context.route` handler can outlive its test the same way. Call this once at
 * the top level of any spec whose handlers do async work after
 * `route.fetch()`; it registers an `afterEach` for the file.
 */
export function ignoreLateRouteErrors(): void {
  test.afterEach(async ({ page }) => {
    await page.unrouteAll({ behavior: 'ignoreErrors' })
    await page.context().unrouteAll({ behavior: 'ignoreErrors' })
  })
}

/** Select the documented chord for the platform modeled by a Playwright project. */
export function shortcutForProject(
  projectName: string,
  windowsOrLinux: string,
  apple: string,
): string {
  return projectName.startsWith('webkit') ? apple : windowsOrLinux
}

/**
 * Reload the document from *inside* the page, not through `page.reload()`.
 *
 * Use this wherever a test depends on the engine *classifying* the load as a
 * reload — anything reading Navigation Timing, directly or through `perf.ts`'s
 * `nav` field, and anything gated on `isReloadOrRestoreNavigation`. Playwright's
 * driver reload is reported as `navigate` by Navigation Timing under Firefox.
 * Measured on Firefox 151:
 *
 * | engine   | `page.reload()` | in-page `location.reload()` |
 * |----------|-----------------|-----------------------------|
 * | chromium | `reload`        | `reload`                    |
 * | firefox  | **`navigate`**  | `reload`                    |
 * | webkit   | `reload`        | `reload`                    |
 *
 * So the driver is the outlier, not the engine, and nothing a user does reaches
 * it. An in-page reload is engine-neutral and the closer stand-in for Ctrl-R.
 *
 * `page.reload()` is still correct — and stays — wherever a test only needs a
 * fresh document and asserts nothing about how the load was classified.
 *
 * The `setTimeout` lets `evaluate` return before the execution context is torn
 * down; calling `location.reload()` synchronously rejects it instead.
 */
export async function reloadFromInsidePage(page: Page): Promise<void> {
  await withWebKitCrashSignature(page, () =>
    Promise.all([
      page.waitForEvent('load'),
      page.evaluate(() => {
        window.setTimeout(() => location.reload(), 0)
      }),
    ]),
  )
}

/** Wait until the initial room-list refresh has durably committed its cache. */
export async function waitForRoomListCache(page: Page): Promise<void> {
  await expect
    .poll(
      () =>
        page.evaluate(
          (name) =>
            new Promise<number>((resolve) => {
              const request = indexedDB.open(name, 1)
              request.onerror = () => resolve(0)
              request.onsuccess = () => {
                const keys = request.result
                  .transaction('rooms', 'readonly')
                  .objectStore('rooms')
                  .getAllKeys()
                keys.onerror = () => resolve(0)
                keys.onsuccess = () => resolve(keys.result.length)
              }
            }),
          CACHE_DATABASE,
        ),
      { timeout: 5000 },
    )
    .toBeGreaterThan(0)
}

/**
 * Skip when the engine does not implement `scrollbar-color`.
 *
 * `getComputedStyle` answers `""` — not a value, the empty string — for a
 * property the engine does not know, so an assertion on it cannot pass and
 * cannot be waited out. Playwright's WebKit on macOS and Windows is such an
 * engine; WebKitGTK on Linux is not, which is why CI (ubuntu-latest only)
 * never sees this and a developer's Mac or Windows run fails every time.
 *
 * The rule these specs cover is cosmetic and doubly implemented: the same
 * stylesheet also carries `::-webkit-scrollbar-thumb` rules, which is what
 * those engines actually paint. Skipping costs the standard property's
 * coverage on engines that have no standard property, and keeps it everywhere
 * else — chromium, firefox and the WebKit the gate actually runs.
 */
export async function skipWithoutScrollbarColor(page: Page): Promise<void> {
  const supported = await page.evaluate(() =>
    CSS.supports('scrollbar-color', 'transparent transparent'),
  )
  test.skip(
    !supported,
    'engine does not implement scrollbar-color (Playwright WebKit on macOS/Windows)',
  )
}

/** A signed-in tab at the room, wide enough for two panes, and settled. */
export async function openRoom(page: Page): Promise<void> {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto(ROOM_URL)
  await expectRoomReady(page)
  await expectRoomListReady(page)
}

/**
 * Wait until the room's own first page has painted — not merely until the
 * socket came up.
 *
 * `expectLive` proves one thing: the WebSocket handshake completed. The REST
 * bootstrap is independent of it and still in flight, and `RoomPage` renders
 * "Loading messages…" **instead of** the timeline until its first page settles.
 * Until that clears there is no `.event-row` in the DOM at all — not even for a
 * local echo the spec just sent, so a send made in this window is
 * indistinguishable from a send that never happened. That was the firefox
 * `layout.spec.ts` flake, and #177 is the same race worked around per-spec in
 * `lightbox-paging.spec.ts`.
 *
 * Layout-independent on purpose, so the narrow specs can use it too: the room
 * pane is the one that renders in both modes.
 */
export async function expectRoomReady(page: Page): Promise<void> {
  await expectLive(page)
  await expect(page.getByText('Loading messages…')).toHaveCount(0)
  await expect(page.locator('.event-row').first()).toBeAttached()
}

/**
 * Wait until the sidebar's room list has landed.
 *
 * The room list drives more than the sidebar: `joinedSpaces` comes from it, and
 * with it whether the spaces rail is auto-hidden *and* whether the space chords
 * do anything at all — `mod+alt+s` returns early on `!hasSpaces` (`app.tsx`),
 * so a chord pressed before the list arrives is dropped, and the rail then
 * appears on its own a moment later, which reads exactly like the chord having
 * done the opposite of what was asked. That was the chromium `shortcuts.spec.ts`
 * flake.
 *
 * Only meaningful at two-pane widths. The room list is windowed, so the hidden
 * sidebar of a narrow layout renders zero rows however loaded it is — which is
 * why this is separate from `expectRoomReady` rather than folded into it.
 */
export async function expectRoomListReady(page: Page): Promise<void> {
  await expect(page.getByText('Loading rooms…')).toHaveCount(0)
  await expect(page.locator('li.room-row').first()).toBeAttached()
}

/**
 * Wait until every send this tab has made is server-confirmed.
 *
 * A pending local echo renders a `.event-row` with its body text, so the
 * obvious "wait for my message to appear" assertion is satisfied *before* the
 * send lands — but a pending echo is not an actionable message:
 * `isMessageActionable` excludes it, so it carries no action bar, and
 * `editLast` (the ArrowUp chord) walks straight past it to the previous
 * confirmed message. Acting on a row without this wait silently targets
 * whatever was sent before it — including, since one mock backend serves every
 * spec, another spec's traffic.
 */
export async function expectSendsSettled(page: Page): Promise<void> {
  await expect(page.locator('.event-row.pending')).toHaveCount(0)
}

/**
 * Budgets for the connection indicator, both derived from one policy: the
 * reconnect ladder in `src/stores/live-connection.ts`, where
 * `INITIAL_BACKOFF_MS` is 1s and doubles, so attempts after a failure land at
 * roughly 1s, 3s, 7s and 15s.
 *
 * They live here, together, so that retuning that ladder means editing one
 * place. A copy in a spec file has no signal that the policy it was derived from
 * moved, and would drift back toward the 5s default — a number that sits
 * *inside* the ladder, and so cannot survive even one refused handshake.
 *
 * Worth being exact about what these did *not* fix, because the imprecision was
 * expensive. They are headroom, not the cure for the Firefox flake that prompted
 * them: that was the mock backend leaving client-initiated closes half-finished
 * until the retained sockets stopped Firefox from opening another one at all,
 * and raising these budgets did not stop it (#157). A socket that will never
 * connect looks exactly like a budget that is too small, and reading the first
 * as the second is how a harness bug became weeks of work.
 *
 * - `LIVE_TIMEOUT_MS` covers a first connect through the third attempt. A first
 *   connect has no backoff and is normally immediate, but any refused or slow
 *   upgrade drops it onto the ladder.
 * - `RECONNECT_TIMEOUT_MS` covers a reconnect after a deliberate drop, which
 *   starts one rung in because the drop refuses the first attempt outright.
 */
export const LIVE_TIMEOUT_MS = 15_000
export const RECONNECT_TIMEOUT_MS = 20_000

/**
 * Assert the socket is reporting `Live`.
 *
 * Matched on `/^WebSocket:/` rather than the full `'WebSocket: Live'`, even
 * though the exact name is more specific: the accessible name *contains the
 * state being asserted*, so keying the locator to it means a socket that never
 * goes live fails with "element(s) not found" instead of naming the state it
 * was actually stuck in. The prefix disambiguates this indicator from the other
 * `role="status"` elements just as well, and reports `Reconnecting…` as text.
 */
export async function expectLive(page: Page): Promise<void> {
  await expect(socketStatus(page)).toHaveText('Live', {
    timeout: LIVE_TIMEOUT_MS,
  })
}

/**
 * `expectLive` after a deliberate drop. The reconnect starts one rung up the
 * ladder, because the drop refuses the first attempt outright, so it gets
 * `RECONNECT_TIMEOUT_MS` rather than `LIVE_TIMEOUT_MS`.
 */
export async function expectReconnected(page: Page): Promise<void> {
  await expect(socketStatus(page)).toHaveText('Live', {
    timeout: RECONNECT_TIMEOUT_MS,
  })
}

/**
 * The socket has noticed a drop. Playwright's 5s default is deliberate here:
 * the client shows this state as soon as the socket closes. It does not wait on
 * the ladder, so none of the budgets above applies.
 */
export async function expectReconnecting(page: Page): Promise<void> {
  await expect(socketStatus(page)).toHaveText(/Reconnecting/)
}

/** The connection indicator, anchored as `expectLive` explains. */
function socketStatus(page: Page) {
  return page.getByRole('status', { name: /^WebSocket:/ })
}

/**
 * A stable descriptor of `document.activeElement` — real focus is what the
 * keyboard layer moves around (ADR 0078), so assertions read it directly.
 */
export function active(page: Page): Promise<string> {
  return page.evaluate(() => {
    const el = document.activeElement
    if (el === null) {
      return 'none'
    }
    const label = el.getAttribute('aria-label')
    const cls = el.className === '' ? '' : `.${el.className}`
    return `${el.tagName}${label === null ? '' : `[${label}]`}${cls}`
  })
}

/**
 * Whether an element is absent, present-but-`display:none`, or rendered. The
 * two-pane layout (ADR 0062) keeps both panes mounted and hides one with CSS,
 * so "not visible" and "not in the DOM" are different claims.
 */
export function shown(
  page: Page,
  selector: string,
): Promise<'absent' | 'hidden' | 'visible'> {
  return page.evaluate((sel) => {
    const el = document.querySelector(sel)
    if (el === null) {
      return 'absent' as const
    }
    return getComputedStyle(el).display === 'none'
      ? ('hidden' as const)
      : ('visible' as const)
  }, selector)
}

/** The rendered width of `selector`, or null when it is absent. */
export function width(page: Page, selector: string): Promise<number | null> {
  return page.evaluate((sel) => {
    const el = document.querySelector(sel)
    return el === null ? null : el.getBoundingClientRect().width
  }, selector)
}

/**
 * Assert the center of a visible content pane is actually hit-testable.
 * `toBeVisible()` only proves CSS visibility; mobile regressions here have
 * repeatedly left the timeline rendered but covered by a stale overlay.
 */
export async function expectPaneCenterUncovered(
  page: Page,
  selector: string,
): Promise<void> {
  await expect
    .poll(
      () =>
        page.evaluate((sel) => {
          const pane = document.querySelector<HTMLElement>(sel)
          if (pane === null) {
            return { ok: false, reason: 'missing' }
          }
          const box = pane.getBoundingClientRect()
          if (box.width <= 0 || box.height <= 0) {
            return { ok: false, reason: 'empty' }
          }
          const x = box.left + box.width / 2
          const y = box.top + box.height / 2
          const top = document.elementFromPoint(x, y)
          return {
            ok: top === pane || (top instanceof Element && pane.contains(top)),
            reason:
              top instanceof Element
                ? `${top.tagName.toLowerCase()}${top.className === '' ? '' : `.${top.className}`}`
                : 'none',
          }
        }, selector),
      { message: `${selector} center should not be covered by another pane` },
    )
    .toMatchObject({ ok: true })
}
