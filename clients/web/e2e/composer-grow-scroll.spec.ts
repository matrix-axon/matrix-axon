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

async function openRoom(page: Page, width: number) {
  await signIn(page)
  await page.setViewportSize({ width, height: 720 })
  await page.route('**/timeline*', (route) =>
    route.fulfill({ json: { data: { events, next_cursor: null } } }),
  )
  await page.goto(ROOM_URL)
  await expect(page.getByText('newest message')).toBeVisible()
}

// Single-pane: a narrower cap, no resize grip, and Enter is a newline.
const openPhoneRoom = (page: Page) => openRoom(page, 390)
const openWideRoom = (page: Page) => openRoom(page, 1280)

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

const composerOf = (page: Page) =>
  page.getByRole('textbox', { name: 'Message E2E Room' })
const heightOf = async (page: Page) =>
  (await composerOf(page).boundingBox())!.height

test('a wide composer grows to its cap and shrinks back once sent', async ({
  page,
}) => {
  await openWideRoom(page)
  const composer = composerOf(page)
  const startHeight = await heightOf(page)

  await composer.click()
  for (let line = 1; line <= 4; line++) {
    await composer.pressSequentially(`line ${line}`)
    await composer.press('Shift+Enter')
  }
  expect(await heightOf(page)).toBeGreaterThan(startHeight + 40)
  // Everything fits, so there is nothing for a scrollbar to do.
  await expect(composer).toHaveCSS('overflow-y', 'hidden')
  await expect
    .poll(() => newestRowGeometry(page))
    .toMatchObject({ scrollGap: 0 })

  await composer.fill('many lines\n'.repeat(40))
  // Ten lines, which is under 40% of this window's height.
  const lineHeight = await composer.evaluate((el) =>
    parseFloat(getComputedStyle(el).lineHeight),
  )
  const capped = await heightOf(page)
  expect(capped).toBeGreaterThan(lineHeight * 10)
  expect(capped).toBeLessThan(lineHeight * 11)
  await expect(composer).toHaveCSS('overflow-y', 'auto')

  await composer.press('Enter')
  await expect(composer).toHaveValue('')
  await expect.poll(() => heightOf(page)).toBe(startHeight)
})

test('a wide composer returns to the height set with the grip once sent', async ({
  page,
}) => {
  await openWideRoom(page)
  const composer = composerOf(page)
  const grip = page.getByRole('button', { name: 'Resize message input' })
  const startHeight = await heightOf(page)

  const box = (await grip.boundingBox())!
  const x = box.x + box.width / 2
  const y = box.y + box.height / 2
  await page.mouse.move(x, y)
  await page.mouse.down()
  await page.mouse.move(x, y - 60, { steps: 5 })
  await page.mouse.up()
  const manual = await heightOf(page)
  expect(manual).toBeGreaterThan(startHeight + 40)

  await composer.fill('many lines\n'.repeat(8))
  expect(await heightOf(page)).toBeGreaterThan(manual + 40)

  await composer.press('Enter')
  await expect(composer).toHaveValue('')
  await expect.poll(() => heightOf(page)).toBe(manual)
})

test('a wide composer measures again when only its width changes', async ({
  page,
}) => {
  const errors: string[] = []
  page.on('pageerror', (error) => errors.push(error.message))
  page.on('console', (entry) => {
    if (entry.type() === 'error') errors.push(entry.text())
  })
  await openWideRoom(page)
  const composer = composerOf(page)
  await composer.fill(
    'a sentence that wraps once the field is narrow. '.repeat(3),
  )
  const wideHeight = await heightOf(page)

  // As a side panel does: the field narrows with no window resize.
  await page.evaluate(() => {
    document.querySelector<HTMLElement>('.composer')!.style.width = '360px'
  })

  await expect.poll(() => heightOf(page)).toBeGreaterThan(wideHeight + 20)
  expect(errors.filter((text) => text.includes('ResizeObserver'))).toEqual([])
})
