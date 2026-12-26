import { expect, test, type CDPSession, type Page } from '@playwright/test'
import { expectRoomListReady, signIn } from './helpers'

/**
 * The room list's row menu (ADR 0145 § 5): where it opens, that its hover
 * button leaves the rows alone, and what a real long press does. Which item
 * writes what is covered in `RoomList.test.tsx`.
 */

test.beforeEach(async ({ request }) => {
  await request.post('/__e2e/bulk-rooms?count=30')
})

test.afterEach(async ({ request }) => {
  await request.post('/__e2e/bulk-rooms?count=0')
})

const rows = (page: Page) => page.locator('.room-list a.room-link')
const menu = (page: Page) => page.getByRole('menu')

async function expectInViewport(page: Page): Promise<void> {
  const box = (await menu(page).boundingBox())!
  const { width, height } = page.viewportSize()!
  expect(box.x).toBeGreaterThanOrEqual(0)
  expect(box.y).toBeGreaterThanOrEqual(0)
  expect(box.x + box.width).toBeLessThanOrEqual(width)
  expect(box.y + box.height).toBeLessThanOrEqual(height)
}

/** The last row wholly on screen, whose menu cannot fit below it. */
async function lastRowOnScreen(page: Page): Promise<number> {
  const index = await rows(page).evaluateAll((links) =>
    links.findLastIndex((link) => {
      const box = link.getBoundingClientRect()
      return box.top >= 0 && box.bottom <= window.innerHeight
    }),
  )
  expect(index).toBeGreaterThan(0)
  return index
}

test.describe('with a mouse', () => {
  test.use({ viewport: { width: 1280, height: 800 } })

  test('right-click opens the menu inside the viewport and writes the choice', async ({
    page,
  }) => {
    await signIn(page)
    await page.goto('/')
    await expectRoomListReady(page)
    const url = page.url()

    await rows(page)
      .nth(await lastRowOnScreen(page))
      .click({ button: 'right' })
    await expectInViewport(page)
    await expect(
      menu(page).getByRole('menuitemcheckbox', { name: 'Mute' }),
    ).toBeFocused()
    await page.keyboard.press('Escape')
    await expect(menu(page)).toHaveCount(0)

    await rows(page).first().click({ button: 'right' })
    const write = page.waitForRequest(
      (request) =>
        request.method() === 'PUT' &&
        request.url().endsWith('/notification-mode'),
    )
    await menu(page).getByRole('menuitemcheckbox', { name: 'Mute' }).click()
    expect((await write).postDataJSON()).toEqual({ mode: 'mute' })
    await expect(menu(page)).toHaveCount(0)
    expect(page.url()).toBe(url)
  })

  test('Mark read sends the room', async ({ page }) => {
    // Answered here, so the shared fixture keeps its unread counts.
    const marked: unknown[] = []
    await page.route(
      (url) => url.pathname === '/v1/rooms/read',
      async (route) => {
        const { rooms } = route.request().postDataJSON() as {
          rooms: { account_id: string; room_id: string }[]
        }
        marked.push(...rooms)
        await route.fulfill({
          json: { data: rooms.map((room) => ({ ...room, event_id: '$new' })) },
        })
      },
    )
    await signIn(page)
    await page.goto('/')
    await expectRoomListReady(page)
    const url = page.url()

    await rows(page).first().click({ button: 'right' })
    await menu(page).getByRole('menuitem', { name: 'Mark read' }).click()

    await expect(menu(page)).toHaveCount(0)
    await expect.poll(() => marked.length).toBe(1)
    await expect(
      page.getByRole('status').filter({ hasText: /^Marked .+ as read$/ }),
    ).toHaveCount(1)
    expect(page.url()).toBe(url)
  })

  test('Leave room asks in the app, then sends the leave', async ({ page }) => {
    // Answered here, so the shared fixture keeps the room.
    const left: string[] = []
    await page.route('**/v1/accounts/*/rooms/*/leave', (route) => {
      left.push(route.request().method())
      return route.fulfill({ json: { data: {} } })
    })
    await signIn(page)
    await page.goto('/')
    await expectRoomListReady(page)
    const dialog = page.getByRole('dialog', { name: /^Leave / })

    await rows(page).first().click({ button: 'right' })
    await menu(page).getByRole('menuitem', { name: 'Leave room' }).click()
    await expect(menu(page)).toHaveCount(0)
    await expect(dialog.getByRole('button', { name: 'Cancel' })).toBeFocused()
    await page.keyboard.press('Escape')
    await expect(dialog).toHaveCount(0)
    expect(left).toEqual([])

    await rows(page).first().click({ button: 'right' })
    await menu(page).getByRole('menuitem', { name: 'Leave room' }).click()
    await dialog.getByRole('button', { name: 'Leave room' }).click()
    await expect(dialog).toHaveCount(0)
    expect(left).toEqual(['POST'])
  })

  for (const outcome of ['pending', 'failed'] as const) {
    test(`Leave room keeps the focus in the dialog while leaving, then when ${outcome}`, async ({
      page,
    }) => {
      let answer = () => {}
      const held = new Promise<void>((resolve) => {
        answer = resolve
      })
      await page.route('**/v1/accounts/*/rooms/*/leave', async (route) => {
        await held
        await route.fulfill({
          status: outcome === 'pending' ? 504 : 502,
          json: { error: { code: 'upstream', message: 'no answer' } },
        })
      })
      await signIn(page)
      await page.goto('/')
      await expectRoomListReady(page)
      const dialog = page.getByRole('dialog', { name: /^Leave / })
      const cancel = dialog.getByRole('button', { name: 'Cancel' })

      await rows(page).first().click({ button: 'right' })
      await menu(page).getByRole('menuitem', { name: 'Leave room' }).click()
      const confirm = dialog.locator('button.danger')
      await expect(confirm).not.toHaveAttribute('aria-disabled', 'true')
      await expect(cancel).toBeFocused()
      await page.keyboard.press('Tab')
      await expect(confirm).toBeFocused()
      await page.keyboard.press('Enter')

      await expect(confirm).toHaveText('Leaving…')
      await expect(confirm).toBeFocused()
      await page.keyboard.press('Tab')
      await expect(cancel).toBeFocused()
      // Neither key gives up on a leave that is already out.
      await page.keyboard.press('Enter')
      await page.keyboard.press('Escape')
      await page.keyboard.press('Tab')
      await expect(confirm).toBeFocused()

      answer()
      if (outcome === 'pending') {
        await expect(dialog.getByRole('status')).toBeVisible()
        await expect(
          dialog.getByRole('button', { name: 'Close' }),
        ).toBeFocused()
      } else {
        await expect(dialog.getByRole('alert')).toBeVisible()
        await expect(confirm).toBeFocused()
      }
    })
  }

  test('the hover button toggles the menu and does not move the row', async ({
    page,
    hasTouch,
  }) => {
    test.skip(hasTouch, 'touch has no hover, so the button never shows')
    await signIn(page)
    await page.goto('/')
    await expectRoomListReady(page)
    const row = page.locator('.room-list li.room-row').nth(1)
    const button = row.getByRole('button', { name: /^Actions for / })
    const geometry = () =>
      row.evaluate((element) => {
        const box = (selector: string) => {
          const rect = element.querySelector(selector)!.getBoundingClientRect()
          return [rect.x, rect.y, rect.width, rect.height]
        }
        return [
          element.getBoundingClientRect().height,
          box('.room-link'),
          box('.pin'),
        ]
      })

    await page.mouse.move(0, 0)
    await expect(button).toHaveCSS('opacity', '0')
    const before = await geometry()
    await row.hover()
    await expect(button).toHaveCSS('opacity', '1')
    expect(await geometry()).toEqual(before)

    await button.click()
    await expect(menu(page)).toBeVisible()
    await button.click()
    await expect(menu(page)).toHaveCount(0)
  })
})

/** Without the DevTools protocol, so that WebKit runs the hold too. */
test.describe('with a dispatched touch', () => {
  test.use({ viewport: { width: 390, height: 780 }, hasTouch: true })

  test('a hold opens the menu, and its release does nothing', async ({
    page,
  }) => {
    await signIn(page)
    await page.goto('/')
    await expectRoomListReady(page)
    const row = rows(page).nth(await lastRowOnScreen(page))
    const box = (await row.boundingBox())!
    const pointer = {
      pointerId: 7,
      pointerType: 'touch',
      isPrimary: true,
      clientX: box.x + box.width / 2,
      clientY: box.y + box.height / 2,
    }
    await row.dispatchEvent('pointerdown', pointer)
    await expect(menu(page)).toBeVisible()
    await expectInViewport(page)
    await row.dispatchEvent('pointerup', pointer)
    // Android's WebView and iOS Safari can send the release's click to what
    // is under the finger by then.
    await row.dispatchEvent('click', { detail: 1 })
    await menu(page)
      .getByRole('menuitemcheckbox', { name: 'Mute' })
      .dispatchEvent('click', { detail: 1 })
    await expect(menu(page)).toBeVisible()
    await expect(page).toHaveURL('/')

    // Real taps from here: one to dismiss it, and one to open the room.
    const first = (await rows(page).first().boundingBox())!
    const tap = () =>
      page.touchscreen.tap(first.x + 40, first.y + first.height / 2)
    await tap()
    await expect(menu(page)).toHaveCount(0)
    await expect(page).toHaveURL('/')
    await tap()
    await expect(page).toHaveURL(/\/rooms\//)
  })
})

test.describe('with a screen reader on touch', () => {
  test.use({ viewport: { width: 390, height: 780 }, hasTouch: true })

  test('the row’s button activates at its center, and other taps pass through it', async ({
    page,
  }) => {
    await signIn(page)
    await page.goto('/')
    await expectRoomListReady(page)
    test.skip(
      await page.evaluate(
        () => matchMedia('(hover: hover) and (pointer: fine)').matches,
      ),
      'this browser still reports a mouse as the primary pointer',
    )
    const row = page.locator('.room-list li.room-row').nth(1)
    // By role, so it must be in the accessibility tree.
    const button = row.getByRole('button', { name: /^Actions for / })
    await expect(button).toHaveCount(1)
    await expect(button).toHaveCSS('opacity', '0')

    // A screen reader activates it with a click that has no pointer behind it.
    await button.evaluate((element) => (element as HTMLElement).click())
    await expect(
      menu(page).getByRole('menuitemcheckbox', { name: 'Mute' }),
    ).toBeFocused()
    await page.keyboard.press('Escape')
    await expect(menu(page)).toHaveCount(0)
    await expect(button).toBeFocused()

    // VoiceOver activates it by tapping its center, so that spot must hit it.
    await button.blur()
    const box = (await button.boundingBox())!
    const center = { x: box.x + box.width / 2, y: box.y + box.height / 2 }
    expect(
      await page.evaluate(
        ({ x, y }) =>
          document.elementFromPoint(x, y)?.closest('.room-menu-button') !==
          null,
        center,
      ),
    ).toBe(true)
    await page.touchscreen.tap(center.x, center.y)
    await expect(
      menu(page).getByRole('menuitemcheckbox', { name: 'Mute' }),
    ).toBeFocused()
    await page.keyboard.press('Escape')
    await expect(menu(page)).toHaveCount(0)

    // A finger tap a little off its center passes through to the room.
    await button.blur()
    await page.touchscreen.tap(center.x - 4, center.y)
    await expect(page).toHaveURL(/\/rooms\//)
    await expect(menu(page)).toHaveCount(0)
  })
})

test.describe('with a finger', () => {
  test.skip(
    ({ browserName }) => browserName !== 'chromium',
    'drives a real long press through the Chromium DevTools protocol',
  )
  test.use({
    viewport: { width: 390, height: 780 },
    hasTouch: true,
    isMobile: true,
  })

  const touch = (cdp: CDPSession, type: string, x?: number, y?: number) =>
    cdp.send('Input.dispatchTouchEvent', {
      type: type as 'touchStart',
      touchPoints: x === undefined || y === undefined ? [] : [{ x, y }],
    })

  test('a long press opens the menu and nothing else', async ({
    page,
    context,
  }) => {
    await signIn(page)
    await page.goto('/')
    await expectRoomListReady(page)
    const cdp = await context.newCDPSession(page)
    const pressed = rows(page).nth(await lastRowOnScreen(page))
    const box = (await pressed.boundingBox())!
    const x = box.x + box.width / 2
    const y = box.y + box.height / 2

    await touch(cdp, 'touchStart', x, y)
    await expect(menu(page)).toBeVisible()
    await expectInViewport(page)
    await expect(pressed).toHaveClass(/menu-open/)
    // It opens beside the row, not over it.
    const opened = (await menu(page).boundingBox())!
    expect(opened.y + opened.height).toBeLessThanOrEqual(box.y + 1)
    await touch(cdp, 'touchEnd')
    // A deliberate fixed wait: nothing should happen, so there is no event to
    // wait for. The release's click, if any, lands within a frame or two.
    await page.waitForTimeout(300)
    await expect(menu(page)).toBeVisible()
    await expect(page).toHaveURL('/')

    // The tap that dismisses it does not open the room it lands on.
    const first = (await rows(page).first().boundingBox())!
    await page.touchscreen.tap(first.x + 40, first.y + first.height / 2)
    await expect(menu(page)).toHaveCount(0)
    await page.waitForTimeout(300)
    await expect(page).toHaveURL('/')
    await page.touchscreen.tap(first.x + 40, first.y + first.height / 2)
    await expect(page).toHaveURL(/\/rooms\//)
  })

  test('reorder mode leaves the rows draggable', async ({ page }) => {
    // The rule that keeps iOS's link preview away from a long press also stops
    // it starting a drag (measured in iOS 26.5's Safari), and no engine here
    // reproduces that. So this checks whether the rule applies. Its computed
    // value would not do: Chromium makes any draggable element unselectable.
    const suppressed = () =>
      rows(page)
        .first()
        .evaluate((row) => {
          const applies = (rules: CSSRuleList): boolean =>
            [...rules].some((rule) => {
              if (rule instanceof CSSMediaRule) {
                return (
                  matchMedia(rule.conditionText).matches &&
                  applies(rule.cssRules)
                )
              }
              return (
                rule instanceof CSSStyleRule &&
                rule.style.userSelect === 'none' &&
                row.matches(rule.selectorText)
              )
            })
          return [...document.styleSheets].some((sheet) =>
            applies(sheet.cssRules),
          )
        })
    await signIn(page)
    await page.goto('/')
    await expectRoomListReady(page)
    const row = rows(page).first()
    expect(await suppressed()).toBe(true)
    await expect(row).toHaveAttribute('draggable', 'false')
    await page.getByRole('button', { name: 'Reorder favorites' }).tap()
    await expect(row).toHaveAttribute('draggable', 'true')
    expect(await suppressed()).toBe(false)
  })

  test('a press that becomes a scroll does not open it', async ({
    page,
    context,
  }) => {
    await signIn(page)
    await page.goto('/')
    await expectRoomListReady(page)
    const cdp = await context.newCDPSession(page)
    const box = (await rows(page).nth(4).boundingBox())!
    const x = box.x + box.width / 2
    await touch(cdp, 'touchStart', x, box.y + 10)
    for (let step = 1; step <= 6; step++) {
      await touch(cdp, 'touchMove', x, box.y + 10 - step * 10)
    }
    // Longer than the hold, for the same reason as above.
    await page.waitForTimeout(700)
    await touch(cdp, 'touchEnd')
    await expect(menu(page)).toHaveCount(0)
    await expect(page).toHaveURL('/')
  })
})
