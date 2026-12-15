import { expect, test, type Page } from '@playwright/test'
import { signIn } from './helpers'

/**
 * A touch tap on a room row in the single-pane layout must open the room and
 * nothing else. Chromium, Android's WebView included, dispatches a tap's
 * `click` after `touchend` and hit-tests it against the page as it is *then*.
 * When the row opened the room on `pointerup`, the room had replaced the list
 * by the time that click arrived, and it landed on whatever sat under the
 * finger: often a link preview card, which opened its URL. On the Android
 * emulator's Chrome, three taps in four on a room already loaded did that.
 *
 * Chromium only: that hit test is Chromium's, and Playwright's tap drives its
 * real gesture path.
 */

test.use({ viewport: { width: 360, height: 640 }, hasTouch: true })

test.skip(
  ({ browserName }) => browserName !== 'chromium',
  'the late hit test of a tap is Chromium behaviour',
)

test.beforeEach(async ({ request }) => {
  await request.post('/__e2e/bulk-rooms?count=20')
})

test.afterEach(async ({ request }) => {
  await request.post('/__e2e/bulk-rooms?count=0')
})

/** Every room's timeline: enough link preview cards to cover the screen. */
async function fillTimelinesWithPreviews(page: Page) {
  await page.route(/\/rooms\/[^/]+\/timeline(\?|$)/, (route) => {
    const match = /\/accounts\/([^/]+)\/rooms\/([^/]+)\/timeline/.exec(
      route.request().url(),
    )
    const accountId = decodeURIComponent(match?.[1] ?? '')
    const roomId = decodeURIComponent(match?.[2] ?? '')
    const events = Array.from({ length: 12 }, (_, i) => {
      const url = `https://example.test/article?n=${i}`
      return {
        account_id: accountId,
        room_id: roomId,
        event_id: `$preview-${i}`,
        sender: '@alice:hs',
        origin_ts: Date.now() - (12 - i) * 60_000,
        arrival_order: i + 1,
        type: 'm.room.message',
        state_key: null,
        body: url,
        content: {
          msgtype: 'm.text',
          body: url,
          'com.beeper.linkpreviews': [
            {
              matched_url: url,
              'og:title': `Article ${i}`,
              'og:site_name': 'Example',
              'og:description': 'A card tall enough to sit under a room row.',
            },
          ],
        },
        relates_to: null,
        redacted: false,
        edited: false,
        edit_count: 0,
        reactions: null,
      }
    })
    return route.fulfill({ json: { data: { events, next_cursor: null } } })
  })
}

test('a touch tap on a room row does not also tap the room it opens', async ({
  page,
}) => {
  await fillTimelinesWithPreviews(page)
  // Record, and stop, every click that reaches a preview card.
  await page.addInitScript(() => {
    const clicks: string[] = []
    Object.assign(window, { previewClicks: clicks })
    document.addEventListener(
      'click',
      (event) => {
        const card = (event.target as Element | null)?.closest?.(
          '.link-preview-card',
        )
        if (card) {
          clicks.push(card.getAttribute('href') ?? '')
          event.preventDefault()
        }
      },
      true,
    )
  })
  await signIn(page)
  await page.goto('/')

  const rows = page.locator('.room-list a.room-link')
  const cards = page.locator('.room-stream .link-preview-card')
  await expect(rows.first()).toBeVisible()

  // Find where a room puts a card. Every room's timeline is the same, so
  // open one, take the middle of a card fully on screen, and come back. Font
  // metrics move the cards between machines, so the point is measured, never
  // assumed: on a CI runner a fixed row landed between two cards.
  await rows.first().tap()
  await expect(cards.first()).toBeVisible()
  const point = await cards.evaluateAll((all) => {
    const onScreen = all
      .map((card) => card.getBoundingClientRect())
      .filter((box) => box.top >= 0 && box.bottom <= window.innerHeight)
    const box = onScreen.at(-1)
    return box === undefined
      ? null
      : { x: box.left + box.width / 2, y: box.top + box.height / 2 }
  })
  expect(point).not.toBeNull()
  const { x, y } = point!
  await page.goBack()

  // The row under that point, after the first: tapping it puts a card under
  // the finger once its room opens.
  await expect(rows.first()).toBeVisible()
  const index = await rows.evaluateAll(
    (links, py) =>
      links.findIndex((link) => {
        const box = link.getBoundingClientRect()
        return box.top <= py && py < box.bottom
      }),
    y,
  )
  expect(index).toBeGreaterThan(0)

  // The first tap opens the room cold; the rest find it loaded, so its cards
  // are on screen before the tap's click is dispatched, as on a phone.
  for (let attempt = 0; attempt < 4; attempt++) {
    if (attempt > 0) {
      await page.goBack()
      await expect(rows.nth(index)).toBeVisible()
    }
    await page.touchscreen.tap(x, y)
    await expect(cards.first()).toBeVisible()
    await expect(page).toHaveURL(/\/rooms\//)
  }
  // A deliberate fixed wait: the assertion below is that no click reaches a
  // card, and there is no event to wait for when nothing happens. A late click
  // lands within a frame or two of the tap; too short a wait could only let
  // the test pass wrongly, never make it flaky.
  await page.waitForTimeout(500)

  // The test only means something if a card sits where the row was.
  const cardUnderFinger = await page.evaluate(
    ([px, py]) =>
      document.elementFromPoint(px, py)?.closest('.link-preview-card') != null,
    [x, y],
  )
  expect(cardUnderFinger).toBe(true)
  expect(
    await page.evaluate(
      () => (window as unknown as { previewClicks: string[] }).previewClicks,
    ),
  ).toEqual([])
})
