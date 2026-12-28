import { expect, test, type Page, type WebSocketRoute } from '@playwright/test'
import { ACCOUNT_ID, signIn } from './helpers'

/**
 * The button that marks the shown rooms read (ADR 0153): where it sits, and
 * that a clear outlasts a reload (#105). Which rooms it sends is covered in
 * `RoomList.test.tsx`.
 */

const NAME = 'Mark shown rooms as read'

/** A server whose counts fall only when a room is marked read through it. */
async function serveUnreadRooms(page: Page): Promise<Set<string>> {
  const unread = new Set(['!a:hs', '!b:hs'])
  await page.route(
    (url) => url.pathname === '/v1/rooms',
    (route) =>
      route.fulfill({
        json: {
          data: ['!a:hs', '!b:hs', '!c:hs'].map((room_id, index) => ({
            account_id: ACCOUNT_ID,
            account_user_id: '@e2e:hs',
            room_id,
            name: `Room ${'ABC'[index]}`,
            last_activity_ts: index + 1,
            notification_count: unread.has(room_id) ? 3 : 0,
            highlight_count: 0,
          })),
        },
      }),
  )
  await page.route(
    (url) => url.pathname === '/v1/rooms/read',
    async (route) => {
      const { rooms } = route.request().postDataJSON() as {
        rooms: { account_id: string; room_id: string }[]
      }
      for (const room of rooms) unread.delete(room.room_id)
      await route.fulfill({
        json: { data: rooms.map((room) => ({ ...room, event_id: '$new' })) },
      })
    },
  )
  return unread
}

test('clears the unread rooms, and they stay read after a reload', async ({
  page,
}) => {
  await signIn(page)
  await serveUnreadRooms(page)
  await page.goto('/')
  const names = page.locator('.room-row .room-name')
  await expect(names).toHaveCount(3)
  const button = page.getByRole('button', { name: NAME })
  await expect(button).toHaveCount(0)

  await page.getByRole('button', { name: 'Unread', exact: true }).click()
  await expect(names).toHaveCount(2)

  // Just left of the Rooms menu, on its line, and inside the sidebar.
  const box = (await button.boundingBox())!
  const rooms = (await page.locator('.room-actions-menu').boundingBox())!
  expect(box.x + box.width).toBeLessThanOrEqual(rooms.x)
  expect(rooms.x - (box.x + box.width)).toBeLessThan(12)
  expect(
    Math.abs(box.y + box.height / 2 - (rooms.y + rooms.height / 2)),
  ).toBeLessThan(2)
  expect(box.x).toBeGreaterThanOrEqual(0)
  expect(rooms.x + rooms.width).toBeLessThanOrEqual(page.viewportSize()!.width)

  await button.click()
  const dialog = page.getByRole('dialog', { name: 'Mark 2 rooms as read?' })
  await dialog.getByRole('button', { name: 'Mark as read' }).click()
  await expect(names).toHaveCount(0)
  await expect(button).toHaveCount(0)
  await expect(page.locator('.room-actions-menu summary')).toBeFocused()

  await page.evaluate(() => location.reload())
  await expect(
    page.getByText('No rooms match the current filter.'),
  ).toBeVisible()
  await page.getByRole('button', { name: 'All rooms', exact: true }).click()
  await expect(names).toHaveCount(3)
  await expect(page.locator('.unread-count')).toHaveCount(0)
})

test("stops asking after Don't ask again, until Settings turns it back on", async ({
  page,
}) => {
  await signIn(page)
  const unread = await serveUnreadRooms(page)
  await page.goto('/')
  const button = page.getByRole('button', { name: NAME })
  const names = page.locator('.room-row .room-name')
  await page.getByRole('button', { name: 'Unread', exact: true }).click()
  await button.click()
  const dialog = page.getByRole('dialog', { name: 'Mark 2 rooms as read?' })
  await expect(dialog.getByRole('button', { name: 'Cancel' })).toBeFocused()
  await dialog.getByRole('checkbox', { name: "Don't ask again" }).check()
  await dialog.getByRole('button', { name: 'Mark as read' }).click()
  await expect(names).toHaveCount(0)

  // The choice outlasts a reload: the next press clears without a dialog.
  unread.add('!a:hs')
  await page.evaluate(() => location.reload())
  await expect(names).toHaveCount(1)
  await button.click()
  await expect(names).toHaveCount(0)
  await expect(page.getByRole('dialog')).toHaveCount(0)
  await expect(page.locator('.room-actions-menu summary')).toBeFocused()

  await page.goto('/settings/general')
  const ask = page.getByRole('checkbox', {
    name: 'Ask before marking shown rooms as read',
  })
  await expect(ask).not.toBeChecked()
  await ask.check()
  unread.add('!a:hs')
  await page.goto('/')
  await button.click()
  await expect(
    page.getByRole('dialog', { name: 'Mark 1 room as read?' }),
  ).toBeVisible()
})

test('"Mark all as read" clears a thread left unread in an opened room (#1671)', async ({
  page,
}) => {
  await signIn(page)
  const unread = await serveUnreadRooms(page)
  unread.delete('!b:hs')
  let socket: WebSocketRoute | undefined
  await page.routeWebSocket('**/v1/ws', (connection) => {
    socket = connection
  })
  const send = (type: string, payload: unknown) =>
    socket!.send(JSON.stringify({ type, account_id: ACCOUNT_ID, payload }))
  await page.goto('/')
  const row = page.locator('.room-row', { hasText: 'Room A' })
  const badge = row.locator('.unread-count')
  await expect(badge).toHaveText('3')
  await expect.poll(() => socket !== undefined).toBe(true)

  const threads = page.getByRole('button', { name: 'Unread threads, 1' })
  send('timeline.event', {
    account_id: ACCOUNT_ID,
    room_id: '!a:hs',
    event_id: '$reply',
    sender: '@bob:hs',
    origin_ts: Date.now(),
    arrival_order: 1_000,
    type: 'm.room.message',
    body: 'in the thread',
    content: { msgtype: 'm.text', body: 'in the thread' },
    relates_to: { rel_type: 'm.thread', event_id: '$root' },
  })
  await expect(threads).toBeVisible()

  // Opening the room does not read its thread, so neither indicator clears.
  await row.locator('a.room-link').click()
  await expect(page.locator('.composer textarea')).toBeVisible()
  // On a phone the open room replaces the list, and the badge with it.
  const back = page.getByRole('link', { name: 'Rooms', exact: true })
  if (await back.isVisible()) await back.click()
  await expect(badge).toHaveText('3')
  await expect(threads).toBeVisible()

  // Posting in the room makes the server's count zero, thread or no thread.
  send('unread_counts.changed', {
    room_id: '!a:hs',
    notification_count: 0,
    highlight_count: 0,
    unread_message_count: 0,
  })
  await expect(badge).toHaveCount(0)
  await expect(row).toBeVisible()
  await expect(threads).toBeVisible()

  // Within the app: a reload forgets the live thread.
  await page.evaluate(() => {
    history.pushState(null, '', '/settings/general')
    dispatchEvent(new PopStateEvent('popstate'))
  })
  await page.getByRole('button', { name: 'Mark all as read' }).click()
  await page
    .getByRole('dialog', { name: 'Mark 1 room as read?' })
    .getByRole('button', { name: 'Mark as read' })
    .click()
  await expect(page.getByText('Marked 1 room as read')).toBeVisible()
  await expect(threads).toHaveCount(0)
})
