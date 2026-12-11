import { expect, test, type Locator, type Page } from '@playwright/test'
import { expectLive, ROOM_URL, signIn } from './helpers'

test.describe.configure({ mode: 'serial' })

test.beforeEach(async ({ request }) => {
  await request.post('/__e2e/reset-message-gestures')
})

test.afterEach(async ({ request }) => {
  await request.post('/__e2e/reset-message-gestures')
})

type BurstWindow = typeof window & {
  __reactionBursts?: { eventId: string; text: string }[]
}

/**
 * Start recording every reaction burst the page inserts.
 *
 * `.message-reaction-burst` is a 450ms animation that unmounts itself
 * (`MESSAGE_REACTION_BURST_MS` in `use-gesture-reaction.ts`), so asserting on
 * its *presence* races that timer. The race is invisible when the assertion is
 * the next thing after the gesture and lost when anything sits in between: the
 * desktop double-click case has a `page.evaluate` round trip first, which on a
 * loaded WebKit outlasts the burst, and the assertion then reports
 * `element(s) not found` for feedback that did fire and has simply finished.
 *
 * Recording each burst as it is inserted turns that race into a fact. Install
 * this before the gesture; the observer lives as long as the document.
 */
async function recordReactionBursts(page: Page): Promise<void> {
  await page.evaluate(() => {
    const store: { eventId: string; text: string }[] = []
    ;(window as BurstWindow).__reactionBursts = store
    const note = (element: HTMLElement) => {
      store.push({
        eventId:
          element.closest('[data-event-id]')?.getAttribute('data-event-id') ??
          '',
        text: element.textContent ?? '',
      })
    }
    new MutationObserver((records) => {
      for (const record of records) {
        for (const node of record.addedNodes) {
          if (!(node instanceof HTMLElement)) {
            continue
          }
          if (node.classList.contains('message-reaction-burst')) {
            note(node)
            continue
          }
          const nested = node.querySelector<HTMLElement>(
            '.message-reaction-burst',
          )
          if (nested !== null) {
            note(nested)
          }
        }
      }
    }).observe(document.body, { childList: true, subtree: true })
  })
}

/** Assert a burst of `emoji` fired on `target`'s event, whenever it fired. */
async function expectReactionBurst(
  page: Page,
  target: Locator,
  emoji: string,
): Promise<void> {
  const eventId = await target.evaluate(
    (element) =>
      element.closest('[data-event-id]')?.getAttribute('data-event-id') ?? '',
  )
  await expect
    .poll(() =>
      page.evaluate(() => (window as BurstWindow).__reactionBursts ?? []),
    )
    .toContainEqual({ eventId, text: emoji })
}

async function touchPointer(
  target: Locator,
  type: 'pointerdown' | 'pointermove' | 'pointerup',
  x: number,
  y: number,
): Promise<void> {
  await target.dispatchEvent(type, {
    bubbles: true,
    cancelable: true,
    clientX: x,
    clientY: y,
    isPrimary: true,
    pointerId: 1,
    pointerType: 'touch',
  })
}

async function tap(target: Locator): Promise<void> {
  await touchPointer(target, 'pointerdown', 200, 300)
  await touchPointer(target, 'pointerup', 200, 300)
}

async function tapMedia(target: Locator): Promise<void> {
  await tap(target)
  // A real touch produces a compatibility click after pointerup. dispatchEvent
  // deliberately does not synthesize one, so supply it to exercise the row's
  // suppression before its deferred click opens the viewer.
  await target.dispatchEvent('click', {
    bubbles: true,
    cancelable: true,
    detail: 1,
  })
}

async function hold(target: Locator): Promise<void> {
  await touchPointer(target, 'pointerdown', 200, 300)
  await target.page().waitForTimeout(650)
  await touchPointer(target, 'pointerup', 200, 300)
}

async function swipeLeft(
  target: Locator,
  onPreview?: () => Promise<void>,
): Promise<void> {
  await touchPointer(target, 'pointerdown', 260, 300)
  await touchPointer(target, 'pointermove', 210, 302)
  await onPreview?.()
  await touchPointer(target, 'pointermove', 140, 304)
  await touchPointer(target, 'pointerup', 140, 304)
}

async function roomTouch(
  target: Locator,
  type: 'touchstart' | 'touchmove' | 'touchend',
  x: number,
  y: number,
): Promise<void> {
  await target.evaluate(
    (element, point) => {
      const touch = {
        identifier: 1,
        target: element,
        clientX: point.x,
        clientY: point.y,
      }
      // WebKit exposes `Touch` but does not allow constructing it. Defining
      // the read-only lists on a real cancelable event supplies exactly the
      // stream Preact's delegated touch handler reads.
      const event = new Event(point.type, { bubbles: true, cancelable: true })
      const activeTouches = point.type === 'touchend' ? [] : [touch]
      Object.defineProperties(event, {
        touches: { value: activeTouches },
        targetTouches: { value: activeTouches },
        changedTouches: { value: [touch] },
      })
      element.dispatchEvent(event)
    },
    { type, x, y },
  )
}

/**
 * Dispatch the touch stream a pane-level recognizer receives on iOS.
 * Pointer events drive message gestures; this separate stream proves a swipe
 * beginning on a message still bubbles to the existing room navigation.
 */
async function swipeRight(
  target: Locator,
  onPreview?: () => Promise<void>,
): Promise<void> {
  await roomTouch(target, 'touchstart', 90, 300)
  await roomTouch(target, 'touchmove', 125, 302)
  await onPreview?.()
  await roomTouch(target, 'touchmove', 140, 304)
  await roomTouch(target, 'touchend', 140, 304)
}

async function openMobileRoom(page: Page): Promise<void> {
  await signIn(page)
  await page.goto(ROOM_URL)
  await expectLive(page)
}

test('composer touch focus omits the ring while keyboard focus retains it', async ({
  page,
}) => {
  await openMobileRoom(page)
  const touchDevice = await page.evaluate(
    () => matchMedia('(hover: none) and (pointer: coarse)').matches,
  )
  const composer = page.getByRole('textbox', { name: /^Message/ })
  const unfocusedBorder = await composer.evaluate(
    (element) => getComputedStyle(element).borderColor,
  )
  const style = () =>
    composer.evaluate((element) => {
      const computed = getComputedStyle(element)
      return { outline: computed.outlineStyle, border: computed.borderColor }
    })
  if (touchDevice) {
    await composer.tap()
    expect((await style()).outline).toBe('none')
    await page.locator('.composer-file-input').focus()
    await page.keyboard.press('Shift+Tab')
    await expect(composer).toBeFocused()
    expect((await style()).outline).not.toBe('none')
  } else {
    await composer.click()
    expect((await style()).outline).not.toBe('none')
  }
  expect((await style()).border).toBe(unfocusedBorder)
})

async function sendMessage(page: Page, body: string): Promise<Locator> {
  const composer = page.getByRole('textbox', { name: /^Message/ })
  await composer.fill(body)
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  const row = page.locator('.event-row').filter({ hasText: body }).last()
  await expect(row).toBeVisible()
  await expect(row).toHaveClass(/touch-hold-enabled/)
  return row
}

test('settings autosave the Axon-wide bindings and restore them after reload', async ({
  page,
}, testInfo) => {
  test.skip(
    testInfo.project.name !== 'webkit-iphone',
    'gesture settings require the opt-in iPhone WebKit project',
  )
  await signIn(page)
  await page.goto('/settings/general')

  const bindingRow = page.locator('.message-gesture-bindings label').first()
  const iphoneViewport = page.viewportSize()
  expect(iphoneViewport).not.toBeNull()
  await expect
    .poll(() =>
      bindingRow.evaluate(
        (row) => getComputedStyle(row).gridTemplateColumns.split(' ').length,
      ),
    )
    .toBe(2)
  await page.setViewportSize({ width: 320, height: iphoneViewport!.height })
  await expect
    .poll(() =>
      bindingRow.evaluate(
        (row) => getComputedStyle(row).gridTemplateColumns.split(' ').length,
      ),
    )
    .toBe(1)

  await expect(page.getByLabel('Double tap')).toHaveValue('react')
  await expect(page.getByLabel('Touch and hold')).toHaveValue('thread')
  await expect(page.getByLabel('Swipe left')).toHaveValue('reply')
  await expect(page.getByText('Go back', { exact: true })).toBeVisible()
  await expect(
    page.getByText(/Choosing an action already used by another gesture/),
  ).toBeVisible()

  await page.getByRole('button', { name: 'About gestures' }).click()
  const gestureHelp = page.getByRole('note', { name: 'Gesture help' })
  await expect(gestureHelp).toBeVisible()
  await expect(gestureHelp).toContainText(
    'Gesture settings sync across clients',
  )
  const gestureHelpBox = await gestureHelp.boundingBox()
  const gestureSettingsBox = await page
    .locator('.message-gesture-settings')
    .boundingBox()
  expect(gestureHelpBox).not.toBeNull()
  expect(gestureSettingsBox).not.toBeNull()
  expect(gestureHelpBox!.x).toBeGreaterThanOrEqual(0)
  expect(gestureHelpBox!.x + gestureHelpBox!.width).toBeLessThanOrEqual(320)
  expect(gestureHelpBox!.x).toBeGreaterThanOrEqual(gestureSettingsBox!.x)
  expect(gestureHelpBox!.x + gestureHelpBox!.width).toBeLessThanOrEqual(
    gestureSettingsBox!.x + gestureSettingsBox!.width,
  )
  await gestureHelp.getByRole('button', { name: 'Close' }).click()
  await expect(gestureHelp).not.toBeVisible()
  await page.setViewportSize(iphoneViewport!)

  await page.getByLabel('Double tap').selectOption('thread')
  await expect(page.getByLabel('Touch and hold')).toHaveValue('react')
  await expect(page.getByText('Touch and hold changed to React')).toBeVisible()
  await page.getByLabel('Double tap').selectOption('edit')
  await page.getByLabel('Touch and hold').selectOption('')
  await page
    .getByRole('button', { name: 'Choose reaction emoji, currently 👍' })
    .click()
  await page
    .getByRole('group', { name: 'Choose gesture reaction' })
    .getByRole('button')
    .filter({ hasText: '🎉' })
    .click()
  await expect(page.getByText('Gestures saved')).toBeVisible()
  await expect(page.getByRole('button', { name: 'Save gestures' })).toHaveCount(
    0,
  )

  await page.reload()
  await expect(page.getByLabel('Double tap')).toHaveValue('edit')
  await expect(page.getByLabel('Touch and hold')).toHaveValue('')
  await expect(page.getByLabel('Swipe left')).toHaveValue('reply')
  await expect(
    page.getByRole('button', {
      name: 'Choose reaction emoji, currently 🎉',
    }),
  ).toBeVisible()
  await expect(
    page.getByText(/Native text selection and link previews/),
  ).toBeVisible()

  // A Settings page swipes back to the Settings menu, as its back link and
  // the browser's Back do (ADR 0148 § 3). The page is stacked over the menu,
  // one screen tall and scrolling itself, so the swipe moves a screen-sized
  // pane, as the room swipe moves `main`, and reveals the menu it lands on.
  const settingsPane = page.locator('.settings-back-pane')
  const settingsMenu = page.locator('.settings-back-menu')
  const roomList = page.locator('#room-sidebar')
  await expect(settingsMenu).not.toBeVisible()
  const viewportHeight = page.viewportSize()!.height
  const paneHeight = await settingsPane.evaluate(
    (element) => element.getBoundingClientRect().height,
  )
  expect(paneHeight).toBeLessThanOrEqual(viewportHeight)
  await swipeRight(settingsPane, async () => {
    await expect(roomList).not.toBeVisible()
    await expect(settingsMenu).toBeVisible()
    await expect(settingsMenu).toHaveClass(/mobile-back-destination-active/)
    await expect(
      settingsMenu.getByRole('heading', { level: 1, name: 'Settings' }),
    ).toBeVisible()
    await expect(settingsPane).toHaveCSS(
      'transform',
      /matrix\(1, 0, 0, 1, 35, 0\)/,
    )
  })
  await expect(page).toHaveURL('/settings')
  await expect(
    page.getByRole('navigation', { name: 'Settings' }).getByRole('link'),
  ).toHaveCount(4)

  // The menu swipes back to the room list, as Settings always has.
  const foregroundPane = page.locator('.shell-body > main')
  await expect(roomList).not.toBeVisible()
  await swipeRight(settingsPane, async () => {
    await expect(roomList).toBeVisible()
    await expect(roomList).toContainText('E2E Room')
    await expect(roomList).toHaveClass(/mobile-back-destination-active/)
    await expect(foregroundPane).toHaveCSS(
      'transform',
      /matrix\(1, 0, 0, 1, 35, 0\)/,
    )
  })
  await expect(page).toHaveURL('/')
  await expect(page.getByRole('navigation', { name: 'Rooms' })).toBeVisible()
})

test('default message gestures arbitrate with preserved swipe-right navigation', async ({
  page,
}, testInfo) => {
  test.skip(
    testInfo.project.name !== 'webkit-iphone',
    'message gestures require the opt-in iPhone WebKit project',
  )
  await openMobileRoom(page)
  const body = `gesture target ${Date.now()}`
  let row = await sendMessage(page, body)
  let target = row.locator('.event-body')

  await recordReactionBursts(page)
  await tap(target)
  await tap(target)
  await expectReactionBurst(page, row, '👍')
  await expect(row.locator('.reaction-chip')).toContainText('👍')
  await expect(row).not.toHaveClass(/actions-open/)

  await hold(target)
  const threadPanel = page.getByRole('complementary', { name: 'Thread' })
  await expect(threadPanel).toBeVisible()
  const timelinePane = page.locator('.room-stream')

  await swipeRight(threadPanel, async () => {
    await expect(timelinePane).toHaveClass(/mobile-back-destination-active/)
    expect(await timelinePane.evaluate((element) => element.inert)).toBe(true)
    await expect(threadPanel).toHaveCSS(
      'transform',
      /matrix\(1, 0, 0, 1, 35, 0\)/,
    )
  })
  await expect(threadPanel).not.toBeVisible()
  await expect(timelinePane).not.toHaveClass(/mobile-back-destination-active/)
  expect(await timelinePane.evaluate((element) => element.inert)).toBe(false)

  row = page.locator('.event-row').filter({ hasText: body }).last()
  target = row.locator('.event-body')
  await swipeLeft(target, async () => {
    await expect(row.locator('.event-content')).toHaveCSS(
      'transform',
      /matrix\(1, 0, 0, 1, -50, 0\)/,
    )
    await expect(row.locator('.gesture-swipe-affordance')).toContainText(
      'Reply',
    )
  })
  await expect(page.getByText('Replying to')).toBeVisible()
  await expect(row.locator('.gesture-swipe-affordance')).toHaveText('Reply')

  await page.goto(ROOM_URL)
  await expectLive(page)
  row = page.locator('.event-row').filter({ hasText: body }).last()
  const roomList = page.locator('#room-sidebar')
  const foregroundPane = page.locator('.shell-body > main')
  target = row.locator('.event-body')

  await roomTouch(target, 'touchstart', 90, 300)
  await roomTouch(target, 'touchmove', 120, 302)
  await expect(roomList).toBeVisible()
  await roomTouch(target, 'touchend', 120, 302)
  expect(await page.evaluate(() => window.location.pathname)).toContain(
    '/rooms/',
  )
  await expect(roomList).not.toBeVisible()
  await expect(foregroundPane).toHaveCSS('transform', 'none')

  await swipeRight(target, async () => {
    await expect(roomList).toBeVisible()
    await expect(roomList).toContainText('E2E Room')
    await expect(roomList).toHaveClass(/mobile-back-destination-active/)
    await expect(foregroundPane).toHaveCSS(
      'transform',
      /matrix\(1, 0, 0, 1, 35, 0\)/,
    )
  })
  await expect(page).toHaveURL('/')
  await expect(page.getByRole('navigation', { name: 'Rooms' })).toBeVisible()
})

for (const gallery of [false, true]) {
  test(`native ${gallery ? 'gallery' : 'individual image'} taps open once with double-tap disabled`, async ({
    page,
    request,
  }, testInfo) => {
    test.skip(
      testInfo.project.name !== 'webkit-iphone',
      'Native WebKit touch uses the iPhone profile',
    )
    await request.put('/v1/preferences/message_gestures', {
      data: {
        device_id: 'native-image-tap-test',
        value: {
          schema_version: 1,
          bindings: {
            double_tap: null,
            touch_and_hold: 'thread',
            swipe_left: 'reply',
          },
          reaction_emoji: '👍',
        },
      },
    })
    await openMobileRoom(page)
    const surface = page.locator(
      gallery
        ? '.gallery-cell[data-event-id="$gallery-0:hs"]'
        : '.event-row[data-event-id="$seed-image-a:hs"]',
    )
    const opener = surface.locator(
      gallery ? '.gallery-cell-open' : '.media-open',
    )
    await expect(surface).toHaveClass(/touch-hold-enabled/)
    await opener.scrollIntoViewIfNeeded()
    // Use a native touch and its real compatibility click, not a synthetic pair.
    await opener.tap()
    const viewer = page.getByRole('dialog', {
      name: gallery ? 'gallery-0.png' : 'seed-image-a.png',
    })
    await expect(viewer).toBeVisible()
    await page.waitForTimeout(400)
    await expect(viewer).toBeVisible()
    await expect(
      viewer.getByRole('button', { name: 'Close', exact: true }),
    ).toBeVisible()
    await viewer.getByRole('button', { name: 'Close', exact: true }).click()
    await expect(viewer).toBeHidden()
  })
}

test('individual images preserve tap-to-open and use configured gestures', async ({
  page,
  request,
}, testInfo) => {
  test.skip(
    testInfo.project.name !== 'webkit-iphone',
    'image gestures require the opt-in iPhone WebKit project',
  )
  await request.put('/v1/preferences/message_gestures', {
    data: {
      device_id: 'image-gesture-test',
      value: {
        schema_version: 1,
        bindings: {
          double_tap: 'reply',
          touch_and_hold: 'thread',
          swipe_left: 'react',
        },
        reaction_emoji: '👍',
      },
    },
  })
  await openMobileRoom(page)

  const row = page.locator('.event-row[data-event-id="$seed-image-a:hs"]')
  const image = row.getByRole('button', {
    name: 'Open image: seed-image-a.png',
  })
  await expect(image).toBeVisible()
  await expect(row).toHaveClass(/touch-hold-enabled/)

  await tapMedia(image)
  const viewer = page.getByRole('dialog', { name: 'seed-image-a.png' })
  await expect(viewer).toBeVisible()
  await viewer.getByRole('button', { name: 'Close' }).click()
  await expect(viewer).not.toBeVisible()

  await tapMedia(image)
  await tapMedia(image)
  await expect(page.getByText('Replying to')).toBeVisible()
  await expect(viewer).not.toBeVisible()
})

test('gallery gestures target the loaded tile where they begin', async ({
  page,
  request,
}, testInfo) => {
  test.skip(
    testInfo.project.name !== 'webkit-iphone',
    'gallery gestures require the opt-in iPhone WebKit project',
  )
  await request.put('/v1/preferences/message_gestures', {
    data: {
      device_id: 'gallery-gesture-test',
      value: {
        schema_version: 1,
        bindings: {
          double_tap: 'reply',
          touch_and_hold: 'thread',
          swipe_left: 'react',
        },
        reaction_emoji: '👍',
      },
    },
  })
  await openMobileRoom(page)

  const gallery = page.locator('.gallery-row')
  await gallery.scrollIntoViewIfNeeded()
  const firstTile = gallery.locator(
    '.gallery-cell[data-event-id="$gallery-0:hs"]',
  )
  const firstImage = firstTile.locator('.gallery-cell-open')
  await expect(firstImage).toBeVisible()
  await expect(firstTile).toHaveClass(/touch-hold-enabled/)

  await tapMedia(firstImage)
  const viewer = page.getByRole('dialog', { name: 'gallery-0.png' })
  await expect(viewer).toBeVisible()
  await viewer.getByRole('button', { name: 'Close' }).click()

  await hold(firstImage)
  const threadPanel = page.getByRole('complementary', { name: 'Thread' })
  await expect(threadPanel).toBeVisible()
  await expect
    .poll(() =>
      page.evaluate(() => new URL(location.href).searchParams.get('thread')),
    )
    .toBe('$gallery-0:hs')
  await swipeRight(threadPanel)
  await expect(threadPanel).not.toBeVisible()

  await tapMedia(firstImage)
  await tapMedia(firstImage)
  await expect(page.getByText('Replying to')).toBeVisible()
  await expect(viewer).not.toBeVisible()

  const lastTile = gallery.locator(
    '.gallery-cell[data-event-id="$gallery-3:hs"]',
  )
  const lastImage = lastTile.locator('.gallery-cell-open')
  await recordReactionBursts(page)
  await swipeLeft(lastImage, async () => {
    await expect(lastTile.locator('.gallery-cell-box')).toHaveCSS(
      'transform',
      /matrix\(1, 0, 0, 1, -50, 0\)/,
    )
    await expect(lastTile.locator('.gesture-swipe-affordance')).toContainText(
      'React',
    )
  })
  await expectReactionBurst(page, lastTile, '👍')
})

test('desktop preserves selection and supports timestamp and message double-clicks', async ({
  page,
}, testInfo) => {
  test.skip(
    testInfo.project.name === 'webkit-iphone',
    'desktop mouse behavior is covered by the desktop projects',
  )
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: {
        writeText: (value: string) => {
          const testWindow = window as typeof window & {
            __copiedText?: string
          }
          testWindow.__copiedText = value
          return Promise.resolve()
        },
      },
    })
  })
  await signIn(page)
  await page.goto(ROOM_URL)
  await expectLive(page)

  const body = `desktop gesture target ${Date.now()}`
  const row = await sendMessage(page, body)
  const message = row.locator('.event-body')
  expect(
    await message.evaluate((element) => getComputedStyle(element).userSelect),
  ).not.toBe('none')
  expect(
    await message.evaluate((element) => {
      const contextMenu = new MouseEvent('contextmenu', {
        bubbles: true,
        cancelable: true,
      })
      element.dispatchEvent(contextMenu)
      return contextMenu.defaultPrevented
    }),
  ).toBe(false)

  const timestamp = row.locator('.event-time-copy')
  await timestamp.dblclick()
  await expect
    .poll(() =>
      page.evaluate(
        () =>
          (window as typeof window & { __copiedText?: string }).__copiedText,
      ),
    )
    .toBe(body)
  await expect(row.getByRole('status')).toHaveText('Text copied')

  await recordReactionBursts(page)
  await message.dblclick({ position: { x: 20, y: 10 } })
  expect(
    await page.evaluate(() => window.getSelection()?.toString().length ?? 0),
  ).toBe(0)
  await expectReactionBurst(page, row, '👍')
  await expect(row.locator('.reaction-chip')).toContainText('👍')
  await expect(row).not.toHaveClass(/actions-open/)

  await page.goto('/settings/general')
  await expect(page.getByLabel('Double tap')).toHaveValue('react')
  await page.getByLabel('Double tap').selectOption('')
  await expect(page.getByText('Gestures saved')).toBeVisible()
  await page.goto(ROOM_URL)
  await expectLive(page)

  const nativeRow = page.locator('.event-row').filter({ hasText: body }).last()
  const nativeMessage = nativeRow.locator('.event-body')
  await page.evaluate(() => window.getSelection()?.removeAllRanges())
  await nativeMessage.dblclick({ position: { x: 20, y: 10 } })
  expect(
    await page.evaluate(() => window.getSelection()?.toString().length ?? 0),
  ).toBeGreaterThan(0)
})

test('message rows paint no native tap highlight', async ({
  page,
  browserName,
}) => {
  // Firefox has no `-webkit-tap-highlight-color`.
  test.skip(browserName === 'firefox', 'property is not implemented')
  await signIn(page)
  await page.goto(ROOM_URL)
  await expectLive(page)
  const row = page.locator('.event-row').first()
  await expect(row).toBeVisible()

  // The browser's default is translucent (Chromium: `rgba(0, 0, 0, 0.18)`;
  // Android WebView: `rgba(51, 181, 229, 0.4)`), and on Android it floods the
  // whole row at every touch-down, so a double tap flashes blue twice.
  const highlight = await row.evaluate((element) =>
    getComputedStyle(element).getPropertyValue('-webkit-tap-highlight-color'),
  )
  expect(highlight).toBe('rgba(0, 0, 0, 0)')

  // The gallery tile has the same rule. Controls inside either keep the
  // browser's default (nothing here draws a pressed state of its own), except
  // the tiles that open the lightbox, whose double tap is the reaction gesture.
  const computed = await page.evaluate(() => {
    const read = (element: Element): string =>
      getComputedStyle(element).getPropertyValue('-webkit-tap-highlight-color')
    const row = document.querySelector('.event-row')!
    const tile = document.createElement('div')
    tile.className = 'gallery-cell'
    const make = (tag: string, className = ''): Element => {
      const element = document.createElement(tag)
      element.className = className
      return element
    }
    const button = make('button')
    const link = make('a')
    const open = make('button', 'gallery-cell-open')
    const inTile = make('button')
    row.append(button, link, open)
    tile.append(inTile)
    document.body.append(tile)
    const result = {
      tile: read(tile),
      button: read(button),
      link: read(link),
      open: read(open),
      inTile: read(inTile),
    }
    button.remove()
    link.remove()
    open.remove()
    tile.remove()
    return result
  })
  expect(computed.tile).toBe('rgba(0, 0, 0, 0)')
  expect(computed.open).toBe('rgba(0, 0, 0, 0)')
  expect(computed.button).not.toBe('rgba(0, 0, 0, 0)')
  expect(computed.link).not.toBe('rgba(0, 0, 0, 0)')
  expect(computed.inTile).not.toBe('rgba(0, 0, 0, 0)')
})
