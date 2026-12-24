import { expect, test, type Locator } from '@playwright/test'
import {
  ACCOUNT_ID,
  active,
  expectPaneCenterUncovered,
  expectRoomReady,
  expectSendsSettled,
  openRoom,
  reloadFromInsidePage,
  ROOM_ID,
  ROOM_URL,
  shown,
  signIn,
  skipWithoutScrollbarColor,
  width,
} from './helpers'

/**
 * Layout boxes are fractional CSS pixels; engines round their shared edge in
 * opposite directions. One rendered pixel is still visually unclipped.
 *
 * Applies to every *containment* check in this file — a child's
 * `getBoundingClientRect()` edge compared against its container's, in either
 * direction (`rowBottom <= timelineBottom`, `rowTop >= timelineTop`). Both sides
 * are then fractional and both round independently, so any of them can miss by a
 * sub-pixel on one engine and not another. Add it to new ones too.
 *
 * "Check", not "assertion": one of these is a raw `>=`/`<=` pair inside an
 * `evaluate` callback rather than a `toBeLessThanOrEqual` matcher, and grepping
 * for the matchers misses it — which is exactly how it got left out of the first
 * pass. Inside a callback the value has to be passed in as an argument, since the
 * callback runs in the browser and cannot close over this constant.
 *
 * Deliberately *not* applied where the container side is `window.innerHeight`,
 * as in the thread-drawer and composer checks above: that is an integer, and the
 * question there is whether a pane runs off the bottom of the screen. A pixel of
 * slack is precisely what those tests exist to catch, so they stay strict —
 * strict to within `EDGE_SUBPIXEL_EPSILON_PX`, which is a different thing from
 * a pixel of slack and is explained there.
 */
const LAYOUT_EDGE_TOLERANCE_PX = 1

/**
 * Slack for a *float* measurement compared against an integer viewport edge.
 *
 * `getBoundingClientRect()` returns a float and the `env()`/`calc()` inset
 * chain accumulates rounding through it. Since ADR 0105 gave each edge one
 * inset owner, the composer lands *exactly* on the viewport bottom — which is
 * the goal — and Firefox reports that as 844.0000305175781 against a viewport
 * of 844. Thirty microns of a pixel is float noise, not an overhang; no engine
 * can render it and no person can see it.
 *
 * A 64th of a pixel is below the smallest unit a layout engine works in
 * (Firefox lays out in 60ths), so this cannot hide a pane that genuinely runs
 * off the bottom — the thing those assertions exist to catch — while absorbing
 * noise some 500x smaller than itself. It is emphatically not
 * `LAYOUT_EDGE_TOLERANCE_PX`: a whole pixel there would defeat the test.
 */
const EDGE_SUBPIXEL_EPSILON_PX = 1 / 64

/**
 * The two-pane layout (ADR 0062). Everything here is decided by CSS, so it can
 * only be proven in a real browser: computed `display`, the widths panes
 * actually take, and whether the document overflows. Unit tests see none of it.
 */
test.describe.configure({ mode: 'serial' })

test('wide: sidebar beside the room-entry pane and timeline', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })

  await page.goto('/')
  await expect(page.locator('.shell-body')).toHaveClass(/mode-rooms/)
  expect(await shown(page, '.sidebar')).toBe('visible')
  await expect(page.getByRole('heading', { name: 'Add a Room' })).toBeVisible()

  await page.goto(ROOM_URL)
  await expectRoomReady(page)
  await expect(page.locator('.shell-body')).toHaveClass(/mode-room/)
  expect(await shown(page, '.sidebar')).toBe('visible')
  expect(await shown(page, '.timeline')).toBe('visible')
})

test('wide: spaces use a compact rail that can be hidden independently', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto('/')

  const roomList = page.locator('.room-list-pane')
  await expect(page.locator('.space-picker')).toBeVisible()
  const widthWithSpaces = await width(page, '.room-list-pane')

  await page.getByRole('button', { name: 'Hide spaces' }).click()
  await expect(page.locator('.space-picker')).toBeHidden()
  await expect(page.getByRole('button', { name: 'Show spaces' })).toBeVisible()
  expect(await width(page, '.room-list-pane')).toBeGreaterThan(widthWithSpaces!)

  await page.getByRole('button', { name: 'Show spaces' }).click()
  await expect(page.locator('.space-picker')).toBeVisible()
  await expect(roomList).toBeVisible()
})

test('wide: space icons stay fully inside their rail at Windows scaling', async ({
  page,
}) => {
  // 1536 CSS pixels is a 1920px-wide display at 125% Windows scaling.
  await signIn(page)
  await page.setViewportSize({ width: 1536, height: 864 })
  await page.goto('/')
  await expect(
    page.getByRole('button', { name: 'E2E Space One' }),
  ).toBeVisible()

  // All plus the one populated space; wait for the empty fixture to settle.
  await expect(page.getByRole('button', { name: 'E2E Space Two' })).toHaveCount(
    0,
  )
  const geometry = await page.evaluate(() => {
    const rail = document.querySelector<HTMLElement>('.space-picker')!
    const railBox = rail.getBoundingClientRect()
    return [...rail.querySelectorAll<HTMLElement>('.space-picker-entry')].map(
      (entry) => {
        const box = entry.getBoundingClientRect()
        return {
          left: box.left - railBox.left,
          right: railBox.right - box.right,
          railOverflow: rail.scrollWidth - rail.clientWidth,
        }
      },
    )
  })

  expect(geometry).toHaveLength(2)
  for (const entry of geometry) {
    expect(entry.left).toBeGreaterThanOrEqual(0)
    expect(entry.right).toBeGreaterThanOrEqual(0)
    expect(entry.railOverflow).toBeLessThanOrEqual(0)
  }
})

test('wide: space scrollbar appears only while the pane is active', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1536, height: 864 })
  await page.goto('/')
  await skipWithoutScrollbarColor(page)
  const rail = page.locator('.space-picker')

  await expect(rail).toHaveCSS(
    'scrollbar-color',
    'rgba(0, 0, 0, 0) rgba(0, 0, 0, 0)',
  )
  await rail.hover()
  await expect(rail).toHaveCSS(
    'scrollbar-color',
    'rgb(106, 106, 116) rgba(0, 0, 0, 0)',
  )
})

test('wide: room-list scrollbar appears only while the pane is active', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1536, height: 864 })
  await page.goto('/')
  await skipWithoutScrollbarColor(page)
  const list = page.locator('.room-list-pane')

  await expect(list).toHaveCSS(
    'scrollbar-color',
    'rgba(0, 0, 0, 0) rgba(0, 0, 0, 0)',
  )
  await list.hover()
  await expect(list).toHaveCSS(
    'scrollbar-color',
    'rgb(106, 106, 116) rgba(0, 0, 0, 0)',
  )
})

test('space avatars retain an accessible button without button chrome', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1536, height: 864 })
  await page.goto('/')
  const space = page.getByRole('button', { name: 'E2E Space One' })

  await expect(space).toHaveCSS('border-top-width', '0px')
  await expect(space).toHaveCSS('background-color', 'rgba(0, 0, 0, 0)')
  await space.focus()
  await expect(space).toHaveCSS('outline-style', 'solid')
  await skipWithoutScrollbarColor(page)
  await expect(page.locator('.space-picker')).toHaveCSS(
    'scrollbar-color',
    'rgba(0, 0, 0, 0) rgba(0, 0, 0, 0)',
  )
})

test('narrow: room-list topbar uses icons instead of wrapping labels', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/')

  await expect(page.locator('.topbar-icon').first()).toHaveCSS(
    'display',
    'block',
  )
  await expect(page.locator('.topbar-label').first()).toHaveCSS(
    'position',
    'absolute',
  )
  const labelBox = await page.locator('.topbar-label').first().boundingBox()
  expect(labelBox?.width).toBeLessThanOrEqual(1)
  await expect(page.getByRole('link', { name: 'Settings' })).toBeVisible()
  await expect(
    page.getByRole('button', { name: 'Unread threads' }),
  ).toBeVisible()
  await expect(
    page.getByRole('button', { name: 'Search messages' }),
  ).toBeVisible()

  const height = await page.locator('.topbar').evaluate((element) => {
    return element.getBoundingClientRect().height
  })
  expect(height).toBeLessThanOrEqual(64)
})

test('narrow: the room list fills the single-pane viewport', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/')

  const geometry = await page.evaluate(() => {
    const sidebar = document.querySelector<HTMLElement>('.sidebar')!
    const roomList = document.querySelector<HTMLElement>('.room-list-pane')!
    return {
      viewportWidth: window.innerWidth,
      sidebarRight: sidebar.getBoundingClientRect().right,
      roomListRight: roomList.getBoundingClientRect().right,
    }
  })

  expect(geometry.sidebarRight).toBeGreaterThanOrEqual(
    geometry.viewportWidth - 1,
  )
  expect(geometry.roomListRight).toBeGreaterThanOrEqual(
    geometry.viewportWidth - 1,
  )
})

// The native shell has no browser swipe-back, so the hook must own the far
// edge itself — and `main`'s padding used to take the first 1.5rem away from
// it (ADR 0075, "The native shell"). The surface reaches the edge while the
// content inside stays where `main`'s padding put it.
for (const [label, path, content] of [
  ['room', ROOM_URL, '.room-stream'],
  ['settings menu', '/settings', '.settings-back-pane'],
  ['settings page', '/settings/general', '.settings-back-pane'],
] as const) {
  test(`narrow: the ${label} swipe-back surface reaches the screen edge`, async ({
    page,
  }) => {
    await signIn(page)
    await page.setViewportSize({ width: 390, height: 844 })
    await page.goto(path)
    if (label === 'room') {
      await expectRoomReady(page)
    }
    const inner = page.locator(content)
    await expect(inner).toBeVisible()

    const geometry = await page.evaluate((selector) => {
      const pane = document.querySelector<HTMLElement>(selector)!
      const main = document.querySelector<HTMLElement>('.shell main')!
      const box = pane.getBoundingClientRect()
      // Mid-viewport, not mid-pane: Settings is taller than the screen.
      const hit = document.elementFromPoint(2, window.innerHeight / 2)
      return {
        hit: hit === null ? null : hit.tagName.toLowerCase(),
        hitSurface:
          hit !== null && hit.closest('.mobile-back-surface') !== null,
        contentLeft: box.left,
        mainPadding: parseFloat(getComputedStyle(main).paddingLeft),
      }
    }, content)

    console.log(JSON.stringify(geometry))
    expect(geometry.hit).not.toBeNull()
    expect(geometry.hitSurface, `x=2 landed on ${geometry.hit}`).toBe(true)
    expect(geometry.contentLeft).toBeCloseTo(geometry.mainPadding, 0)
  })
}

test('the room list survives a room switch, filter and all', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto('/')

  await page.getByLabel('Filter by name').fill('room')
  await page.locator('a.room-link').first().click()
  await expect(page).toHaveURL(/\/rooms\//)

  // The sidebar was never unmounted, so its session-only filter is still set.
  await expect(page.getByLabel('Filter by name')).toHaveValue('room')
})

/**
 * While the room's first page is in flight, "Loading messages…" stands in for
 * the timeline, and the composer must already be on the bottom edge rather
 * than parked under the placeholder until the page lands (#509). The page is
 * held with a route that releases only after the measurement, so the loading
 * state cannot end mid-test, and the phone width is covered because that is
 * where it was seen.
 */
for (const viewport of [
  { width: 390, height: 844 },
  { width: 1400, height: 900 },
]) {
  test(`the composer holds the bottom edge while the first page loads: ${viewport.width}px`, async ({
    page,
  }) => {
    let release = () => {}
    const released = new Promise<void>((resolve) => {
      release = resolve
    })
    await page.route(/\/rooms\/[^/]+\/timeline(\?|$)/, async (route) => {
      await released
      await route.continue().catch(() => {})
    })
    await signIn(page)
    await page.setViewportSize(viewport)
    await page.goto(ROOM_URL)
    await expect(page.getByText('Loading messages…')).toBeVisible()

    const loading = await page.evaluate(() => {
      const stream = document.querySelector('.room-stream')!
      const composer = document.querySelector('.room-stream > .composer')!
      return {
        gap:
          stream.getBoundingClientRect().bottom -
          composer.getBoundingClientRect().bottom,
        top: document
          .querySelector('.timeline-loading')!
          .getBoundingClientRect().top,
      }
    })
    // Both directions: a composer pushed *past* the edge reads as a negative
    // gap, which a one-sided bound would pass.
    expect(Math.abs(loading.gap)).toBeLessThanOrEqual(1)

    release()
    await expectRoomReady(page)

    // The placeholder stood in the box the timeline now occupies, so nothing
    // above the composer jumps when the page lands. On a phone the timeline's
    // top margin is 0.25rem rather than 1rem, and a bare paragraph kept 1em.
    const timelineTop = await page.evaluate(
      () => document.querySelector('.timeline')!.getBoundingClientRect().top,
    )
    expect(Math.abs(loading.top - timelineTop)).toBeLessThanOrEqual(1)
  })
}

test('wide: the thread is a third column that shrinks the timeline', async ({
  page,
}) => {
  await openRoom(page)
  const alone = await width(page, '.room-stream')

  await page.goto(`${ROOM_URL}?thread=%24root`)
  await expect(page.locator('.thread-panel')).toBeVisible()

  const position = await page.evaluate(
    () => getComputedStyle(document.querySelector('.thread-panel')!).position,
  )
  expect(position).toBe('static') // a real pane, not an overlay
  expect(await width(page, '.room-stream')).toBeLessThan(alone!)
  expect(await shown(page, '.sidebar')).toBe('visible') // never covered
})

/**
 * A reload drops the restored thread view: `?thread=` leaves the URL and the
 * panel does not come back. `update-refresh.spec.ts` covers the same contract
 * for the reload Axon performs itself on a new build (ADR 0087) — keep both.
 *
 * This behavior is gated on the engine *classifying* the load as a reload, so it
 * must not use the driver's `page.reload()` — see `reloadFromInsidePage`.
 */
test('reload strips the restored thread view from a room URL', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto(`${ROOM_URL}?thread=%24root`)
  await expect(page.locator('.thread-panel')).toBeVisible()

  await reloadFromInsidePage(page)

  await expect(page).not.toHaveURL(/thread=/)
  await expect(page.locator('.thread-panel')).toHaveCount(0)
  await expect(page.locator('.timeline')).toBeVisible()
})

test('mid width: two panes, but the thread falls back to an overlay', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 880, height: 900 }) // 55rem
  await page.goto(`${ROOM_URL}?thread=%24root`)
  await expect(page.locator('.thread-panel')).toBeVisible()

  expect(await shown(page, '.sidebar')).toBe('visible')
  const position = await page.evaluate(
    () => getComputedStyle(document.querySelector('.thread-panel')!).position,
  )
  expect(position).toBe('fixed')
})

test('narrow: one pane, chosen by the route', async ({ page }) => {
  await signIn(page)
  await page.setViewportSize({ width: 640, height: 900 }) // 40rem

  await page.goto('/')
  expect(await shown(page, '.sidebar')).toBe('visible')
  expect(await shown(page, '.shell main')).toBe('hidden')

  await page.locator('a.room-link').first().click()
  await expect(page).toHaveURL(/\/rooms\//)
  expect(await shown(page, '.sidebar')).toBe('hidden')
  expect(await shown(page, '.shell main')).toBe('visible')
  // Focus lands on the visible mobile room title, not the link that went away.
  await expect.poll(() => active(page)).toContain('Open room information')

  await page.goBack()
  expect(await shown(page, '.sidebar')).toBe('visible')
})

test('narrow: Return in the room filter hands the composer the keyboard', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 640, height: 900 }) // 40rem
  await page.goto('/')
  await expect(page.locator('a.room-link').first()).toBeVisible()

  await page.getByLabel('Filter by name').press('Enter')

  await expect(page).toHaveURL(/\/rooms\//)
  // The title takes focus on arrival here too; the composer must end up with it.
  await expect.poll(() => active(page)).toContain('TEXTAREA[Message ')
})

test('narrow: touch tap opens a room on its click', async ({ page }) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/')

  const firstRoom = page.locator('a.room-link').first()
  await expect(firstRoom).toBeVisible()
  // A stationary down+up pair is a tap, and the room opens on the click that
  // follows it. Opening on pointerup sent that click to whatever the room put
  // under the finger (e2e/room-row-tap-through.spec.ts). A touch that moves
  // is a scroll, and its click is swallowed.
  await firstRoom.dispatchEvent('pointerdown', {
    pointerType: 'touch',
    pointerId: 7,
  })
  await firstRoom.dispatchEvent('pointerup', {
    pointerType: 'touch',
    pointerId: 7,
  })
  await expect(page).toHaveURL('/')
  // A tap's click carries `detail` 1; one with none is not the tap's.
  await firstRoom.dispatchEvent('click', { detail: 1 })

  await expect(page).toHaveURL(/\/rooms\//)
  expect(await shown(page, '.sidebar')).toBe('hidden')
  expect(await shown(page, '.shell main')).toBe('visible')
})

test('narrow: thread drawer stacks above the room composer', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto(`${ROOM_URL}?thread=%24root`)
  await expect(page.locator('.thread-panel')).toBeVisible()

  const stacking = await page.evaluate(() => {
    const drawer = document.querySelector<HTMLElement>('.thread-panel')!
    const roomComposer = document.querySelector<HTMLElement>(
      '.room-stream > .composer',
    )!
    const drawerBox = drawer.getBoundingClientRect()
    return {
      drawerPosition: getComputedStyle(drawer).position,
      drawerZ: Number(getComputedStyle(drawer).zIndex),
      roomComposerZ: Number(getComputedStyle(roomComposer).zIndex),
      drawerLeft: drawerBox.left,
      drawerRight: drawerBox.right,
      viewportWidth: window.innerWidth,
    }
  })

  expect(stacking.drawerPosition).toBe('fixed')
  expect(stacking.drawerZ).toBeGreaterThan(stacking.roomComposerZ)
  expect(stacking.drawerLeft).toBe(0)
  expect(stacking.drawerRight).toBe(stacking.viewportWidth)
})

test('standalone iOS thread composer stays on screen when keyboard is dismissed', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'platform', {
      configurable: true,
      get: () => 'iPhone',
    })
    Object.defineProperty(navigator, 'userAgent', {
      configurable: true,
      get: () =>
        'Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15',
    })
    Object.defineProperty(navigator, 'userAgentData', {
      configurable: true,
      value: { platform: 'iOS' },
    })
    Object.defineProperty(navigator, 'standalone', {
      configurable: true,
      value: true,
    })
    const originalMatchMedia = window.matchMedia.bind(window)
    window.matchMedia = (query: string): MediaQueryList => {
      if (query === '(display-mode: standalone)') {
        return {
          media: query,
          matches: true,
          onchange: null,
          addListener: () => {},
          removeListener: () => {},
          addEventListener: () => {},
          removeEventListener: () => {},
          dispatchEvent: () => false,
        } as MediaQueryList
      }
      return originalMatchMedia(query)
    }
  })

  await page.goto(`${ROOM_URL}?thread=%24root`)
  await expect(
    page.getByRole('complementary', { name: 'Thread' }),
  ).toBeVisible()

  const geometry = await page.evaluate(() => {
    const drawer = document.querySelector<HTMLElement>('.thread-panel')!
    const composer = document.querySelector<HTMLElement>(
      '.thread-panel > .composer',
    )!
    const drawerBox = drawer.getBoundingClientRect()
    const composerBox = composer.getBoundingClientRect()
    return {
      drawerBottom: drawerBox.bottom,
      composerBottom: composerBox.bottom,
      viewportBottom: window.innerHeight,
      boxSizing: getComputedStyle(drawer).boxSizing,
    }
  })

  expect(geometry.boxSizing).toBe('border-box')
  expect(geometry.drawerBottom).toBeLessThanOrEqual(
    geometry.viewportBottom + EDGE_SUBPIXEL_EPSILON_PX,
  )
  expect(geometry.composerBottom).toBeLessThanOrEqual(
    geometry.viewportBottom + EDGE_SUBPIXEL_EPSILON_PX,
  )
})

test('utility pages are full-width with no sidebar', async ({ page }) => {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto('/licenses')

  await expect(page.locator('.shell-body')).toHaveClass(/mode-utility/)
  expect(await shown(page, '.sidebar')).toBe('hidden')
  // The old centered 56rem column, which now lives only here.
  expect(await width(page, '.shell main')).toBeLessThanOrEqual(56 * 16 + 1)
})

test('narrow: settings back navigation leaves the timeline uncovered', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto(ROOM_URL)
  await expect(page.locator('.timeline')).toBeVisible()

  await page.getByRole('link', { name: 'Settings' }).click()
  await expect(page.getByRole('heading', { name: 'Settings' })).toBeVisible()
  await page.goBack()

  await expect(page).toHaveURL(ROOM_URL)
  await expect(page.locator('.timeline')).toBeVisible()
  await expectPaneCenterUncovered(page, '.timeline')
})

for (const width of [390, 1440]) {
  test(`room information opens a member profile before starting a DM at ${width}px`, async ({
    page,
  }, testInfo) => {
    await signIn(page)
    await page.setViewportSize({ width, height: 844 })
    await page.route(/\/rooms\/[^/]+\/members\/page(?:\?.*)?$/, (route) =>
      route.fulfill({
        json: {
          data: {
            members: [
              { user_id: '@me:hs', membership: 'join', display_name: 'Me' },
              {
                user_id: '@alice:hs',
                membership: 'join',
                display_name: 'Alice',
              },
            ],
            total: 2,
            complete: true,
            roles: 'unavailable',
            snapshot: { status: 'available', refresh: { state: 'idle' } },
          },
        },
      }),
    )
    const dmRequests: unknown[] = []
    await page.route(/\/rooms\/dm$/, (route) => {
      dmRequests.push(route.request().postDataJSON())
      return route.fulfill({ json: { data: { room_id: '!dm:hs' } } })
    })

    await page.goto(ROOM_URL)
    await expect(page.locator('.timeline')).toBeVisible()
    const roomTitle = page.getByRole('button', {
      name: 'Open room information',
    })
    await roomTitle.click()
    const panel = page.getByRole('complementary', { name: 'Room information' })
    await expect(panel).toBeVisible()

    const alice = panel.getByRole('button', {
      name: 'View information for Alice (@alice:hs)',
    })
    const userInfo = page.getByRole('complementary', {
      name: 'User information',
    })
    const close = userInfo.getByRole('button', { name: 'Close' })

    await alice.press('Enter')
    await expect(close).toBeFocused()
    await close.press('Enter')
    await expect(roomTitle).toBeFocused()

    await roomTitle.press('Enter')
    await alice.press('Enter')
    await expect(close).toBeFocused()
    await close.press('Escape')
    await expect(roomTitle).toBeFocused()

    await roomTitle.press('Enter')
    await alice.press('Enter')
    await userInfo.getByRole('button', { name: 'Back' }).press('Enter')
    await expect(panel.getByRole('button', { name: 'Close' })).toBeFocused()
    await expect(userInfo).toHaveCount(0)
    await expectPaneCenterUncovered(page, '#room-info-panel')
    await panel.getByRole('button', { name: 'Close' }).click()

    await roomTitle.press('Enter')
    if (width === 390 && testInfo.project.use.hasTouch) {
      await alice.tap()
    } else {
      await alice.click()
    }
    await expect(userInfo.getByText('@alice:hs', { exact: true })).toBeVisible()
    await expect(panel).toHaveCount(0)
    await expect(page).toHaveURL(ROOM_URL)
    await expectPaneCenterUncovered(page, '#user-info-panel')
    expect(dmRequests).toEqual([])

    await userInfo.getByRole('button', { name: 'Direct message' }).click()

    await expect(page).toHaveURL(
      `/${ACCOUNT_ID}/rooms/${encodeURIComponent('!dm:hs')}`,
    )
    expect(dmRequests).toEqual([{ user_id: '@alice:hs' }])
    await expect(userInfo).toHaveCount(0)
    await expect(page.locator('.timeline')).toBeVisible()
    await expectPaneCenterUncovered(page, '.timeline')
  })
}

test('narrow: user information opens from a sender and a DM uncovers the timeline', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.route(/\/rooms\/dm$/, (route) =>
    route.fulfill({ json: { data: { room_id: '!dm:hs' } } }),
  )

  await page.goto(ROOM_URL)
  await expect(page.locator('.timeline')).toBeVisible()
  await page.getByRole('button', { name: '@bob:hs' }).first().click()
  const panel = page.getByRole('complementary', { name: 'User information' })
  await expect(panel).toBeVisible()
  await expect(panel.getByRole('heading', { name: 'Actions' })).toHaveCount(0)
  const placement = await panel.evaluate((element, tolerance) => {
    const name = element.querySelector('.room-info-identity-name')
    const avatar = element.querySelector('.user-avatar')
    const actions = element.querySelector('.room-info-actions')
    const details = element.querySelector('#user-info-details')
    if (
      name === null ||
      avatar === null ||
      actions === null ||
      details === null
    ) {
      throw new Error('user information header is missing a layout piece')
    }
    const nameBox = name.getBoundingClientRect()
    const avatarBox = avatar.getBoundingClientRect()
    const actionsBox = actions.getBoundingClientRect()
    const detailsBox = details.getBoundingClientRect()
    return {
      identityBottom: Math.max(nameBox.bottom, avatarBox.bottom),
      actionsTop: actionsBox.top,
      actionsBottom: actionsBox.bottom,
      detailsTop: detailsBox.top,
      tolerance,
    }
  }, LAYOUT_EDGE_TOLERANCE_PX)
  expect(placement.actionsTop).toBeGreaterThanOrEqual(
    placement.identityBottom - placement.tolerance,
  )
  expect(placement.actionsBottom).toBeLessThanOrEqual(
    placement.detailsTop + placement.tolerance,
  )
  await expect(panel.getByRole('button', { name: 'Verify' })).toHaveAttribute(
    'title',
    'coming soon',
  )
  await panel.getByRole('button', { name: 'Ignore' }).click()
  const notice = page.getByRole('dialog', { name: 'Coming soon' })
  await expect(notice).toBeVisible()
  await notice.getByRole('button', { name: 'Close' }).click()
  await expect(notice).toHaveCount(0)
  await expect(panel.getByRole('button', { name: 'Call' })).toHaveCount(0)
  await panel.getByRole('button', { name: 'Direct message' }).click()

  await expect(page).toHaveURL(
    `/${ACCOUNT_ID}/rooms/${encodeURIComponent('!dm:hs')}`,
  )
  await expect(panel).toHaveCount(0)
  await expect(page.locator('.timeline')).toBeVisible()
  await expectPaneCenterUncovered(page, '.timeline')
})

test('narrow: user information covers a thread that stays mounted', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.route(/\/threads\/[^/]+\/timeline(?:\?.*)?$/, (route) =>
    route.fulfill({
      json: {
        data: {
          events: [
            {
              account_id: ACCOUNT_ID,
              event_id: '$reply',
              room_id: ROOM_ID,
              sender: '@bob:hs',
              origin_ts: 2_000,
              arrival_order: 2_000,
              type: 'm.room.message',
              body: 'inside the thread',
              content: { msgtype: 'm.text', body: 'inside the thread' },
              redacted: false,
              edited: false,
              edit_count: 0,
              relates_to: { rel_type: 'm.thread', event_id: '$root' },
            },
          ],
          next_cursor: null,
        },
      },
    }),
  )
  await page.goto(`${ROOM_URL}?thread=${encodeURIComponent('$root')}`)
  const thread = page.locator('.thread-panel')
  await expect(thread.getByText('inside the thread')).toBeVisible()
  await thread.getByRole('button', { name: '@bob:hs' }).click()
  const panel = page.locator('#user-info-panel')
  await expect(panel).toBeVisible()
  await expect(thread).toBeAttached()
  await expect(thread).toHaveAttribute('inert', '')
  await expect(thread).toHaveClass(/thread-panel-covered/)
  expect(
    await panel.evaluate((element) => getComputedStyle(element).zIndex),
  ).toBe('71')
  await expectPaneCenterUncovered(page, '#user-info-panel')

  await page.setViewportSize({ width: 1400, height: 900 })
  await expect(thread).toBeHidden()
  await expect(panel).toBeVisible()
  await expectPaneCenterUncovered(page, '.timeline')
})

test('room information derives a parent space from its child relationship', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto(ROOM_URL)

  await page.getByRole('button', { name: 'Open room information' }).click()

  const panel = page.getByRole('complementary', { name: 'Room information' })
  await expect(
    panel.getByRole('button', { name: 'Parent: E2E Space One' }),
  ).toBeVisible()
})

/**
 * The Details and Pinned sections render the room-state reads (ADR 0084) and
 * the typed detail reads (ADR 0133), not the "Unavailable" or "Loading…"
 * fallbacks. The mock's values are distinct from every fallback string, so a
 * read that fails cannot pass this.
 */
test('room information shows the room-state reads', async ({ page }) => {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto(ROOM_URL)

  await page.getByRole('button', { name: 'Open room information' }).click()
  const panel = page.getByRole('complementary', { name: 'Room information' })

  const detail = (label: string) =>
    panel
      .locator('dt')
      .filter({ hasText: new RegExp(`^${label}$`) })
      .locator('+ dd')
  await expect(detail('Encryption')).toHaveText('m.megolm.v1.aes-sha2')
  await expect(detail('Access')).toHaveText('invite')
  await expect(detail('History visibility')).toHaveText('shared')
  await expect(detail('Guest access')).toHaveText('forbidden')
  await expect(detail('Members')).toHaveText('2 joined · 1 invited')
  await expect(detail('Advertised aliases')).toHaveText('#e2e-alt:e2e.test')
  await expect(detail('Aliases on your homeserver')).toHaveText(
    '#e2e-local:e2e.test',
  )
  // The Advanced group starts collapsed and opens on its summary.
  const serverAcl = detail('Server ACL')
  await expect(serverAcl).toBeHidden()
  await panel.getByText('Advanced', { exact: true }).click()
  await expect(serverAcl).toHaveText('No server ACL (no servers denied)')
  await expect(detail('Directory visibility')).toHaveText('Private')
  await expect(panel.getByText('No pinned messages.')).toBeVisible()
  await expect(panel.getByRole('alert')).toHaveCount(0)
})

/**
 * A homeserver answer that expires while the panel sits open and quiet must
 * say so (ADR 0133 decision 3): the server publishes nothing when a timestamp
 * merely passes, so the panel's own clock has to move. The mock's answers
 * expire 15 minutes after it serves them; the page clock starts at real time
 * and is run forward past that, firing the panel's timer, with no frame,
 * reconnect, or interaction in between.
 */
test('room information marks a homeserver answer stale when it expires', async ({
  page,
}) => {
  await page.clock.install({ time: new Date() })
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto(ROOM_URL)

  await page.getByRole('button', { name: 'Open room information' }).click()
  const panel = page.getByRole('complementary', { name: 'Room information' })
  const detail = (label: string) =>
    panel
      .locator('dt')
      .filter({ hasText: new RegExp(`^${label}$`) })
      .locator('+ dd')
  const aliases = detail('Aliases on your homeserver')
  await expect(aliases).toHaveText('#e2e-local:e2e.test')

  await page.clock.runFor(16 * 60_000)
  await expect(aliases).toHaveText('#e2e-local:e2e.test · may be out of date')
  await panel.getByText('Advanced', { exact: true }).click()
  await expect(detail('Directory visibility')).toHaveText(
    'Private · may be out of date',
  )
})

/**
 * The ADR 0133 rows carry long values (alias lists, the server ACL summary)
 * and notes; at phone width they must wrap inside the panel, Advanced group
 * included, rather than widen it past the viewport.
 */
test('narrow: room information details wrap inside the panel', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto(ROOM_URL)

  await page
    .getByRole('button', { name: 'Open room information' })
    .first()
    .click()
  const panel = page.getByRole('complementary', { name: 'Room information' })
  await expect(
    panel
      .locator('dt')
      .filter({ hasText: /^Members$/ })
      .locator('+ dd'),
  ).toHaveText('2 joined · 1 invited')
  await panel.getByText('Advanced', { exact: true }).click()
  await expect(
    panel
      .locator('dt')
      .filter({ hasText: /^Server ACL$/ })
      .locator('+ dd'),
  ).toBeVisible()
  const overflow = await panel.evaluate((node) => ({
    scroll: node.scrollWidth,
    client: node.clientWidth,
    right: node.getBoundingClientRect().right,
  }))
  expect(overflow.scroll).toBeLessThanOrEqual(overflow.client)
  expect(overflow.right).toBeLessThanOrEqual(390)
})

for (const width of [390, 1024, 1440]) {
  test(`room information scrolls and pages members at ${width}px`, async ({
    page,
  }) => {
    await signIn(page)
    await page.setViewportSize({ width, height: 844 })
    const members = [
      {
        user_id: '@me:hs',
        membership: 'join',
        display_name: 'Me',
        power_level: 'infinite',
        is_creator: true,
      },
      ...Array.from({ length: 30 }, (_, index) => {
        const number = String(index + 1).padStart(2, '0')
        return {
          user_id: `@member${number}:hs`,
          membership: 'join',
          display_name: `Member ${number}`,
          power_level: 0,
        }
      }),
    ]
    await page.route(/\/rooms\/[^/]+\/members\/page(?:\?.*)?$/, (route) => {
      const cursor = new URL(route.request().url()).searchParams.get('cursor')
      return route.fulfill({
        json: {
          data: {
            members:
              cursor === 'page-two' ? members.slice(21) : members.slice(0, 21),
            next_cursor: cursor === 'page-two' ? null : 'page-two',
            total: members.length,
            complete: true,
            roles: 'resolved',
            snapshot: { status: 'available', refresh: { state: 'idle' } },
          },
        },
      })
    })

    await page.goto(ROOM_URL)
    await expect(page.locator('.timeline')).toBeVisible()
    await page.getByRole('button', { name: 'Open room information' }).click()
    const panel = page.getByRole('complementary', { name: 'Room information' })
    await expect(panel).toBeVisible()

    await expect(panel.getByText('Creator · Power level ∞')).toBeVisible()
    await expect(
      panel.getByText(/Showing 21 of 31 available members/),
    ).toBeVisible()
    const showMore = panel.getByRole('button', { name: 'Show more' })
    await expect(panel.getByText('Member 30', { exact: true })).toHaveCount(0)

    const initial = await panel.evaluate((element) => ({
      clientHeight: element.clientHeight,
      overflowY: getComputedStyle(element).overflowY,
      scrollHeight: element.scrollHeight,
      scrollTop: element.scrollTop,
    }))
    expect(initial.overflowY).toBe('auto')
    expect(initial.scrollHeight).toBeGreaterThan(initial.clientHeight)
    expect(initial.scrollTop).toBe(0)

    await panel.hover()
    // Firefox translates one wheel event into a smaller scroll than Chromium.
    // Repeat the user gesture so the last row is reached in every browser.
    for (let attempt = 0; attempt < 3; attempt += 1) {
      await page.mouse.wheel(0, 5000)
    }
    await expect
      .poll(() => panel.evaluate((element) => element.scrollTop))
      .toBeGreaterThan(0)

    await showMore.click()
    await expect(
      panel.getByText(/Showing 31 of 31 available members/),
    ).toBeVisible()
    await expect(showMore).toHaveCount(0)
    await panel.evaluate((element) => {
      element.scrollTop = element.scrollHeight
    })

    const lastMember = panel.getByText('Member 30', { exact: true })
    await expect(lastMember).toBeVisible()
    await expect
      .poll(() =>
        // The tolerance has to be *passed in*: this runs in the browser, so it
        // cannot close over the module constant. It matters more here than at the
        // matcher-based sites — a sub-pixel overhang makes the poll condition
        // never become true, and the failure is a bare "expected true, received
        // false" after the poll times out rather than an assertion naming the two
        // edges that missed each other.
        lastMember.evaluate((element, tolerance) => {
          const panel = element.closest<HTMLElement>('.room-info-panel')
          if (panel === null) {
            return false
          }
          const panelBox = panel.getBoundingClientRect()
          const memberBox = element.getBoundingClientRect()
          return (
            memberBox.top >= panelBox.top - tolerance &&
            memberBox.bottom <= panelBox.bottom + tolerance
          )
        }, LAYOUT_EDGE_TOLERANCE_PX),
      )
      .toBe(true)
  })
}

for (const width of [390, 1440]) {
  test(`room information loads all members in a bounded window at ${width}px`, async ({
    page,
  }) => {
    await signIn(page)
    await page.setViewportSize({ width, height: 844 })
    const total = 1051
    const reads: Array<[number, number]> = []
    let resume = () => {}
    const paused = new Promise<void>((resolve) => {
      resume = resolve
    })
    await page.route(
      /\/rooms\/[^/]+\/members\/page(?:\?.*)?$/,
      async (route) => {
        const params = new URL(route.request().url()).searchParams
        const start = Number(params.get('cursor') ?? 0)
        const limit = Number(params.get('limit'))
        reads.push([start, limit])
        if (start === 550) await paused
        const end = Math.min(start + limit, total)
        return route.fulfill({
          json: {
            data: {
              members: Array.from({ length: end - start }, (_, index) => ({
                user_id: `@member${start + index}:hs`,
                display_name: `Member ${start + index}`,
                membership: 'join',
                power_level: 0,
              })),
              complete: true,
              snapshot: { status: 'available', refresh: { state: 'idle' } },
              roles: 'resolved',
              total,
              next_cursor: end === total ? null : String(end),
            },
          },
        })
      },
    )

    await page.goto(ROOM_URL)
    await page.getByRole('button', { name: 'Open room information' }).click()
    const panel = page.getByRole('complementary', { name: 'Room information' })
    const section = panel.getByRole('region', { name: 'Members' })
    const showAll = section.getByRole('button', { name: 'Show all' })
    const refresh = section.getByRole('button', {
      name: 'Refresh',
      exact: true,
    })
    await expect(showAll).toBeEnabled()
    expect((await showAll.boundingBox())!.x).toBeLessThan(
      (await refresh.boundingBox())!.x,
    )
    const rows = section.getByRole('listitem')
    try {
      await expect(rows.first()).toHaveAttribute('aria-setsize', String(total))
      await showAll.click()
      await expect(
        section.getByText(/Showing 550 of 1051 available members/),
      ).toBeVisible()
      await expect(rows.first()).toHaveAttribute('aria-setsize', String(total))
    } finally {
      resume()
    }
    await expect(
      section.getByText(/Showing 1051 of 1051 available members/),
    ).toBeVisible()
    expect(reads).toEqual([
      [0, 50],
      [50, 500],
      [550, 500],
      [1050, 500],
    ])
    await expect(showAll).toBeDisabled()

    expect(await rows.count()).toBeLessThan(50)
    const edge = rows.last()
    const position = Number(await edge.getAttribute('aria-posinset'))
    await edge
      .getByRole('button')
      .evaluate((button: HTMLButtonElement) =>
        button.focus({ preventScroll: true }),
      )
    await page.keyboard.press('Tab')
    await expect(
      section.getByRole('button', {
        name: `View information for Member ${position} (@member${position}:hs)`,
      }),
    ).toBeFocused()

    await panel.evaluate((element) => {
      element.scrollTop = element.scrollHeight
    })
    const last = section.getByRole('button', {
      name: 'View information for Member 1050 (@member1050:hs)',
    })
    await expect(last).toBeInViewport()
    await expect(
      section.getByRole('button', {
        name: `View information for Member ${position} (@member${position}:hs)`,
      }),
    ).toBeFocused()
    expect(await rows.count()).toBeLessThan(50)
  })
}

test('collapsing the sidebar survives a reload', async ({ page }) => {
  await openRoom(page)

  await page.getByRole('button', { name: 'Hide rooms' }).click()
  expect(await shown(page, '.sidebar')).toBe('hidden')

  await page.reload()
  await expect(page.getByRole('button', { name: 'Show rooms' })).toBeVisible()
  expect(await shown(page, '.sidebar')).toBe('hidden')

  await page.getByRole('button', { name: 'Show rooms' }).click()
  expect(await shown(page, '.sidebar')).toBe('visible')
})

test('the collapsed rooms tab stays fully on screen', async ({ page }) => {
  await openRoom(page)
  await page.getByRole('button', { name: 'Hide rooms' }).click()

  // Collapsed, this tab is the only pointer route back to the room list, and
  // `.shell { overflow: hidden }` clips anything past the viewport edge.
  const tab = page.getByRole('button', { name: 'Show rooms' })
  const box = await tab.boundingBox()
  expect(box).not.toBeNull()
  expect(box!.x).toBeGreaterThanOrEqual(0)
  const pill = await tab.locator('span').boundingBox()
  expect(pill).not.toBeNull()
  expect(pill!.x).toBeGreaterThanOrEqual(0)
})

test('the collapsed spaces tab stays fully on screen', async ({ page }) => {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto('/')
  await page.getByRole('button', { name: 'Hide spaces' }).click()

  // Collapsed, the picker is `display: none`, so this tab becomes the sidebar's
  // first child — the same negative-margin trap as the rooms tab above, and the
  // only pointer route back to the picker.
  const tab = page.getByRole('button', { name: 'Show spaces' })
  const box = await tab.boundingBox()
  expect(box).not.toBeNull()
  expect(box!.x).toBeGreaterThanOrEqual(0)
  await tab.click()
  await expect(page.locator('.space-picker')).toBeVisible()
})

test('narrow: a collapsed spaces pane is never stranded', async ({ page }) => {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto('/')
  // Collapse on desktop, where the toggle exists, then narrow the window: the
  // toggle is gone at this width and `mod+alt+s` is inert, so honoring the
  // persisted collapse would leave no way back.
  await page.getByRole('button', { name: 'Hide spaces' }).click()
  await expect(page.locator('.space-picker')).toBeHidden()

  await page.setViewportSize({ width: 390, height: 844 })
  await expect(page.locator('.space-picker')).toBeVisible()
})

test('narrow: spaces can be reordered without a keyboard', async ({ page }) => {
  // Reordering needs two populated roots; the normal second fixture is empty.
  await page.route('**/spaces/graph?*', (route) =>
    route.fulfill({
      json: {
        data: {
          links: ['!space-one:hs', '!space-two:hs'].map((parent_room_id) => ({
            parent_room_id,
            child_room_id: ROOM_ID,
            source: 'child',
            canonical: false,
            origin_ts: 0,
          })),
        },
      },
    }),
  )
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/')

  // A phone has no Ctrl-Alt-R, and touch drag-and-drop is uneven across
  // engines, so the toggle has to be reachable at this width.
  await expect(
    page.getByRole('button', { name: 'E2E Space Two' }),
  ).toBeVisible()
  const toggle = page.getByRole('button', { name: 'Reorder spaces' })
  await expect(toggle).toBeVisible()
  const box = await toggle.boundingBox()
  expect(box).not.toBeNull()
  expect(box!.x).toBeGreaterThanOrEqual(0)

  const widthBefore = await page.evaluate(
    () => document.querySelector<HTMLElement>('.space-picker')!.scrollWidth,
  )
  await toggle.click()
  // The ◀ ▶ pair sits under its avatar, so turning the mode on must not make
  // the strip any wider — only taller.
  expect(
    await page.evaluate(
      () => document.querySelector<HTMLElement>('.space-picker')!.scrollWidth,
    ),
  ).toBeLessThanOrEqual(widthBefore)
  // Horizontal strip: the axis is left/right here, not up/down.
  const forward = page.getByRole('button', {
    name: 'Move E2E Space One right',
  })
  await expect(forward).toBeVisible()
  await forward.click()

  const order = await page.evaluate(() =>
    [...document.querySelectorAll<HTMLElement>('[data-space-key]')].map(
      (button) => button.getAttribute('aria-label'),
    ),
  )
  expect(order).toEqual(['E2E Space Two', 'E2E Space One'])
})

test('the rooms edge tab drags to resize without collapsing', async ({
  page,
}) => {
  await openRoom(page)
  const sidebar = page.locator('.sidebar')
  const before = await width(page, '.sidebar')
  const tab = page.getByRole('button', { name: 'Hide rooms' })
  const box = await tab.boundingBox()
  expect(box).not.toBeNull()

  await page.mouse.move(box!.x + box!.width / 2, box!.y + box!.height / 2)
  await page.mouse.down()
  await page.mouse.move(box!.x + box!.width / 2 + 80, box!.y + box!.height / 2)
  await page.mouse.up()

  await expect.poll(() => width(page, '.sidebar')).toBeGreaterThan(before!)
  await expect(sidebar).toBeVisible()
  await expect(tab).toHaveAttribute('aria-expanded', 'true')
})

test('the rooms edge tab sits close to the favorite controls', async ({
  page,
}) => {
  await openRoom(page)
  const favorite = page
    .locator('.room-row')
    .first()
    .getByRole('button', {
      name: /^Pin .+ to top$/,
    })
  const tab = page.getByRole('button', { name: 'Hide rooms' }).locator('span')

  const [favoriteBox, tabBox] = await Promise.all([
    favorite.boundingBox(),
    tab.boundingBox(),
  ])
  expect(tabBox).not.toBeNull()
  expect(favoriteBox).not.toBeNull()
  expect(tabBox!.x - (favoriteBox!.x + favoriteBox!.width)).toBeLessThanOrEqual(
    16,
  )
})

test('narrow: connection indicator sits immediately after the room name', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto(ROOM_URL)
  await expectRoomReady(page)
  await expect(page.locator('.topbar-room-title')).toContainText('E2E Room')

  const geometry = await page.evaluate(() => {
    const title = document.querySelector<HTMLElement>('.topbar-room-title')!
    const span = title.querySelector('span')!
    const range = document.createRange()
    range.selectNodeContents(span)
    const text = range.getBoundingClientRect()
    const conn = document.querySelector<HTMLElement>('.conn')!
    const actions = document.querySelector<HTMLElement>('.topbar-actions')!
    return {
      textRight: text.right,
      connLeft: conn.getBoundingClientRect().left,
      connRight: conn.getBoundingClientRect().right,
      actionsLeft: actions.getBoundingClientRect().left,
    }
  })

  // The live-socket dot follows the name, not the stretched title box.
  expect(geometry.connLeft - geometry.textRight).toBeGreaterThanOrEqual(-1)
  expect(geometry.connLeft - geometry.textRight).toBeLessThan(20)
  // Leftover space belongs between the indicator and the action cluster.
  expect(geometry.actionsLeft - geometry.connRight).toBeGreaterThan(24)
})

test('topbar stays pinned when the composer is focused', async ({ page }) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto(ROOM_URL)
  await expectRoomReady(page)
  // Live is the socket. The placeholder stays the generic "Message" until
  // the room list names this room; WebKit in a long suite loses that race.
  const composer = page.getByRole('textbox', { name: 'Message E2E Room' })
  await expect(composer).toBeVisible()
  const emptyComposer = await composer.evaluate((el) => {
    const textarea = el as HTMLTextAreaElement
    return {
      height: textarea.getBoundingClientRect().height,
      lineHeight: Number.parseFloat(getComputedStyle(textarea).lineHeight),
      paddingTop: Number.parseFloat(getComputedStyle(textarea).paddingTop),
      paddingBottom: Number.parseFloat(
        getComputedStyle(textarea).paddingBottom,
      ),
      placeholder: textarea.placeholder,
      value: textarea.value,
    }
  })
  expect(emptyComposer.value).toBe('')
  expect(emptyComposer.placeholder).toBe('Message E2E Room')
  expect(emptyComposer.height).toBeLessThanOrEqual(
    emptyComposer.lineHeight +
      emptyComposer.paddingTop +
      emptyComposer.paddingBottom +
      4,
  )

  await composer.fill('typing should not move the app shell')
  await expect(
    page
      .getByRole('banner')
      .getByRole('button', { name: 'Open room information' }),
  ).toBeVisible()
  await expect(page.getByRole('button', { name: 'Jump' })).toHaveCount(0)
  await expect(page.locator('.room-head')).toBeHidden()
  await expect(page.locator('.topbar-room-title')).toContainText('E2E Room')

  const geometry = await page.evaluate(() => {
    const topbar = document.querySelector<HTMLElement>('.topbar')!
    const shell = document.querySelector<HTMLElement>('.shell')!
    const composer = document.querySelector<HTMLElement>('.composer')!
    const timeline = document.querySelector<HTMLElement>('.timeline')!
    return {
      scrollY: window.scrollY,
      top: topbar.getBoundingClientRect().top,
      topGap:
        timeline.getBoundingClientRect().top -
        topbar.getBoundingClientRect().bottom,
      topbarPosition: getComputedStyle(topbar).position,
      shellPosition: getComputedStyle(shell).position,
      shellTop: shell.getBoundingClientRect().top,
      bottomGap:
        shell.getBoundingClientRect().bottom -
        composer.getBoundingClientRect().bottom,
      bodyOverflow: getComputedStyle(document.body).overflow,
    }
  })

  expect(geometry.scrollY).toBe(0)
  expect(geometry.top).toBe(0)
  expect(geometry.topGap).toBeLessThanOrEqual(12)
  expect(geometry.topbarPosition).toBe('sticky')
  expect(geometry.shellPosition).toBe('fixed')
  expect(geometry.shellTop).toBe(0)
  expect(geometry.bottomGap).toBeLessThanOrEqual(8)
  expect(geometry.bodyOverflow).toBe('hidden')
})

test('standalone iOS focus inset leaves only a small composer gap', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  const newest = 'standalone newest message'
  await page.route(/\/rooms\/[^/]+\/timeline(?:\?.*)?$/, (route) =>
    route.fulfill({
      json: {
        data: {
          events: [
            ...Array.from({ length: 7 }, (_, index) =>
              sparseEvent(
                `$standalone-${index}`,
                `standalone message ${index}`,
              ),
            ),
            sparseEvent('$standalone-newest', newest),
          ],
          next_cursor: null,
        },
      },
    }),
  )
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'platform', {
      configurable: true,
      get: () => 'iPhone',
    })
    Object.defineProperty(navigator, 'userAgent', {
      configurable: true,
      get: () =>
        'Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15',
    })
    Object.defineProperty(navigator, 'userAgentData', {
      configurable: true,
      value: { platform: 'iOS' },
    })
    Object.defineProperty(navigator, 'standalone', {
      configurable: true,
      value: true,
    })
    const originalMatchMedia = window.matchMedia.bind(window)
    window.matchMedia = (query: string): MediaQueryList => {
      if (query === '(display-mode: standalone)') {
        return {
          media: query,
          matches: true,
          onchange: null,
          addListener: () => {},
          removeListener: () => {},
          addEventListener: () => {},
          removeEventListener: () => {},
          dispatchEvent: () => false,
        } as MediaQueryList
      }
      return originalMatchMedia(query)
    }
  })
  await page.goto(ROOM_URL)
  await expectRoomReady(page)
  await expect(page.locator('html')).toHaveCSS(
    '--app-standalone-composer-bottom-padding',
    '4px',
  )

  await page.getByRole('textbox', { name: /^Message/ }).focus()
  await expect(page.locator('html')).toHaveCSS(
    '--app-keyboard-accessory-inset',
    '4px',
  )
  await page.waitForTimeout(50)

  const geometry = await page.evaluate(() => {
    const shell = document.querySelector<HTMLElement>('.shell')!
    const timeline = document.querySelector<HTMLElement>('.timeline')!
    const newestRow = [
      ...document.querySelectorAll<HTMLElement>('.event-row'),
    ].find((row) => row.textContent?.includes('standalone newest message'))!
    const composer = document.querySelector<HTMLElement>(
      '.room-stream > .composer',
    )!
    const newestBox = newestRow.getBoundingClientRect()
    const timelineBox = timeline.getBoundingClientRect()
    return {
      bottomGap:
        shell.getBoundingClientRect().bottom -
        composer.getBoundingClientRect().bottom,
      newestBottom: newestBox.bottom,
      timelineBottom: timelineBox.bottom,
      shellHeight: shell.getBoundingClientRect().height,
    }
  })

  await expect(page.locator('.event-row', { hasText: newest })).toBeVisible()
  expect(geometry.bottomGap).toBeLessThanOrEqual(12)
  expect(geometry.newestBottom).toBeLessThanOrEqual(
    geometry.timelineBottom + LAYOUT_EDGE_TOLERANCE_PX,
  )
  expect(geometry.shellHeight).toBeGreaterThan(700)
})

test('narrow: delayed thread badges preserve the bottom-pinned newest message', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  const newest = 'newest with replies'
  const newestId = '$threaded-newest'
  await page.route(/\/rooms\/[^/]+\/timeline(?:\?.*)?$/, (route) =>
    route.fulfill({
      json: {
        data: {
          events: [
            ...Array.from({ length: 8 }, (_, index) =>
              sparseEvent(
                `$thread-hydration-${index}`,
                `thread hydration ${index}`,
              ),
            ),
            sparseEvent(newestId, newest),
          ],
          next_cursor: null,
        },
      },
    }),
  )
  await page.route(/\/rooms\/[^/]+\/threads$/, async (route) => {
    await new Promise((resolve) => setTimeout(resolve, 120))
    await route.fulfill({
      json: {
        data: [
          {
            root_event_id: newestId,
            reply_count: 3,
            latest_reply_event_id: '$reply-latest',
            latest_reply_ts: Date.now(),
          },
        ],
      },
    })
  })

  await page.goto(ROOM_URL)
  await expectRoomReady(page)
  await expect(page.getByRole('button', { name: /3 replies/ })).toBeVisible()

  const geometry = await page.evaluate((body) => {
    const timeline = document.querySelector<HTMLElement>('.timeline')!
    const newestRow = [
      ...document.querySelectorAll<HTMLElement>('.event-row'),
    ].find((row) => row.textContent?.includes(body))!
    const timelineBox = timeline.getBoundingClientRect()
    const rowBox = newestRow.getBoundingClientRect()
    return {
      rowBottom: rowBox.bottom,
      timelineBottom: timelineBox.bottom,
      distanceFromBottom:
        timeline.scrollHeight - timeline.scrollTop - timeline.clientHeight,
    }
  }, newest)

  expect(geometry.rowBottom).toBeLessThanOrEqual(
    geometry.timelineBottom + LAYOUT_EDGE_TOLERANCE_PX,
  )
  expect(geometry.distanceFromBottom).toBeLessThanOrEqual(2)
})

test('narrow: event timestamps do not wrap after mobile chrome settles', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto(ROOM_URL)
  await expectRoomReady(page)

  await expect(page.locator('.event-head time').first()).toBeVisible()
  await page.getByRole('textbox', { name: /^Message/ }).fill('typing')

  const timestamps = await page.locator('.event-head time').evaluateAll((els) =>
    els.map((el) => {
      return {
        rectCount: el.getClientRects().length,
        text: el.textContent ?? '',
        whiteSpace: getComputedStyle(el).whiteSpace,
      }
    }),
  )
  const senders = await page
    .locator('.event-head .event-sender')
    .evaluateAll((els) => els.map((el) => el.getBoundingClientRect().width))

  expect(timestamps.length).toBeGreaterThan(0)
  for (const timestamp of timestamps) {
    expect(timestamp.text).toMatch(/^(?:1[0-2]|[1-9]):[0-5][0-9][ap]m$/)
    expect(timestamp.whiteSpace).toBe('nowrap')
    expect(timestamp.rectCount).toBe(1)
  }
  expect(senders.length).toBeGreaterThan(0)
  expect(senders.every((width) => width > 0)).toBe(true)
})

test('narrow: message actions fit as icon buttons', async ({ page }) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto(ROOM_URL)
  await expectRoomReady(page)

  const body = `mobile action fit ${Date.now()}`
  await page.getByRole('textbox', { name: /^Message/ }).fill(body)
  await page.getByRole('button', { name: 'Send', exact: true }).click()

  const row = page.locator('.event-row', { hasText: body }).last()
  await expect(row).toBeVisible()
  // A pending echo already shows as this row but carries no action bar, so a
  // tap before the send lands opens nothing.
  await expectSendsSettled(page)
  await expect(row.getByRole('button', { name: 'Reply' })).toHaveCount(0)
  await tapMessageBody(row.locator('.event-body'))

  await expect(row.getByRole('button', { name: 'Reply' })).toBeVisible()
  await expect(row.getByRole('button', { name: 'Thread' })).toBeVisible()
  await expect(row.getByRole('button', { name: 'React' })).toBeVisible()
  await expect(row.getByRole('button', { name: 'Edit' })).toBeVisible()
  await expect(row.getByRole('button', { name: 'Delete' })).toBeVisible()

  const initial = await mobileActionGeometry(row.locator('.event-actions'))
  expect(initial.right).toBeLessThanOrEqual(initial.viewportWidth)
  expect(initial.buttonCount).toBeGreaterThanOrEqual(5)
  expect(initial.iconCount).toBe(initial.buttonCount)
  expect(initial.visibleLabelCount).toBe(0)

  await row.getByRole('button', { name: 'Delete' }).click()
  await expect(
    row.getByRole('button', { name: 'Confirm delete' }),
  ).toBeVisible()
  await expect(row.getByRole('button', { name: 'Cancel' })).toBeVisible()

  const confirming = await mobileActionGeometry(row.locator('.event-actions'))
  expect(confirming.right).toBeLessThanOrEqual(confirming.viewportWidth)
  expect(confirming.iconCount).toBe(confirming.buttonCount)
  expect(confirming.visibleLabelCount).toBe(0)
})

test('narrow: opening message actions does not move the sender or avatar', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto(ROOM_URL)
  await expectRoomReady(page)

  const body = `stable header ${Date.now()}`
  await page.getByRole('textbox', { name: /^Message/ }).fill(body)
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  const row = page.locator('.event-row', { hasText: body }).last()
  await expect(row).toBeVisible()
  // A pending echo renders the row but carries no action bar, so the tap below
  // needs the send confirmed, not merely painted.
  await expectSendsSettled(page)

  const before = await rowHeaderGeometry(row)
  await tapMessageBody(row.locator('.event-body'))
  await expect(row.getByRole('button', { name: 'Reply' })).toBeVisible()
  const after = await rowHeaderGeometry(row)

  expect(Math.abs(after.senderLeft - before.senderLeft)).toBeLessThanOrEqual(
    LAYOUT_EDGE_TOLERANCE_PX,
  )
  expect(Math.abs(after.senderTop - before.senderTop)).toBeLessThanOrEqual(
    LAYOUT_EDGE_TOLERANCE_PX,
  )
  expect(Math.abs(after.avatarLeft - before.avatarLeft)).toBeLessThanOrEqual(
    LAYOUT_EDGE_TOLERANCE_PX,
  )
  expect(Math.abs(after.avatarTop - before.avatarTop)).toBeLessThanOrEqual(
    LAYOUT_EDGE_TOLERANCE_PX,
  )
})

test('narrow: tapping a second message dismisses the first action bar', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto(ROOM_URL)
  await expectRoomReady(page)

  const first = `first action ${Date.now()}`
  const second = `second action ${Date.now()}`
  const composer = page.getByRole('textbox', { name: /^Message/ })
  await composer.fill(first)
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  const row1 = page.locator('.event-row', { hasText: first }).last()
  await expect(row1).toBeVisible()
  await composer.fill(second)
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  const row2 = page.locator('.event-row', { hasText: second }).last()
  await expect(row2).toBeVisible()
  await expectSendsSettled(page)

  await tapMessageBody(row1.locator('.event-body'))
  await expect(row1.getByRole('button', { name: 'Reply' })).toBeVisible()
  await expect(row2.getByRole('button', { name: 'Reply' })).toHaveCount(0)

  await tapMessageBody(row2.locator('.event-body'))
  await expect(row2.getByRole('button', { name: 'Reply' })).toBeVisible()
  await expect(row1.getByRole('button', { name: 'Reply' })).toHaveCount(0)
})

test('narrow: thread badge opens on the first tap', async ({ page }) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.route(/\/rooms\/[^/]+\/threads$/, (route) =>
    route.fulfill({
      json: {
        data: [
          {
            root_event_id: '$seed-image:hs',
            reply_count: 2,
            latest_reply_event_id: '$thread-reply',
            latest_reply_ts: Date.now(),
          },
        ],
      },
    }),
  )
  await page.route(/\/threads\/[^/]+\/timeline$/, (route) =>
    route.fulfill({ json: { data: { events: [], next_cursor: null } } }),
  )

  await page.goto(ROOM_URL)
  await expectRoomReady(page)

  const badge = page.getByRole('button', { name: /2 replies/ })
  await expect(badge).toBeVisible()
  const badgeRow = page.locator('.event-row', { has: badge })
  await expect(badgeRow.getByRole('button', { name: 'Reply' })).toHaveCount(0)
  await badge.click()

  await expect(
    page.getByRole('complementary', { name: 'Thread' }),
  ).toBeVisible()
})

test('narrow: opening a thread from the unread drawer uncovers the thread pane', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  // Real-ish timestamps: the reply is recent, sits just past the room read
  // marker, and the drawer flags it. Fixed tiny values (100/200) predate the
  // reconcile recency window (ADR 0096 addendum) and never reach the badge.
  const rootTs = Date.now() - 20_000
  const replyTs = Date.now() - 10_000
  const markerTs = Date.now() - 15_000
  const root = {
    account_id: '11111111-1111-4111-8111-111111111111',
    event_id: '$seed-image:hs',
    room_id: ROOM_ID,
    sender: '@bob:hs',
    state_key: null,
    origin_ts: rootTs,
    type: 'm.room.message',
    content: { msgtype: 'm.text', body: 'root body' },
    body: 'root body',
    relates_to: null,
    redacted: false,
    redaction_event_id: null,
    sender_trust: null,
    edited: false,
    edit_count: 0,
    latest_edit_ts: null,
    reactions: null,
  }
  const reply = {
    ...root,
    event_id: '$thread-reply:hs',
    origin_ts: replyTs,
    body: 'hidden reply',
    content: { msgtype: 'm.text', body: 'hidden reply' },
    relates_to: { rel_type: 'm.thread', event_id: '$seed-image:hs' },
  }
  await page.route(/\/rooms\/[^/]+\/timeline(?:\?.*)?$/, (route) =>
    route.fulfill({
      json: { data: { events: [root, reply], next_cursor: null } },
    }),
  )
  await page.route(/\/rooms\/[^/]+\/threads$/, (route) =>
    route.fulfill({
      json: {
        data: [
          {
            root_event_id: '$seed-image:hs',
            reply_count: 1,
            latest_reply_event_id: '$thread-reply:hs',
            latest_reply_ts: replyTs,
          },
        ],
      },
    }),
  )
  await page.route(/\/threads\/[^/]+\/timeline(?:\?.*)?$/, (route) =>
    route.fulfill({ json: { data: { events: [reply], next_cursor: null } } }),
  )
  await page.route(/\/devices\/[^/]+\/state\/[^/]+(?:\?.*)?$/, (route) => {
    const namespace = new URL(route.request().url()).pathname.split('/').pop()
    route.fulfill({
      json: {
        data: {
          namespace,
          entries:
            namespace === 'read_markers'
              ? {
                  [ROOM_ID]: {
                    value: { event_id: '$before:hs', origin_ts: markerTs },
                    device_id: 'e2e',
                    updated_at: '2026-01-01T00:00:00Z',
                  },
                }
              : {},
        },
      },
    })
  })

  await page.goto(ROOM_URL)
  await expectRoomReady(page)
  const button = page.getByRole('button', { name: 'Unread threads, 1' })
  await expect(button).toBeVisible()
  await button.click()

  const panel = page.getByRole('dialog', { name: 'Unread threads' })
  await expect(panel).toBeVisible()
  await expect(panel.getByText('E2E Room')).toBeVisible()
  await expect(panel.getByText('New thread activity')).toBeVisible()
  const box = await panel.boundingBox()
  expect(box?.x).toBeGreaterThanOrEqual(0)
  expect((box?.x ?? 0) + (box?.width ?? 0)).toBeLessThanOrEqual(390)

  await panel.getByRole('button', { name: /New thread activity/ }).click()
  await expect(panel).toHaveCount(0)
  await expect(page).toHaveURL(/thread=%24seed-image/)
  const thread = page.getByRole('complementary', { name: 'Thread' })
  await expect(thread).toBeVisible()
  await expectPaneCenterUncovered(page, '.thread-panel')
})

test('narrow: sparse room messages remain visible when composing', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.route(/\/rooms\/[^/]+\/timeline(?:\?.*)?$/, (route) =>
    route.fulfill({
      json: {
        data: {
          events: [sparseEvent('$sparse-room', 'short room')],
          next_cursor: null,
        },
      },
    }),
  )

  await page.goto(ROOM_URL)
  await expectRoomReady(page)
  await page.getByRole('textbox', { name: /^Message/ }).focus()
  await page.evaluate(() => {
    document.documentElement.style.setProperty('--app-viewport-height', '520px')
  })
  await page.waitForTimeout(50)

  const geometry = await page.evaluate(() => {
    const timeline = document.querySelector<HTMLElement>('.timeline')!
    const row = document.querySelector<HTMLElement>('.event-row')!
    const composer = document.querySelector<HTMLElement>(
      '.room-stream > .composer',
    )!
    const timelineBox = timeline.getBoundingClientRect()
    const rowBox = row.getBoundingClientRect()
    return {
      rowTop: rowBox.top,
      rowBottom: rowBox.bottom,
      timelineTop: timelineBox.top,
      timelineBottom: timelineBox.bottom,
      rowToComposer: composer.getBoundingClientRect().top - rowBox.bottom,
    }
  })

  expect(geometry.rowTop).toBeGreaterThanOrEqual(
    geometry.timelineTop - LAYOUT_EDGE_TOLERANCE_PX,
  )
  expect(geometry.rowBottom).toBeLessThanOrEqual(
    geometry.timelineBottom + LAYOUT_EDGE_TOLERANCE_PX,
  )
  expect(geometry.rowToComposer).toBeLessThan(80)
})

test('narrow: sparse thread messages remain visible when composing', async ({
  page,
  request,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  // Read the root's *real* timestamp rather than recomputing it. Issue #272
  // anchored this reply to `Date.now() - SEED_IMAGE_ROOT_OFFSET_MS`, but that
  // is a second `Date.now()`, in a second process, at a second moment: the
  // mock seeds the root at its own boot, and this runs whenever the page asks
  // for the thread. The two are minutes apart in a cross-browser invocation
  // (webkit runs last, so its gap is the widest — which is why both webkit
  // projects, and only they, failed together), and when those minutes straddle
  // local midnight the root and the reply land on different calendar days and
  // `ThreadPanel` draws a day separator between them. That separator is
  // 23.05px tall, which is the whole of the 9.59px → 32.64px gap this test
  // then measures. One clock, one instant, no window.
  const rootTs = await seedImageRootTs(request)
  await page.route(/\/threads\/[^/]+\/timeline(?:\?.*)?$/, (route) =>
    route.fulfill({
      json: {
        data: {
          events: [
            sparseEvent('$sparse-thread', 'short thread', besideRoot(rootTs)),
          ],
          next_cursor: null,
        },
      },
    }),
  )

  await page.goto(`${ROOM_URL}?thread=%24seed-image%3Ahs`)
  await expect(
    page.getByRole('complementary', { name: 'Thread' }),
  ).toBeVisible()
  // The root arrives with the room timeline, separately from the thread page,
  // and `ThreadPanel` suppresses the separator while it is pending. Without
  // this wait the measurement below lands on whichever side of that race the
  // engine happened to be on — and passed, for years, mostly by measuring the
  // root-pending layout instead of the one it means to describe.
  await expect(page.locator('.thread-root-event')).toBeVisible()
  await expect(page.locator('.thread-list .event-row')).toBeVisible()

  const grouped = await page.evaluate(() => {
    const root = document.querySelector<HTMLElement>('.thread-root')!
    const row = document.querySelector<HTMLElement>('.thread-list .event-row')!
    return row.getBoundingClientRect().top - root.getBoundingClientRect().bottom
  })
  expect(grouped).toBeLessThan(24)

  await page.getByRole('textbox', { name: 'Reply in thread' }).focus()
  await page.evaluate(() => {
    document.documentElement.style.setProperty('--app-viewport-height', '520px')
  })
  await page.waitForTimeout(50)

  const geometry = await page.evaluate(() => {
    const timeline = document.querySelector<HTMLElement>('.thread-timeline')!
    const root = document.querySelector<HTMLElement>('.thread-root')!
    const row = document.querySelector<HTMLElement>('.thread-list .event-row')!
    const composer = document.querySelector<HTMLElement>(
      '.thread-panel > .composer',
    )!
    const timelineBox = timeline.getBoundingClientRect()
    const rootBox = root.getBoundingClientRect()
    const rowBox = row.getBoundingClientRect()
    return {
      rootTop: rootBox.top,
      rootBottom: rootBox.bottom,
      rowTop: rowBox.top,
      rowBottom: rowBox.bottom,
      timelineTop: timelineBox.top,
      timelineBottom: timelineBox.bottom,
      rootToRow: rowBox.top - rootBox.bottom,
      composerTop: composer.getBoundingClientRect().top,
    }
  })

  expect(geometry.rootTop).toBeGreaterThanOrEqual(0)
  expect(geometry.rootToRow).toBeLessThan(24)
  expect(geometry.rowTop).toBeGreaterThanOrEqual(
    geometry.timelineTop - LAYOUT_EDGE_TOLERANCE_PX,
  )
  expect(geometry.rowBottom).toBeLessThanOrEqual(
    geometry.timelineBottom + LAYOUT_EDGE_TOLERANCE_PX,
  )
  expect(geometry.composerTop).toBeGreaterThan(geometry.rowBottom)
})

// A regression guard: the topbar had no `flex-wrap`, and `.room-stream`'s
// min-width once pushed a phone-width document sideways.
for (const viewport of [320, 640, 880, 1024, 1400, 1920]) {
  test(`no horizontal overflow at ${viewport}px`, async ({ page }) => {
    await signIn(page)
    await page.setViewportSize({ width: viewport, height: 900 })
    await page.goto(ROOM_URL)
    await expectRoomReady(page)

    const overflow = await page.evaluate(() => {
      const el = document.documentElement
      return el.scrollWidth - el.clientWidth
    })
    expect(overflow).toBeLessThanOrEqual(0)
  })
}

/** The sender name and avatar boxes, to compare across an action-bar open. */
async function rowHeaderGeometry(row: Locator) {
  return row.evaluate((el) => {
    const sender = el.querySelector<HTMLElement>('.event-sender')!
    const avatar = el.querySelector<HTMLElement>('.user-avatar')!
    const senderBox = sender.getBoundingClientRect()
    const avatarBox = avatar.getBoundingClientRect()
    return {
      senderLeft: senderBox.left,
      senderTop: senderBox.top,
      avatarLeft: avatarBox.left,
      avatarTop: avatarBox.top,
    }
  })
}

/**
 * A finger tap, not Playwright's mouse `click()`. Chromium `click()` fires on
 * any element; iOS often will not synthesize `click` on a non-button `<li>`,
 * which is why a passing layout spec still failed on a real phone.
 */
async function tapMessageBody(body: Locator) {
  await body.evaluate((el) => {
    const init: PointerEventInit = {
      bubbles: true,
      cancelable: true,
      pointerId: 1,
      pointerType: 'touch',
      clientX: 1,
      clientY: 1,
    }
    el.dispatchEvent(new PointerEvent('pointerdown', init))
    el.dispatchEvent(new PointerEvent('pointerup', init))
  })
}

async function mobileActionGeometry(actions: Locator) {
  return actions.evaluate((el) => {
    const box = el.getBoundingClientRect()
    const buttons = [...el.querySelectorAll('button')]
    const icons = [...el.querySelectorAll('.event-action-icon')].filter(
      (icon) => getComputedStyle(icon).display !== 'none',
    )
    const visibleLabels = [
      ...el.querySelectorAll<HTMLElement>('.event-action-label'),
    ].filter((label) => label.getBoundingClientRect().width > 1)
    return {
      buttonCount: buttons.length,
      iconCount: icons.length,
      right: box.right,
      viewportWidth: window.innerWidth,
      visibleLabelCount: visibleLabels.length,
    }
  })
}

/**
 * The seeded thread root's real `origin_ts`, straight from the mock.
 *
 * `$seed-image:hs` is stamped at the mock server's boot and served only in the
 * room timeline (`/v1/events/:id` does not know it), so this is the only way to
 * anchor a fixture to the same instant the root actually carries.
 */
async function seedImageRootTs(
  request: import('@playwright/test').APIRequestContext,
): Promise<number> {
  const response = await request.get(
    `/v1/rooms/${encodeURIComponent(ROOM_ID)}/timeline`,
    { params: { account_id: ACCOUNT_ID } },
  )
  expect(response.ok()).toBe(true)
  const body = (await response.json()) as {
    data: { events: { event_id: string; origin_ts: number }[] }
  }
  const root = body.data.events.find(
    (event) => event.event_id === '$seed-image:hs',
  )
  expect(
    root,
    'the seeded thread root should be in the room timeline',
  ).toBeDefined()
  return root!.origin_ts
}

/**
 * A timestamp one second from `rootTs` that is guaranteed to share its local
 * calendar day, so no day separator can come between them. Normally one second
 * later; one second earlier in the single second per day where later would tip
 * over midnight.
 */
function besideRoot(rootTs: number): number {
  const later = rootTs + 1_000
  return new Date(later).getDate() === new Date(rootTs).getDate()
    ? later
    : rootTs - 1_000
}

function sparseEvent(eventId: string, body: string, originTs = Date.now()) {
  return {
    account_id: '@alice:hs',
    event_id: eventId,
    room_id: '!room:hs',
    sender: '@alice:hs',
    state_key: null,
    origin_ts: originTs,
    type: 'm.room.message',
    content: { msgtype: 'm.text', body },
    body,
    relates_to: null,
    redacted: false,
    redaction_event_id: null,
    sender_trust: null,
    edited: false,
    edit_count: 0,
    latest_edit_ts: null,
    reactions: null,
  }
}

/** A real 1x1 PNG — small, but genuinely decodable by a real engine. */
const PNG_1X1 = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==',
  'base64',
)

/**
 * The edit round trip in a real browser: a rename must reach the server and
 * come back through the room list, and the avatar picker must put real bytes
 * on the wire. jsdom can prove neither (ADR 0100).
 */
test('narrow: room settings save a rename and an avatar', async ({ page }) => {
  await signIn(page)
  await page.request.post('/__e2e/power-level?level=100')
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto(ROOM_URL)

  await page.getByRole('button', { name: 'Open room information' }).click()
  const panel = page.getByRole('complementary', { name: 'Room information' })
  await expect(panel).toBeVisible()

  const edit = panel.getByRole('button', { name: 'Edit' })
  await expect(edit).toBeEnabled()
  await edit.click()

  await panel.getByRole('textbox', { name: 'Name' }).fill('Renamed In Browser')
  await panel.getByRole('textbox', { name: 'Topic' }).fill('a browser topic')

  // A real file, through the real picker: this is the part only a browser can
  // exercise, and it is the path the avatar `upload_id` flow depends on.
  await panel.getByLabel('Change avatar…').setInputFiles({
    name: 'avatar.png',
    mimeType: 'image/png',
    buffer: Buffer.from(
      'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==',
      'base64',
    ),
  })

  await panel.getByRole('button', { name: 'Save' }).click()

  // Poll for all three: the avatar is written last (a staged upload, then the
  // claim that turns it into an mxc), so a poll waiting only on name/topic can
  // pass while the avatar is still in flight — which is exactly how this raced
  // on Firefox but not Chromium.
  await expect
    .poll(async () => {
      const body = await (await page.request.get('/__e2e/room-settings')).json()
      return {
        name: body.data.name,
        topic: body.data.topic,
        avatar: String(body.data.avatarUrl ?? '').startsWith('mxc://hs/'),
      }
    })
    .toEqual({
      name: 'Renamed In Browser',
      topic: 'a browser topic',
      avatar: true,
    })

  // The rename reaches the UI, not just the server: the panel has left edit
  // mode and its identity header shows the new name, which it can only have
  // got from the refreshed room list.
  await expect(panel.getByRole('button', { name: 'Edit' })).toBeVisible()
  await expect(panel.locator('.room-info-identity-name')).toHaveText(
    'Renamed In Browser',
  )

  // Restore the shared fixture: this mock server outlives the test, and the
  // browser projects run in sequence against it, so a room left renamed here
  // is a renamed room for the next engine's very first test.
  await page.request.post('/__e2e/power-level?level=100')
})

test('a low power level cautions but does not block editing', async ({
  page,
}) => {
  await signIn(page)
  await page.request.post('/__e2e/power-level?level=0')
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto(ROOM_URL)

  await page.getByRole('button', { name: 'Open room information' }).click()
  const panel = page.getByRole('complementary', { name: 'Room information' })
  await expect(panel).toContainText('appears as 0')
  await expect(panel).toContainText('homeserver decides')

  // Not blocked: this is exactly what a room-version-12 creator looks like
  // over this API — infinite power, but absent from `users` and so resolved
  // to `users_default`. Disabling here locked room owners out (#324).
  const edit = panel.getByRole('button', { name: 'Edit' })
  await expect(edit).toBeEnabled()
  await edit.click()
  await expect(panel.getByRole('textbox', { name: 'Name' })).toBeVisible()

  // Leave the fixture as the other specs expect to find it.
  await page.request.post('/__e2e/power-level?level=100')
})

/**
 * The byte-level check, in a real engine. `file.type` is derived from the
 * extension, so this file arrives as a perfectly valid `image/jpeg` and
 * clears every cheap check — Axon's server accepts these too (verified: a
 * 30-byte ASCII file staged fine as `image/jpeg`). Only actually decoding the
 * bytes catches it, and only a real browser can decode.
 */
test('a file named like an image but corrupt is refused, not uploaded', async ({
  page,
}) => {
  await signIn(page)
  await page.request.post('/__e2e/power-level?level=100')
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto(ROOM_URL)

  await page.getByRole('button', { name: 'Open room information' }).click()
  const panel = page.getByRole('complementary', { name: 'Room information' })
  const edit = panel.getByRole('button', { name: 'Edit' })
  await expect(edit).toBeEnabled()
  await edit.click()

  await panel.getByLabel(/Change avatar/).setInputFiles({
    name: 'holiday.jpg',
    mimeType: 'image/jpeg',
    buffer: Buffer.from('this is definitely not a jpeg'),
  })

  // Unscoped on purpose: the form's alert must be the only one in the panel,
  // so a section read the mock stops serving fails here in strict mode.
  const formAlert = panel.getByRole('alert')
  await expect(formAlert).toContainText('could not be read')
  await expect(formAlert).toContainText('holiday.jpg')

  // Nothing was staged, so Save has nothing to do and the room's avatar on
  // the server is untouched.
  await expect(panel.getByRole('button', { name: 'Save' })).toBeDisabled()
  const settings = await (await page.request.get('/__e2e/room-settings')).json()
  expect(settings.data.avatarUrl).toBeNull()
})

/**
 * Drag-and-drop in a real engine. jsdom's `DataTransfer` is hand-built in the
 * unit tests, so only this proves a genuine drop reaches the same validated
 * path the picker uses.
 */
test('an avatar can be dropped onto the room settings form', async ({
  page,
}) => {
  await signIn(page)
  await page.request.post('/__e2e/power-level?level=100')
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto(ROOM_URL)

  await page.getByRole('button', { name: 'Open room information' }).click()
  const panel = page.getByRole('complementary', { name: 'Room information' })
  const edit = panel.getByRole('button', { name: 'Edit' })
  await expect(edit).toBeEnabled()
  await edit.click()

  // Build a real DataTransfer in the page and drop it on the form.
  const dataTransfer = await page.evaluateHandle(() => {
    const data = new DataTransfer()
    const png = Uint8Array.from(
      atob(
        'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==',
      ),
      (c) => c.charCodeAt(0),
    )
    data.items.add(new File([png], 'dropped.png', { type: 'image/png' }))
    return data
  })
  await panel.locator('.room-settings-form').dispatchEvent('drop', {
    dataTransfer,
  })

  await expect(panel.getByRole('button', { name: 'Save' })).toBeEnabled()

  // The composer has its own drop target on `.room-stream`. The panel is a
  // sibling of that pane, not a child, so this drop must not also stage an
  // attachment to send into the room — which is what a page-wide drop target
  // would have done (ADR 0065's reason for scoping drops per pane).
  await expect(page.locator('.composer-attachment')).toHaveCount(0)

  await panel.getByRole('button', { name: 'Save' }).click()

  await expect
    .poll(async () => {
      const body = await (await page.request.get('/__e2e/room-settings')).json()
      return String(body.data.avatarUrl ?? '').startsWith('mxc://hs/')
    })
    .toBe(true)

  // Leave the shared mock fixture as the next test expects to find it: this
  // server process outlives the test, and the projects run in sequence.
  await page.request.post('/__e2e/power-level?level=100')
})

/**
 * Viewing the avatar full size, and replacing it from that view. The replace
 * hands the file to the edit form rather than writing it, so the user gets
 * the same preview-then-Save step either entry point gives them.
 */
test('the room avatar opens full size and can be replaced from there', async ({
  page,
}) => {
  await signIn(page)
  await page.request.post('/__e2e/power-level?level=100')
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto(ROOM_URL)

  // Give the room an avatar to view, through the UI's own path.
  await page.getByRole('button', { name: 'Open room information' }).click()
  const panel = page.getByRole('complementary', { name: 'Room information' })
  const edit = panel.getByRole('button', { name: 'Edit' })
  await expect(edit).toBeEnabled()
  await edit.click()
  await panel.getByLabel(/Change avatar/).setInputFiles({
    name: 'first.png',
    mimeType: 'image/png',
    buffer: PNG_1X1,
  })
  await panel.getByRole('button', { name: 'Save' }).click()
  await expect(edit).toBeVisible()

  // The identity avatar is now a control that opens the image full size.
  const view = panel.getByRole('button', {
    name: /View the .* avatar at full size/,
  })
  await expect(view).toBeVisible()
  await view.click()
  const viewer = page.getByRole('dialog', { name: /avatar/ })
  await expect(viewer).toBeVisible()
  await expect(viewer.locator('img')).toBeVisible()

  // Replacing from the viewer drops into the edit form with the new image
  // staged — nothing is written until Save.
  const before = await (await page.request.get('/__e2e/room-settings')).json()
  await viewer
    .getByTitle('Replace this avatar')
    .locator('input[type="file"]')
    .setInputFiles({
      name: 'second.png',
      mimeType: 'image/png',
      buffer: PNG_1X1,
    })

  await expect(viewer).toHaveCount(0)
  const save = panel.getByRole('button', { name: 'Save' })
  await expect(save).toBeEnabled()

  const midway = await (await page.request.get('/__e2e/room-settings')).json()
  expect(midway.data.avatarUrl).toBe(before.data.avatarUrl)

  await save.click()
  await expect
    .poll(async () => {
      const body = await (await page.request.get('/__e2e/room-settings')).json()
      return body.data.avatarUrl !== before.data.avatarUrl
    })
    .toBe(true)

  await page.request.post('/__e2e/power-level?level=100')
})
