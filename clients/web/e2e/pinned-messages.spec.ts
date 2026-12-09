import { expect, test, type WebSocketRoute } from '@playwright/test'
import {
  ACCOUNT_ID,
  appUrl,
  expectLive,
  ROOM_ID,
  ROOM_URL,
  signIn,
} from './helpers'

function message(index: number, body: string) {
  return {
    account_id: ACCOUNT_ID,
    room_id: ROOM_ID,
    event_id: `$message-${index}:hs`,
    sender: '@bob:hs',
    arrival_order: index + 1,
    origin_ts: 1_800_000_000_000 + index * 60_000,
    type: 'm.room.message',
    body,
    content: { msgtype: 'm.text', body },
    redacted: false,
    edited: false,
    edit_count: 0,
  }
}

function encryptedMessage(event: ReturnType<typeof message>) {
  return { ...event, type: 'm.room.encrypted', body: null, content: null }
}

test('the pushpin reveals previews above the stream without losing the reading position', async ({
  page,
}) => {
  const history = Array.from({ length: 40 }, (_, index) =>
    message(index, `Message ${index}`),
  )
  let pinReads = 0
  await page.route('**/pinned', async (route) => {
    pinReads += 1
    await route.fulfill({ json: { data: [history[2], history[0]] } })
  })
  await page.route('**/timeline?*', (route) =>
    route.fulfill({ json: { data: { events: history, next_cursor: null } } }),
  )
  await signIn(page)
  await page.goto(ROOM_URL)

  const show = page.getByRole('button', { name: 'Show pinned messages' })
  const hide = page.getByRole('button', { name: 'Hide pinned messages' })
  const infoButton = page.getByRole('button', { name: 'Open room information' })
  const timeline = page.locator('.room-stream .timeline')
  const pins = page.locator('#timeline-pinned-messages')
  await expect(show).toBeVisible()
  await expect(show).toHaveAttribute('aria-expanded', 'false')
  await expect(pins).toBeHidden()
  const showBox = (await show.boundingBox())!
  const infoBox = (await infoButton.boundingBox())!
  const mobileConnection = page.locator('.topbar-room-heading .conn')
  let precedingRight = infoBox.x + infoBox.width
  if (await mobileConnection.isVisible()) {
    const connectionBox = (await mobileConnection.boundingBox())!
    expect(connectionBox.x - precedingRight).toBeGreaterThanOrEqual(-1)
    expect(connectionBox.x - precedingRight).toBeLessThan(12)
    precedingRight = connectionBox.x + connectionBox.width
  }
  expect(showBox.x - precedingRight).toBeGreaterThanOrEqual(-1)
  expect(showBox.x - precedingRight).toBeLessThan(12)
  expect(showBox.x + showBox.width).toBeLessThanOrEqual(
    page.viewportSize()!.width,
  )

  await expect(timeline.getByText('Message 39', { exact: true })).toBeVisible()
  await timeline.evaluate((element) => {
    element.scrollTop = (element.scrollHeight - element.clientHeight) / 2
  })
  const scrollTop = () => timeline.evaluate((element) => element.scrollTop)
  const before = await scrollTop()
  expect(before).toBeGreaterThan(0)

  await show.click()
  await expect(hide).toHaveAttribute('aria-expanded', 'true')
  await expect(pins.locator('li > p')).toHaveText(['Message 2', 'Message 0'])
  await expect(
    pins.getByRole('link', { name: /Jump to message/ }).first(),
  ).toHaveAccessibleName(/^Jump to message from .+\. Message 2$/)
  await expect(pins.getByText('Message 2', { exact: true })).toHaveCSS(
    'text-decoration-line',
    'none',
  )
  const pinsBox = (await pins.boundingBox())!
  const streamBox = (await timeline.boundingBox())!
  expect(pinsBox.y + pinsBox.height).toBeLessThanOrEqual(streamBox.y + 1)
  expect(streamBox.height).toBeGreaterThan(100)
  expect(Math.abs((await scrollTop()) - before)).toBeLessThan(3)

  await hide.click()
  await expect(pins).toBeHidden()
  expect(Math.abs((await scrollTop()) - before)).toBeLessThan(3)
  expect(pinReads).toBe(1)

  await infoButton.click()
  const info = page.getByRole('complementary', { name: 'Room information' })
  const infoPins = info.getByRole('region', { name: 'Pinned messages' })
  await expect(infoPins.locator('li > p')).toHaveText([
    'Message 2',
    'Message 0',
  ])
  await expect(
    infoPins.getByRole('link', { name: /Jump to message/ }).last(),
  ).toHaveAccessibleName(/^Jump to message from .+\. Message 0$/)
  await expect.poll(() => pinReads).toBe(2)
  await info.getByRole('button', { name: 'Close', exact: true }).click()
  await show.click()
  await pins.getByRole('link', { name: 'Jump to message' }).first().click()
  await expect(page).toHaveURL(/message-2/)
  await expect(
    timeline.locator('[data-event-id="$message-2:hs"]'),
  ).toBeInViewport()
})

test('pin changes and reconnects refresh the active room', async ({ page }) => {
  const first = message(1, 'First pin')
  const second = message(2, 'Pin received after reconnect')
  let pinned: (typeof first)[] = []
  let pinReads = 0
  let socket: WebSocketRoute | undefined
  await page.routeWebSocket('**/v1/ws', (connection) => {
    socket = connection
    connection.connectToServer()
  })
  await page.route('**/pinned', async (route) => {
    pinReads += 1
    await route.fulfill({
      json: {
        data: decodeURIComponent(route.request().url()).endsWith(
          `/rooms/${ROOM_ID}/pinned`,
        )
          ? pinned
          : [],
      },
    })
  })
  const publishPinTimelineEvent = () =>
    socket!.send(
      JSON.stringify({
        type: 'timeline.event',
        account_id: ACCOUNT_ID,
        payload: {
          ...message(3, ''),
          type: 'm.room.pinned_events',
          state_key: '',
          content: { pinned: pinned.map((event) => event.event_id) },
        },
      }),
    )
  const publishPinsChanged = () =>
    socket!.send(
      JSON.stringify({
        type: 'room_details.changed',
        account_id: ACCOUNT_ID,
        payload: { room_id: ROOM_ID, sources: ['pinned'] },
      }),
    )

  await signIn(page)
  await page.goto(ROOM_URL)
  await expectLive(page)
  await expect.poll(() => pinReads).toBe(1)
  const show = page.getByRole('button', { name: 'Show pinned messages' })
  const pins = page.locator('#timeline-pinned-messages')
  await expect(show).toBeHidden()
  pinned = [first]
  publishPinTimelineEvent()
  publishPinsChanged()
  await show.click()
  await expect(pins.getByText('First pin')).toBeVisible()
  expect(pinReads).toBe(2)

  pinned = [second]
  socket!.close({ code: 1012 })
  await expect(pins.getByText('Pin received after reconnect')).toBeVisible()
  await expect(pins.getByText('First pin')).toBeHidden()

  const switchRoom = async (url: string) => {
    const rooms = page.getByRole('link', { name: 'Rooms', exact: true })
    if (await rooms.isVisible()) await rooms.click()
    await page.locator(`a.room-link[href="${url}"]`).click()
  }
  await switchRoom(
    appUrl(`/${ACCOUNT_ID}/rooms/${encodeURIComponent('!long:hs')}`),
  )
  await expect(page.getByText('only in the second room')).toBeVisible()
  await expect(pins).toBeHidden()
  await expect(
    page.getByRole('button', { name: /^(Show|Hide) pinned messages$/ }),
  ).toBeHidden()
  await switchRoom(ROOM_URL)
  await expect(show).toBeVisible()
  await expect(pins).toBeHidden()
  await show.click()
  await expect(pins.getByText('Pin received after reconnect')).toBeVisible()

  pinned = []
  publishPinsChanged()
  await expect(pins).toBeHidden()
  await expect(show).toBeHidden()
  pinned = [{ ...message(4, ''), type: 'm.sticker' }]
  publishPinsChanged()
  await expect(show).toBeVisible()
  await expect(pins).toBeHidden()
  await show.click()
  await expect(pins.getByText('Sticker', { exact: true })).toBeVisible()
  await expect(
    pins.getByRole('link', { name: /^Jump to message from .+\. Sticker$/ }),
  ).toBeVisible()
})

test('a pinned message refreshes in both views when its plaintext arrives', async ({
  page,
}) => {
  const plaintext = message(1, 'Recovered pinned message')
  const encrypted = encryptedMessage(plaintext)
  let current: typeof encrypted | typeof plaintext = encrypted
  let pinReads = 0
  let socket: WebSocketRoute | undefined
  await page.routeWebSocket('**/v1/ws', (connection) => {
    socket = connection
    connection.connectToServer()
  })
  await page.route('**/pinned', (route) => {
    pinReads += 1
    return route.fulfill({ json: { data: [current] } })
  })
  await signIn(page)
  await page.goto(ROOM_URL)
  await expectLive(page)
  await page.getByRole('button', { name: 'Show pinned messages' }).click()
  const pins = page.locator('#timeline-pinned-messages')
  await expect(pins.getByText('Message could not be decrypted')).toBeVisible()

  await page.getByRole('button', { name: 'Open room information' }).click()
  const info = page.getByRole('complementary', { name: 'Room information' })
  const infoPins = info.getByRole('region', { name: 'Pinned messages' })
  await expect(
    infoPins.getByText('Message could not be decrypted'),
  ).toBeVisible()
  await expect.poll(() => pinReads).toBe(2)

  current = plaintext
  socket!.send(
    JSON.stringify({
      type: 'timeline.event',
      account_id: ACCOUNT_ID,
      payload: {
        ...message(2, ''),
        type: 'm.room.redaction',
        content: { redacts: '$unrelated:hs' },
      },
    }),
  )
  socket!.send(
    JSON.stringify({
      type: 'timeline.event_decrypted',
      account_id: ACCOUNT_ID,
      payload: {
        room_id: ROOM_ID,
        event_id: plaintext.event_id,
        arrival_order: plaintext.arrival_order,
      },
    }),
  )
  await expect(infoPins.getByText(plaintext.body)).toBeVisible()
  expect(pinReads).toBe(3)
  await info.getByRole('button', { name: 'Close', exact: true }).click()
  await expect(pins.getByText(plaintext.body)).toBeVisible()
})

test('a successful decryption retry refreshes pins without a live frame', async ({
  page,
}) => {
  const retry = Promise.withResolvers<void>()
  const plaintext = message(1, 'Pin recovered by the decryption retry')
  const encrypted = encryptedMessage(plaintext)
  let current: typeof encrypted | typeof plaintext = encrypted
  await page.route('**/pinned', (route) =>
    route.fulfill({ json: { data: [current] } }),
  )
  await page.route('**/timeline?*', (route) =>
    route.fulfill({ json: { data: { events: [current], next_cursor: null } } }),
  )
  await page.route('**/utds/redecrypt', async (route) => {
    await retry.promise
    await route.fulfill({ json: { data: { decrypted: 1 } } })
  })
  try {
    await signIn(page)
    await Promise.all([
      page.waitForRequest('**/utds/redecrypt'),
      page.goto(ROOM_URL),
    ])
    await page.getByRole('button', { name: 'Show pinned messages' }).click()
    const pins = page.locator('#timeline-pinned-messages')
    await expect(pins.getByText('Message could not be decrypted')).toBeVisible()
    current = plaintext
    retry.resolve()
    await expect(pins.getByText(plaintext.body)).toBeVisible()
  } finally {
    retry.resolve()
  }
})

test('opening room information during the initial pin read queues a refresh', async ({
  page,
}) => {
  const initialRead = Promise.withResolvers<void>()
  const pin = message(1, 'Pin synced while the first response was pending')
  let pinReads = 0
  await page.route('**/pinned', async (route) => {
    const initial = ++pinReads === 1
    if (initial) await initialRead.promise
    await route.fulfill({ json: { data: initial ? [] : [pin] } })
  })
  try {
    await signIn(page)
    await page.goto(ROOM_URL)
    await expect.poll(() => pinReads).toBe(1)

    await Promise.all([
      page.waitForRequest((req) =>
        new URL(req.url()).pathname.endsWith('/space/parents'),
      ),
      page.getByRole('button', { name: 'Open room information' }).click(),
    ])
    const info = page.getByRole('complementary', { name: 'Room information' })
    const infoPins = info.getByRole('region', { name: 'Pinned messages' })
    await expect(infoPins.getByText('Loading pinned messages…')).toBeVisible()
    initialRead.resolve()
    await expect(infoPins.getByText(pin.body)).toBeVisible()
    expect(pinReads).toBe(2)
  } finally {
    initialRead.resolve()
  }
})
