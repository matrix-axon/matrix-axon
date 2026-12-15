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
/**
 * How long the room's timeline reads must stay quiet, with none in flight,
 * to count as settled. The only gap left is client-side: from one read
 * finishing to the next starting, which is a frame or two of layout.
 */
const QUIET_MS = 1500

function isBridgedRoomTimeline(request: Request): boolean {
  return decodeURIComponent(new URL(request.url()).pathname).endsWith(
    '/rooms/!long:hs/timeline',
  )
}

/**
 * Counts the bridged room's timeline reads, `at_ts` (forward-walk) reads
 * among them, and waits for them to settle. Settling is "nothing in flight
 * and nothing started or finished for `QUIET_MS`", not wall-clock quiet
 * alone, which a slow runner can satisfy while a read is still out.
 */
function watchReads(page: Page) {
  let reads = 0
  let jumps = 0
  let inFlight = 0
  let lastActivity = Date.now()
  const finished = (request: Request) => {
    if (isBridgedRoomTimeline(request)) {
      inFlight -= 1
      lastActivity = Date.now()
    }
  }
  page.on('request', (request) => {
    if (!isBridgedRoomTimeline(request)) return
    reads += 1
    inFlight += 1
    lastActivity = Date.now()
    if (new URL(request.url()).searchParams.has('at_ts')) jumps += 1
  })
  page.on('requestfinished', finished)
  page.on('requestfailed', finished)
  return {
    reads: () => reads,
    jumps: () => jumps,
    settled: () =>
      expect
        .poll(() => inFlight === 0 && Date.now() - lastActivity > QUIET_MS, {
          timeout: 15_000,
        })
        .toBe(true),
  }
}

/**
 * Three visits, each left to settle, fill the slice to the retained bound
 * with the tail on screen: the warm store keeps the slice and its cursor,
 * so each visit's chain picks up where the last one stopped.
 */
async function fillToBound(
  page: Page,
  settled: () => Promise<void>,
): Promise<void> {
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
  const { reads, settled } = watchReads(page)
  await openRoom(page)

  const timeline = page.locator('.timeline')
  // Six visits: before the fix every third one came up empty, its forward
  // walk stuck probing 12 h and 24 h above a trimmed tail.
  for (let visit = 0; visit < 6; visit += 1) {
    await page.locator(`a[href="${BRIDGED_ROOM_URL}"]`).click()
    await expect(timeline.getByText(NEWEST)).toBeVisible()
    // Let the automatic chains run out. A visible message proves only the
    // first paint; the trim came after it.
    await settled()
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
  expect(reads()).toBeGreaterThan(8)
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
  const { jumps, settled } = watchReads(page)
  await openRoom(page)
  const timeline = page.locator('.timeline')
  await fillToBound(page, settled)
  expect(jumps()).toBe(0)

  // Twelve pages take the slice from 600 events to the 1,200 ceiling, with
  // nothing trimmed and so nothing to walk back.
  const older = timeline.getByRole('button', { name: 'Load older messages' })
  for (let click = 0; click < 12; click += 1) {
    await older.click()
    await expect(older).toBeEnabled()
  }
  await settled()
  await expect(timeline.getByText(NEWEST)).toBeVisible()
  expect(jumps()).toBe(0)

  for (let click = 0; click < 2; click += 1) {
    await older.click()
    await settled()
    await expect(timeline.getByText(NEWEST)).toBeVisible()
    await expect(
      timeline.getByRole('button', { name: 'Load newer messages' }),
    ).toHaveCount(0)
  }
  // The trims happened, and the walk is what undid them.
  expect(jumps()).toBeGreaterThan(0)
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
  const { jumps, settled } = watchReads(page)
  await openRoom(page)
  await page.setViewportSize({ width: 1400, height: 420 })
  const timeline = page.locator('.timeline')
  await fillToBound(page, settled)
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
  expect(jumps()).toBe(0)
})
