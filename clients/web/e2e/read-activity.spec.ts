import { expect, test, type Page, type WebSocketRoute } from '@playwright/test'
import { ACCOUNT_ID, ROOM_ID, ROOM_URL, signIn, storageKey } from './helpers'

const ROOT = '$root'

async function openRoom(page: Page) {
  await signIn(page)
  await page.clock.install()
  const message = (n: number, text: string, isReply: boolean) => ({
    account_id: ACCOUNT_ID,
    room_id: ROOM_ID,
    event_id: n === 1 ? ROOT : `$m${n}`,
    sender: '@alice:hs',
    type: 'm.room.message',
    body: text,
    content: { msgtype: 'm.text', body: text },
    origin_ts: Date.now() + n,
    arrival_order: n,
    relates_to: isReply ? { rel_type: 'm.thread', event_id: ROOT } : null,
  })
  const events = [message(1, 'Thread root', false)]
  await page.route(/\/timeline(?:\?|$)/, (route) =>
    route.fulfill({
      json: {
        data: {
          events: (route.request().url().includes('/threads/')
            ? events.filter((event) => event.relates_to !== null)
            : events
          ).toReversed(),
          next_cursor: null,
        },
      },
    }),
  )
  await page.route(/\/events\/[^/?]+$/, (route) => {
    const id = decodeURIComponent(
      new URL(route.request().url()).pathname.split('/').pop() ?? '',
    )
    const event = events.find((candidate) => candidate.event_id === id)
    return event === undefined
      ? route.fallback()
      : route.fulfill({ json: { data: event } })
  })
  const receipts: string[] = []
  const markers: string[] = []
  page.on('request', (request) => {
    const path = new URL(request.url()).pathname
    if (request.method() === 'POST' && /\/rooms\/[^/]+\/read$/.test(path)) {
      receipts.push(request.postDataJSON().event_id)
    }
    if (
      request.method() === 'PUT' &&
      /\/state\/(thread_)?read_markers$/.test(path)
    ) {
      const { entries } = request.postDataJSON() as {
        entries: Record<string, { event_id: string }>
      }
      markers.push(...Object.values(entries).map((value) => value.event_id))
    }
  })
  let socket: WebSocketRoute | undefined
  await page.routeWebSocket('**/v1/ws', (connection) => {
    socket = connection
  })
  await page.goto(ROOM_URL)
  await expect.poll(() => socket !== undefined).toBe(true)
  await expect.poll(() => receipts).toContain(ROOT)
  await expect.poll(() => markers).toContain(ROOT)

  const send = (type: string, payload: unknown) =>
    socket!.send(JSON.stringify({ type, account_id: ACCOUNT_ID, payload }))
  return {
    receipts,
    markers,
    receive(text: string, isReply = false) {
      const event = message(events.length + 1, text, isReply)
      events.push(event)
      send('timeline.event', event)
      send('unread_counts.changed', {
        room_id: ROOM_ID,
        notification_count: 1,
        highlight_count: 0,
        unread_message_count: 1,
      })
      return event.event_id
    },
  }
}

// Headless runners can keep multiple pages focused. Drive the DOM lifecycle
// signals directly while leaving the application, WebSocket and input real.
async function setWindowState(page: Page, focused: boolean, visible: boolean) {
  await page.evaluate(
    ({ focused, visible }) => {
      const visibilityChanged = document.hidden === visible
      document.hasFocus = () => focused
      Object.defineProperties(document, {
        hidden: { configurable: true, value: !visible },
        visibilityState: {
          configurable: true,
          value: visible ? 'visible' : 'hidden',
        },
      })
      if (visibilityChanged) {
        document.dispatchEvent(new Event('visibilitychange'))
      } else {
        window.dispatchEvent(new Event(focused ? 'focus' : 'blur'))
      }
    },
    { focused, visible },
  )
}

test('live room messages stay unread whenever the window is unfocused or hidden', async ({
  page,
}) => {
  const room = await openRoom(page)
  const row = page.locator('.room-row', { hasText: 'E2E Room' })
  for (const state of [
    { focused: false, visible: true, text: 'While using another window' },
    { focused: true, visible: false, text: 'While the tab is hidden' },
  ]) {
    await setWindowState(page, state.focused, state.visible)
    const id = room.receive(state.text)
    await expect(page.getByText(state.text, { exact: true })).toBeVisible()
    if (await row.isVisible()) {
      await expect(row.getByLabel('1 unread', { exact: true })).toBeVisible()
    }
    // Both the receipt and the device-state marker are debounced.
    await page.clock.runFor(1_500)
    expect(room.receipts).not.toContain(id)
    expect(room.markers).not.toContain(id)

    await setWindowState(page, true, true)
    await expect.poll(() => room.receipts).toContain(id)
    await expect.poll(() => room.markers).toContain(id)
  }
})

test('an open thread stays unread during inactivity and resumes on real input', async ({
  page,
  hasTouch,
}) => {
  const room = await openRoom(page)
  await page.evaluate((root) => {
    history.pushState(
      null,
      '',
      `${location.pathname}?thread=${encodeURIComponent(root)}`,
    )
    dispatchEvent(new PopStateEvent('popstate'))
  }, ROOT)
  await expect(page.locator('.thread-panel').getByRole('textbox')).toBeVisible()
  // Simulate elapsed wall time without firing browser timers, as on wake.
  await page.clock.setSystemTime(Date.now() + 5 * 60_000 + 1_000)
  const id = room.receive('Reply while away', true)
  const reply = page.locator('.thread-panel').getByText('Reply while away', {
    exact: true,
  })
  await expect(reply).toBeVisible()
  await expect(
    page.getByRole('button', { name: 'Unread threads, 1' }),
  ).toBeVisible()

  await setWindowState(page, false, true)
  await setWindowState(page, true, true)
  await page.evaluate(() => window.dispatchEvent(new KeyboardEvent('keydown')))
  await page.clock.runFor(1_500)
  expect(room.receipts).not.toContain(id)
  expect(room.markers).not.toContain(id)

  if (hasTouch) {
    await reply.tap()
  } else {
    await page.keyboard.press('Shift')
  }
  await expect.poll(() => room.receipts).toContain(id)
  await expect.poll(() => room.markers).toContain(id)
  await expect(
    page.getByRole('button', { name: 'Unread threads', exact: true }),
  ).toBeVisible()
})

for (const isReply of [false, true]) {
  test(`a notification tap resumes reads after idle for a ${isReply ? 'thread reply' : 'room message'}`, async ({
    page,
  }) => {
    // Intercept the OS notification surface and invoke the actual web
    // notification callback without generating trusted input in the page.
    await page.addInitScript((key) => {
      localStorage.setItem(
        key,
        JSON.stringify({ version: 1, messageNotifications: true }),
      )
      class TestNotification {
        static permission = 'granted'
        onclick: (() => void) | null = null

        constructor(_title: string, options: NotificationOptions) {
          document.documentElement.dataset.testNotification = options.tag
          window.addEventListener(
            'test:tap-notification',
            () => this.onclick?.(),
            {
              once: true,
            },
          )
        }
      }
      Object.defineProperty(window, 'Notification', { value: TestNotification })
    }, storageKey('axon.settings'))
    const room = await openRoom(page)
    await page.clock.setSystemTime(Date.now() + 5 * 60_000 + 1_000)
    await setWindowState(page, false, true)
    const text = 'Message from a notification'
    const id = room.receive(text, isReply)
    await expect(page.locator('html')).toHaveAttribute(
      'data-test-notification',
      id,
    )

    if (!isReply) {
      await setWindowState(page, true, true)
      await expect(
        page.locator('.room-stream').getByText(text, { exact: true }),
      ).toBeVisible()
      await page.clock.runFor(1_500)
      expect(room.receipts).not.toContain(id)
      expect(room.markers).not.toContain(id)
    }

    await page.evaluate(() =>
      window.dispatchEvent(new Event('test:tap-notification')),
    )
    const surface = page.locator(isReply ? '.thread-panel' : '.room-stream')
    await expect(surface.getByText(text, { exact: true })).toBeVisible()
    await expect(page).toHaveURL((url) => url.searchParams.get('event') === id)
    if (isReply) {
      // A native wake can deliver the tap before the window gains focus.
      await page.clock.runFor(1_500)
      expect(room.receipts).not.toContain(id)
      expect(room.markers).not.toContain(id)
      await setWindowState(page, true, true)
    }
    await expect.poll(() => room.receipts).toContain(id)
    await expect.poll(() => room.markers).toContain(id)
  })
}
