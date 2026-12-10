import { expect, test, type Page } from '@playwright/test'
import { ACCOUNT_ID, ROOM_ID, ROOM_URL, signIn } from './helpers'

const message = (id: string, ts: number, body: string) => ({
  account_id: ACCOUNT_ID,
  event_id: id,
  room_id: ROOM_ID,
  sender: '@alice:hs',
  origin_ts: ts,
  type: 'm.room.message',
  body,
  content: { msgtype: 'm.text', body },
  redacted: false,
  edited: false,
  edit_count: 0,
  state_key: null,
  reactions: null,
  relates_to: null,
})

// Timeline API order is newest-first; the client reverses it for display.
const events = [
  message('$latest', 1_030, 'newest message'),
  ...Array.from({ length: 30 }, (_, index) =>
    message(
      `$m${29 - index}`,
      1_000 + 29 - index,
      `filler message ${29 - index}`,
    ),
  ),
]

async function openPhoneRoom(page: Page) {
  await signIn(page)
  // Single-pane width: the composer auto-grows with its draft here.
  await page.setViewportSize({ width: 390, height: 720 })
  await page.route('**/timeline*', (route) =>
    route.fulfill({ json: { data: { events, next_cursor: null } } }),
  )
  await page.goto(ROOM_URL)
  await expect(page.getByText('newest message')).toBeVisible()
}

/** Distance from the newest row's bottom edge to the timeline's, and the scroll gap. */
function newestRowGeometry(page: Page) {
  return page.evaluate(() => {
    const timeline = document.querySelector<HTMLElement>('.timeline')!
    const rows = timeline.querySelectorAll<HTMLElement>('li.event-row')
    const newest = rows[rows.length - 1]
    return {
      overflow: Math.round(
        newest.getBoundingClientRect().bottom -
          timeline.getBoundingClientRect().bottom,
      ),
      scrollGap: Math.round(
        timeline.scrollHeight - timeline.scrollTop - timeline.clientHeight,
      ),
    }
  })
}

test('a growing composer keeps the newest message in view on a phone', async ({
  page,
}) => {
  await openPhoneRoom(page)
  const timeline = page.locator('.timeline')
  await expect
    .poll(() => newestRowGeometry(page))
    .toMatchObject({
      scrollGap: 0,
    })

  const composer = page.getByRole('textbox', { name: 'Message E2E Room' })
  const startHeight = (await composer.boundingBox())!.height
  await composer.click()
  // Enter is a newline on a single-pane screen; type line by line so every
  // keystroke runs the composer's auto-grow, as a person typing would.
  for (const line of ['first line', 'second line', 'third line']) {
    await composer.press('Enter')
    await composer.pressSequentially(line)
  }

  // The composer really did grow — otherwise this would prove nothing.
  expect((await composer.boundingBox())!.height).toBeGreaterThan(
    startHeight + 40,
  )
  await expect(timeline).toBeVisible()
  await expect
    .poll(() => newestRowGeometry(page))
    .toMatchObject({
      scrollGap: 0,
    })
  expect((await newestRowGeometry(page)).overflow).toBeLessThanOrEqual(0)
})

test('a growing composer leaves a reader scrolled into history alone', async ({
  page,
}) => {
  await openPhoneRoom(page)
  const composer = page.getByRole('textbox', { name: 'Message E2E Room' })
  // Focusing the composer jumps to the live end on purpose (RoomPage's
  // `pinLiveTimelineAfterComposerFocus`), and for `KEYBOARD_PIN_MS` (600ms)
  // after it any timeline resize re-pins there too, so the soft keyboard's
  // show animation cannot bury the newest row. Scroll away only once both are
  // over: a reader who scrolls up and *then* types is the case under test.
  await composer.click()
  await expect
    .poll(() => newestRowGeometry(page))
    .toMatchObject({
      scrollGap: 0,
    })
  await page.waitForTimeout(800)
  const scrollTop = await page.evaluate(() => {
    const timeline = document.querySelector<HTMLElement>('.timeline')!
    timeline.scrollTop = timeline.scrollHeight / 3
    return timeline.scrollTop
  })
  // Let the scroll event land so the timeline knows the reader left the end.
  await expect
    .poll(() => newestRowGeometry(page).then((g) => g.scrollGap))
    .toBeGreaterThan(100)

  for (const line of ['first line', 'second line', 'third line']) {
    await composer.press('Enter')
    await composer.pressSequentially(line)
  }

  // Watch the position over several frames, not one read: a wrongful re-pin
  // goes through `scheduleResizePin`, which scrolls a frame *after* the resize,
  // so it can land after a read taken straight after the last keystroke. Once
  // it lands the reader is at the bottom and stays there, so a stretch of
  // unchanged frames covers it.
  const positions = await page.evaluate(async () => {
    const timeline = document.querySelector<HTMLElement>('.timeline')!
    const seen: number[] = []
    for (let frame = 0; frame < 10; frame++) {
      await new Promise((resolve) => requestAnimationFrame(resolve))
      seen.push(timeline.scrollTop)
    }
    return seen
  })
  expect(positions).toEqual(positions.map(() => scrollTop))
})
