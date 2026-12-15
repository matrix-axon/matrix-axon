import { expect, test, type Page, type Request } from '@playwright/test'
import { ACCOUNT_ID, openRoom, ROOM_URL } from './helpers'

/**
 * A bridged room whose recent history is almost all hidden state (a bridge
 * bot renaming the room hundreds of times) must keep its messages on screen
 * however often it is re-entered.
 *
 * The newest page holds the only messages, and every page behind it is
 * hidden. Those pages add no height, so the top sentinel stays in its
 * prefetch band and the automatic scroll-back chain keeps paging. The warm
 * store keeps the slice and its cursor between visits, so each re-entry's
 * chain picks up where the last stopped. Once the slice passed the retained
 * bound, the trim dropped its newest rows: every message, leaving an empty
 * room behind "Load older messages". Seen in production on a corten SMS
 * bridge DM: messages on one open, an empty room on the next (#1491).
 *
 * jsdom has no IntersectionObserver, so only a browser runs the chain.
 */

const BRIDGED_ROOM_URL = `/${ACCOUNT_ID}/rooms/${encodeURIComponent('!long:hs')}`
const NEWEST = 'Bridged message 9'
const OLDEST = 'Bridged message 0'
/** How long the room's timeline reads must stay quiet to count as settled. */
const QUIET_MS = 1000

function isBridgedRoomTimeline(request: Request): boolean {
  return decodeURIComponent(new URL(request.url()).pathname).endsWith(
    '/rooms/!long:hs/timeline',
  )
}

async function setBridgeNoise(page: Page, enabled: boolean): Promise<void> {
  const response = await page.request.post(
    `/__e2e/bridge-noise?enabled=${enabled}`,
  )
  expect(response.ok()).toBe(true)
}

// The mock is one process shared by every spec, so the history swap must not
// outlive this file. Reset before each test too, so a failed after-hook
// cannot leak it into the next one.
test.beforeEach(async ({ page }) => {
  await setBridgeNoise(page, false)
})
test.afterEach(async ({ page }) => {
  await setBridgeNoise(page, false)
})

test('re-entering a room of mostly hidden history keeps its messages', async ({
  page,
}) => {
  await setBridgeNoise(page, true)
  let reads = 0
  let lastReadAt = Date.now()
  page.on('request', (request) => {
    if (isBridgedRoomTimeline(request)) {
      reads += 1
      lastReadAt = Date.now()
    }
  })
  await openRoom(page)

  const timeline = page.locator('.timeline')
  // Six visits: before the fix every third one came up empty, its forward
  // walk stuck probing 12 h and 24 h above a trimmed tail.
  for (let visit = 0; visit < 6; visit += 1) {
    await page.locator(`a[href="${BRIDGED_ROOM_URL}"]`).click()
    await expect(timeline.getByText(NEWEST)).toBeVisible()
    // Let the automatic chains run out. A visible message proves only the
    // first paint; the trim came after it.
    await expect
      .poll(() => Date.now() - lastReadAt, { timeout: 10_000 })
      .toBeGreaterThan(QUIET_MS)
    await expect(timeline.getByText(NEWEST)).toBeVisible()
    await expect(timeline.getByText(OLDEST)).toBeVisible()
    // Still at the live end: nothing was trimmed off it.
    await expect(
      timeline.getByRole('button', { name: 'Load newer messages' }),
    ).toHaveCount(0)

    await page.locator(`a[href="${ROOM_URL}"]`).click()
    await expect(page.locator('.media-figure').first()).toBeVisible()
  }
  // The chain really did page through the hidden history; without that the
  // visits above would pass against a room too short to trim.
  expect(reads).toBeGreaterThan(8)
})

test('"Load older" at the cap grows the slice, then walks back past it', async ({
  page,
}) => {
  // The button is an explicit request, so it pages past the bound. With the
  // messages on screen, it grows the slice rather than trim them, up to
  // twice the bound; trimming them left "Loading…" at the bottom while the
  // forward walk fetched them back. Past that ceiling the trim applies, and
  // the walk must bring the messages back. The first trimming click cuts
  // only into the last rename burst, which any walk crosses. The second cuts
  // into the bursts themselves, leaving a day of quiet under a full page of
  // renames: the shape where the old walk alternated a 12 h and a 24 h probe
  // until its budget ran out, and left "Load newer messages" on an empty
  // room.
  test.setTimeout(90_000)
  await setBridgeNoise(page, true)
  let jumps = 0
  let lastReadAt = Date.now()
  page.on('request', (request) => {
    if (isBridgedRoomTimeline(request)) {
      lastReadAt = Date.now()
      if (new URL(request.url()).searchParams.has('at_ts')) jumps += 1
    }
  })
  const settled = () =>
    expect
      .poll(() => Date.now() - lastReadAt, { timeout: 15_000 })
      .toBeGreaterThan(QUIET_MS)
  await openRoom(page)
  const timeline = page.locator('.timeline')

  // Three visits fill the slice to the bound with the tail on screen.
  for (let visit = 0; visit < 3; visit += 1) {
    await page.locator(`a[href="${BRIDGED_ROOM_URL}"]`).click()
    await expect(timeline.getByText(NEWEST)).toBeVisible()
    await settled()
    if (visit < 2) {
      await page.locator(`a[href="${ROOM_URL}"]`).click()
      await expect(page.locator('.media-figure').first()).toBeVisible()
    }
  }
  expect(jumps).toBe(0)

  // Twelve pages take the slice from 600 events to the 1,200 ceiling, with
  // nothing trimmed and so nothing to walk back.
  const older = timeline.getByRole('button', { name: 'Load older messages' })
  for (let click = 0; click < 12; click += 1) {
    await older.click()
    await expect(older).toBeEnabled()
  }
  await settled()
  await expect(timeline.getByText(NEWEST)).toBeVisible()
  expect(jumps).toBe(0)

  for (let click = 0; click < 2; click += 1) {
    await older.click()
    await settled()
    await expect(timeline.getByText(NEWEST)).toBeVisible()
    await expect(
      timeline.getByRole('button', { name: 'Load newer messages' }),
    ).toHaveCount(0)
  }
  // The trims happened, and the walk is what undid them.
  expect(jumps).toBeGreaterThan(0)
})

test('scrolling up a little at the cap leaves the messages alone', async ({
  page,
}) => {
  // The tail is all this room has to draw, so a reader a few lines above the
  // bottom still sees every message. That reader is not "at the tail" by
  // scroll position, and the chain used to page past the bound there and
  // trim the messages off the screen. The forward walk then fetched them
  // back, and on a phone the two chains fought over every scroll. A short
  // window, set after `openRoom` sets its own, makes the ten messages
  // overflow, so there is room to scroll.
  await setBridgeNoise(page, true)
  let jumps = 0
  let lastReadAt = Date.now()
  page.on('request', (request) => {
    if (isBridgedRoomTimeline(request)) {
      lastReadAt = Date.now()
      if (new URL(request.url()).searchParams.has('at_ts')) jumps += 1
    }
  })
  const settled = () =>
    expect
      .poll(() => Date.now() - lastReadAt, { timeout: 15_000 })
      .toBeGreaterThan(QUIET_MS)
  await openRoom(page)
  await page.setViewportSize({ width: 1400, height: 420 })
  const timeline = page.locator('.timeline')

  for (let visit = 0; visit < 3; visit += 1) {
    await page.locator(`a[href="${BRIDGED_ROOM_URL}"]`).click()
    await expect(timeline.getByText(NEWEST)).toBeVisible()
    await settled()
    if (visit < 2) {
      await page.locator(`a[href="${ROOM_URL}"]`).click()
      await expect(page.locator('.media-figure').first()).toBeVisible()
    }
  }
  expect(
    await timeline.evaluate((el) => el.scrollHeight - el.clientHeight),
  ).toBeGreaterThan(60)

  for (let step = 0; step < 3; step += 1) {
    await timeline.evaluate((el) => {
      el.scrollTop -= 20
    })
    await settled()
    // Still in the slice, with the messages around it on screen.
    await expect(timeline.getByText(NEWEST)).toBeAttached()
    await expect(timeline.getByText('Bridged message 6')).toBeInViewport()
    await expect(
      timeline.getByRole('button', { name: 'Load newer messages' }),
    ).toHaveCount(0)
  }
  // Nothing was trimmed, so there was nothing to walk back to.
  expect(jumps).toBe(0)
})
