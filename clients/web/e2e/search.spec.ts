import {
  expect,
  request as apiRequest,
  test,
  type Page,
} from '@playwright/test'
import {
  ACCOUNT_ID,
  ROOM_ID,
  expectSendsSettled,
  openRoom,
  ROOM_URL,
  shortcutForProject,
} from './helpers'

/**
 * Message search (ADR 0066, M-W10). A real browser earns its keep here: the
 * `/` chord and its modifier twin ride real focus, the overlay's open state
 * is a history entry the Back button must pop, IntersectionObserver — absent
 * from jsdom by design — drives the auto-paging, and the hit link lands on
 * the room's jump-and-reveal path end to end.
 *
 * Bodies carry a per-run nonce: one mock backend serves every project in a
 * Playwright invocation, so repeated bodies would make search hits from one
 * project indistinguishable from another project's fixture traffic.
 */
test.describe.configure({ mode: 'serial' })

/**
 * Start from the seeded fixture rather than from whatever ran before.
 *
 * The nonce above keeps *hit counts* honest across reruns, but the forward-
 * paging test asserts on how much history sits between its hit and the present,
 * and that is not nonce-scoped: one mock process serves every project, so each
 * engine in a cross-browser run inherits the previous engine's sends and has
 * further to page. That is why that test passes alone and fails as the second
 * project. Dropping test-sent traffic once, up front, makes the fixture the
 * same for whichever engine is running.
 */
test.beforeAll(async () => {
  const context = await apiRequest.newContext({
    baseURL: test.info().project.use.baseURL,
  })
  expect((await context.post('/__e2e/reset-timeline')).ok()).toBe(true)
  await context.dispose()
})

const NONCE = `n${Date.now()}`

const dialog = (page: Page) =>
  page.getByRole('dialog', { name: 'Search messages' })

test('open with /, search, jump to the hit, and Back reopens the search', async ({
  page,
}) => {
  await openRoom(page)
  // Something to find, put there the way anything gets there: a send.
  const composer = page.getByRole('textbox', { name: /^Message/ })
  await composer.fill(`the deploy failed on main ${NONCE}`)
  await composer.press('Enter')
  // Let the echo reconcile before the next send: a fill racing the
  // confirmation re-render can lose the keystrokes.
  await expectSendsSettled(page)
  await composer.fill('unrelated chatter')
  await composer.press('Enter')
  await expect(page.locator('[data-event-id]').last()).toContainText(
    'unrelated chatter',
  )
  await expectSendsSettled(page)

  // `/` never fires from the composer (it must type a slash); park focus on
  // the page first.
  await page.locator('.timeline').click({ position: { x: 20, y: 20 } })
  await page.keyboard.press('/')
  await expect(dialog(page)).toBeVisible()
  await expect(page).toHaveURL(/\?search=/)

  await page.getByLabel('Search query').fill(`deploy failed ${NONCE}`)
  await page.keyboard.press('Enter')

  const hit = page.locator('a.search-hit')
  await expect(hit).toHaveCount(1)
  await expect(hit.locator('mark').first()).toHaveText('deploy')
  await expect(dialog(page)).toContainText('1 result')

  // The URL carries the canonical token string: shareable, restorable.
  const url = decodeURIComponent(page.url()).replaceAll('+', ' ')
  expect(url).toContain('room:!room:hs')
  expect(url).toContain(`deploy failed ${NONCE}`)

  // Click the hit: overlay closes, the room reveals and highlights the event.
  await hit.click()
  await expect(dialog(page)).toHaveCount(0)
  await expect(page).toHaveURL(/\?event=/)
  await expect(page.locator('.event-row.highlighted')).toContainText(
    'the deploy failed on main',
  )

  // The topbar button restores the cached query and hits, rather than opening
  // an empty search overlay.
  await page.getByRole('button', { name: 'Search messages' }).click()
  await expect(dialog(page)).toBeVisible()
  await expect(page.locator('a.search-hit')).toHaveCount(1)

  // First Back closes the restored overlay; the next one pops to the original
  // search URL, which also restores its results.
  await page.goBack()
  await expect(dialog(page)).toHaveCount(0)
  await page.goBack()
  await expect(dialog(page)).toBeVisible()
  await expect(page.locator('a.search-hit')).toHaveCount(1)
})

/**
 * Typing the instant the box appears must stick. The overlay resets its text
 * box whenever the URL's tokens change, and effects flush *after* paint — so
 * the mount run of that reset, harmless by intent, once landed on a box the
 * user could already see and wiped the first thing typed into it. The submit
 * that followed carried no text, and a room-scoped search with no text
 * answers with the whole room (the CI flake behind this test: 9 hits, not 1).
 *
 * Driven in-page rather than through `fill`, so the keystroke lands in the
 * same task as the box's first paint: that is the widest the window ever
 * gets, and it makes a race deterministic instead of load-dependent.
 */
test('a query typed the instant the box paints survives', async ({ page }) => {
  await openRoom(page)
  const typed = await page.evaluate(async () => {
    document.dispatchEvent(
      new KeyboardEvent('keydown', { key: '/', bubbles: true }),
    )
    let box: HTMLInputElement | null = null
    // Preact renders on a microtask; drain them until the box exists.
    for (let i = 0; i < 2000 && box === null; i += 1) {
      box = document.querySelector<HTMLInputElement>('input.search-input')
      await Promise.resolve()
    }
    if (box === null) {
      return null
    }
    // What a keystroke leaves behind: a value the framework hears about.
    Object.getOwnPropertyDescriptor(
      HTMLInputElement.prototype,
      'value',
    )?.set?.call(box, 'typed at first paint')
    box.dispatchEvent(new Event('input', { bubbles: true }))
    return box.value
  })
  expect(typed).toBe('typed at first paint')
  await expect(page.getByLabel('Search query')).toHaveValue(
    'typed at first paint',
  )
})

test('the modifier search shortcut opens search from the composer; Escape closes it', async ({
  page,
}, testInfo) => {
  await openRoom(page)
  const composer = page.getByRole('textbox', { name: /^Message/ })
  await composer.focus()
  await page.keyboard.press(
    shortcutForProject(testInfo.project.name, 'Control+Shift+F', 'Meta+G'),
  )
  await expect(dialog(page)).toBeVisible()

  // Visible ≠ listening: Preact binds the overlay's Escape after paint, so
  // an immediate keypress can slip under it. Retrying the press is the same
  // second tap a human would give it.
  await expect(async () => {
    await page.keyboard.press('Escape')
    expect(await dialog(page).count()).toBe(0)
  }).toPass()
  expect(new URL(page.url()).search).toBe('')
})

test('/search composer command opens prefilled and scoped to the room', async ({
  page,
}) => {
  await openRoom(page)
  const composer = page.getByRole('textbox', { name: /^Message/ })
  await composer.fill(`/search deploy ${NONCE}`)
  await composer.press('Enter')

  await expect(dialog(page)).toBeVisible()
  // Scope defaulted to the invoking room: the scope select shows it.
  await expect(dialog(page).locator('.search-scope select')).toHaveValue(
    'current',
  )
  await expect(page.locator('a.search-hit')).toHaveCount(1)
})

test('scroll auto-pages via the IntersectionObserver sentinel', async ({
  page,
}) => {
  await openRoom(page)
  // 60 sends would be slow through the UI; hit the API like the app does.
  await page.evaluate(async (nonce) => {
    for (let i = 0; i < 60; i += 1) {
      await fetch(
        '/v1/accounts/11111111-1111-4111-8111-111111111111/rooms/%21room%3Ahs/send',
        {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ body: `pageme${nonce} number ${i}` }),
        },
      )
    }
  }, NONCE)

  await page.goto(`${ROOM_URL}?search=${encodeURIComponent(`pageme${NONCE}`)}`)
  await expect(dialog(page)).toContainText('60 results')
  // One page loaded (50), sentinel below; scrolling it into view fetches the
  // rest without a click.
  await expect(page.locator('a.search-hit')).toHaveCount(50)
  await page.locator('.search-load-more').scrollIntoViewIfNeeded()
  await expect(page.locator('a.search-hit')).toHaveCount(60)
  await expect(page.locator('.search-load-more')).toHaveCount(0)
})

test('a jumped timeline pages forward back to the present', async ({
  page,
}) => {
  // Depends on the fixtures the earlier tests planted: the nonce'd deploy
  // message with newer traffic (chatter, pageme sends) above it.
  await openRoom(page)
  await page.goto(
    `${ROOM_URL}?search=${encodeURIComponent(`deploy failed ${NONCE}`)}`,
  )
  // A *cold* deep link (the shared-URL case): the jump owns the initial
  // load, so the slice is parked at the hit instead of the live tail. An
  // in-room click with the event already loaded never needs to page.
  const href = await page.locator('a.search-hit').getAttribute('href')
  await page.goto(href!)
  await expect(page.locator('.event-row.highlighted')).toBeVisible()

  // The slice is parked at the hit and pages forward from there — via the
  // IntersectionObserver sentinel (which can fire the moment the reveal
  // scroll puts it in view) plus scrolling below. The affordance is transient
  // by design, so assert the end state rather than racing the observer for a
  // glimpse of the button.
  //
  // Scroll the *scroller*, never the button. `scrollIntoViewIfNeeded()` on a
  // locator that has just stopped matching does not fail fast: it waits for
  // the element to come back, with no timeout of its own, so it outlives the
  // retry it was meant to be part of and spends the whole test budget. The
  // button is gone the instant the last forward page lands, which makes a
  // `count()` that sees it and a scroll a moment later a check-then-act
  // across exactly the window where it disappears. A trace of the failure has
  // the count returning 1 at 1.44s and the scroll then hanging to the 30s
  // timeout, over a page that had finished paging and retired the button.
  // The scroller is always there and reveals the sentinel just as well.
  //
  // Matched structurally rather than by name: the button relabels itself
  // "Loading…" while a page is in flight, so a name-based locator reads zero
  // mid-flight and would let this pass before the paging it is waiting for
  // has actually finished.
  const scroller = page.locator('.timeline')
  const loadNewer = page.locator('.timeline-list-shell ~ button.timeline-edge')
  await expect(async () => {
    await scroller.evaluate((element) => {
      element.scrollTop = element.scrollHeight
    })
    expect(await loadNewer.count()).toBe(0)
  }).toPass()
  await expect(
    page.locator('[data-event-id]', { hasText: `pageme${NONCE} number 59` }),
  ).toBeAttached()
})

test('a search-disabled server renders the unavailable state', async ({
  page,
  request,
}) => {
  await request.post('/__e2e/search-503?disabled=true')
  try {
    await openRoom(page)
    await page.goto(`${ROOM_URL}?search=${encodeURIComponent('anything')}`)
    await expect(dialog(page)).toContainText(
      'Search is not enabled on this server.',
    )
  } finally {
    await request.post('/__e2e/search-503?disabled=false')
  }
})

test('date sorting requests the globally newest match on a fresh first page', async ({
  page,
}) => {
  const requests: URLSearchParams[] = []
  const hits = Array.from({ length: 61 }, (_, i) => ({
    score: i === 60 ? 0.01 : 10,
    event: {
      account_id: ACCOUNT_ID,
      room_id: ROOM_ID,
      event_id: `$date-sort-${i}`,
      sender: '@alice:hs',
      origin_ts: 1_700_000_000_000 + i * 1000,
      arrival_order: i,
      type: 'm.room.message',
      body: i === 60 ? 'needle newest low relevance' : `needle older ${i}`,
      redacted: false,
      edited: false,
      edit_count: 0,
    },
  }))
  await page.route('**/v1/search?**', async (route) => {
    const params = new URL(route.request().url()).searchParams
    requests.push(params)
    const sort = params.get('sort')
    const ordered = sort === 'newest' ? [...hits].reverse() : hits
    const offset = Number(params.get('cursor') ?? 0)
    const limit = Number(params.get('limit') ?? 50)
    await route.fulfill({
      json: {
        data: {
          results: ordered.slice(offset, offset + limit),
          total: hits.length,
          next_cursor:
            offset + limit < hits.length ? String(offset + limit) : null,
        },
      },
    })
  })
  await openRoom(page)
  await page.getByRole('button', { name: 'Search messages' }).click()
  await page.getByLabel('Search query').fill('needle')
  await page.getByLabel('Search query').press('Enter')
  await expect(page.locator('a.search-hit').first()).toContainText(
    'needle older 0',
  )
  await dialog(page)
    .getByRole('combobox', { name: 'sort' })
    .selectOption('newest')
  await expect(page.locator('a.search-hit').first()).toContainText(
    'needle newest low relevance',
  )
  const newest = requests.find((params) => params.get('sort') === 'newest')
  expect(newest, 'newest sort must send a fresh search request').toBeDefined()
  if (!newest) throw new Error('newest search request was not sent')
  expect(newest.has('cursor')).toBe(false)
  await expect(dialog(page)).not.toContainText('sorted among loaded results')
  await dialog(page)
    .getByRole('combobox', { name: 'sort' })
    .selectOption('oldest')
  await expect(page.locator('a.search-hit').first()).toContainText(
    'needle older 0',
  )
  const oldest = requests.find((params) => params.get('sort') === 'oldest')
  expect(oldest, 'oldest sort must send a fresh search request').toBeDefined()
  if (!oldest) throw new Error('oldest search request was not sent')
  expect(oldest.has('cursor')).toBe(false)
})

test('search results and controls fit at phone and tablet widths', async ({
  page,
}) => {
  const viewport = page.viewportSize()!
  const results = Array.from({ length: 24 }, (_, index) => ({
    score: 1,
    event: {
      account_id: ACCOUNT_ID,
      room_id: ROOM_ID,
      event_id: `$layout-${index}`,
      sender: '@ReleaseEngineeringCoordinator:hs',
      origin_ts: 1_700_000_000_000,
      type: 'm.room.message',
      body: `needle ${'longunbrokenword'.repeat(10)}`,
      redacted: false,
    },
  }))
  await page.route('**/v1/search?**', (route) =>
    route.fulfill({
      json: { data: { results, total: results.length, next_cursor: null } },
    }),
  )
  await openRoom(page)
  await page.getByRole('button', { name: 'Search messages' }).click()
  const search = dialog(page)
  const query = search.getByRole('searchbox', { name: 'Search query' })
  const submit = search.getByRole('button', { name: 'Search' })
  const close = search.getByRole('button', { name: 'Close' })
  await expect(query).toBeFocused()
  await query.fill('needle')
  await submit.click()
  await expect(search.getByRole('listitem')).toHaveCount(results.length)

  const panel = search.locator('.search-panel')
  const firstHit = search.locator('.search-hit').first()
  for (const width of new Set([820, Math.min(viewport.width, 390), 320])) {
    await page.setViewportSize({ ...viewport, width })
    const scroll = await panel.evaluate((element) => {
      element.scrollTo(10_000, 10_000)
      const { clientWidth, scrollWidth, scrollLeft, scrollTop } = element
      element.scrollTo(0, 0)
      return { clientWidth, scrollWidth, scrollLeft, scrollTop }
    })
    expect
      .soft(scroll.scrollWidth, `content width at ${width}px`)
      .toBe(scroll.clientWidth)
    expect.soft(scroll.scrollLeft, `horizontal scroll at ${width}px`).toBe(0)
    expect(scroll.scrollTop).toBeGreaterThan(0)

    const room = (await firstHit.locator('.search-hit-room').boundingBox())!
    const time = (await firstHit.locator('time').boundingBox())!
    if (width === 820) {
      expect.soft(Math.abs(time.y - room.y)).toBeLessThan(2)
    } else {
      expect.soft(time.y).toBeGreaterThanOrEqual(room.y + room.height - 1)
    }

    const field = (await query.boundingBox())!
    const searchButton = (await submit.boundingBox())!
    const closeButton = (await close.boundingBox())!
    expect.soft(searchButton.y + searchButton.height).toBeLessThan(field.y)
    expect.soft(closeButton.y + closeButton.height).toBeLessThan(field.y)
    expect
      .soft(closeButton.x + closeButton.width)
      .toBeCloseTo(field.x + field.width, 0)
  }

  await close.click()
  await expect(search).toHaveCount(0)
})

test('show context can be toggled before or after a search', async ({
  page,
}) => {
  await openRoom(page)
  const event = (id: string, body: string) => ({
    account_id: ACCOUNT_ID,
    room_id: ROOM_ID,
    event_id: `$${id}`,
    sender: '@alice:hs',
    origin_ts: 1_700_000_000_000,
    type: 'm.room.message',
    body,
    redacted: false,
  })
  const hit = event('context-hit', 'needle match')
  const older = [
    event('same-time-next', 'First newer message'),
    hit,
    event('previous', 'Most recent older message'),
    { ...event('state', 'State event'), type: 'm.room.name', state_key: '' },
    event(
      'earlier',
      `Second older message ${'longword'.repeat(30)}\nEnd of the older message.`,
    ),
    event('too-old', 'Outside the older window'),
  ]
  const newer = [
    event('too-new', 'Outside the newer window'),
    event('later', 'Second newer message'),
    older[0],
  ]
  let searches = 0
  let contextReads = 0
  await page.route('**/v1/search?**', (route) => {
    searches += 1
    return route.fulfill({
      json: { data: { results: [{ score: 1, event: hit }], total: 1 } },
    })
  })
  await page.route('**/rooms/*/timeline?**', (route) => {
    const query = new URL(route.request().url()).searchParams
    const after = query.get('after_event_id')
    const at = query.get('at_ts')
    if (at === null && after === null) return route.fallback()
    contextReads += 1
    expect(query.get('display_order')).toBe('true')
    expect(after ?? at).toBe(
      after === null ? String(hit.origin_ts) : hit.event_id,
    )
    return route.fulfill({
      json: { data: { events: after === null ? older : newer } },
    })
  })

  await page.getByRole('button', { name: 'Search messages' }).click()
  const search = dialog(page)
  const toggle = search.getByRole('checkbox', { name: 'Show context' })
  await expect(toggle).not.toBeChecked()
  await toggle.check()
  expect(contextReads).toBe(0)
  const field = search.getByRole('searchbox')
  await field.fill('needle')
  await field.press('Enter')

  const before = search.getByRole('list', { name: 'Messages before the match' })
  const after = search.getByRole('list', { name: 'Messages after the match' })
  const match = search.getByRole('link', { name: /needle match/ })
  await expect(before.getByRole('listitem')).toHaveText([
    /Second older message.*End of the older message\./s,
    /Most recent older message/,
  ])
  await expect(after.getByRole('listitem')).toHaveText([
    /First newer message/,
    /Second newer message/,
  ])
  const beforeBox = (await before.boundingBox())!
  const matchBox = (await match.boundingBox())!
  const afterBox = (await after.boundingBox())!
  expect(beforeBox.y + beforeBox.height).toBeLessThanOrEqual(matchBox.y)
  expect(afterBox.y).toBeGreaterThanOrEqual(matchBox.y + matchBox.height)
  const panel = search.locator('.search-panel')
  expect(await panel.evaluate((element) => element.scrollWidth)).toBe(
    await panel.evaluate((element) => element.clientWidth),
  )

  await toggle.uncheck()
  await expect(before).toHaveCount(0)
  await expect(after).toHaveCount(0)
  await expect(match).toBeVisible()
  await expect(search).toContainText('1 result')

  await toggle.check()
  await expect(before).toBeVisible()
  await expect(after).toBeVisible()
  expect(contextReads).toBe(4)
  expect(searches).toBe(1)
})
