import { expect, test, type Locator } from '@playwright/test'
import { ACCOUNT_ID, appUrl, ROOM_ID, ROOM_URL, signIn } from './helpers'

const WARNING = "Encrypted by another user's device, such as a bridge."
const PREFERENCE = 'Use an icon for sender-mismatch warnings'
const LINK = 'https://matrix.to/#/!other%3Ahs/%24linked?via=hs'

function message(eventId: string, order: number, body: string) {
  return {
    account_id: ACCOUNT_ID,
    room_id: ROOM_ID,
    event_id: eventId,
    sender: '@other:hs',
    origin_ts: 1_800_000_000_000 + order * 1000,
    arrival_order: order,
    type: 'm.room.message',
    state_key: null,
    body,
    content: { msgtype: 'm.text', body },
    redacted: false,
    edited: false,
    reactions: null,
  }
}

test('sender mismatch stays beside its message and opens details in either style', async ({
  page,
}, testInfo) => {
  const activate = (button: Locator) =>
    testInfo.project.use.hasTouch ? button.tap() : button.click()
  const bridged = {
    ...message('$bridge', 1, 'Bridged message'),
    sender_trust: 'mismatched_sender',
  }
  const reply = {
    ...message('$reply', 2, `See ${LINK}`),
    relates_to: { 'm.in_reply_to': { event_id: bridged.event_id } },
  }
  const linked = {
    ...message('$linked', 3, 'Edited linked message'),
    room_id: '!other:hs',
    edited: true,
    sender_trust: 'unverified',
    sender_mismatch: true,
    source: 'homeserver',
  }
  await signIn(page)
  let bridgeReads = 0
  await page.route(/\/rooms\/[^/]+\/bridge$/, (route) => {
    bridgeReads += 1
    return route.fulfill({
      json: { data: { bridge_user_id: '@configured-bridge:hs' } },
    })
  })
  await page.route(/\/rooms\/[^/]+\/timeline(\?|$)/, (route) =>
    route.fulfill({
      json: { data: { events: [reply, bridged], next_cursor: null } },
    }),
  )
  await page.route(/\/rooms\/[^/]+\/events\/[^/]+$/, async (route) => {
    const id = decodeURIComponent(
      new URL(route.request().url()).pathname.split('/').at(-1) ?? '',
    )
    if (id === linked.event_id || id === bridged.event_id) {
      await route.fulfill({
        json: { data: id === linked.event_id ? linked : bridged },
      })
    } else {
      await route.fallback()
    }
  })
  await page.goto(ROOM_URL)

  const row = page.locator('[data-event-id="$bridge"]')
  const original = row.locator('.event-body')
  const quote = page.locator('[data-event-id="$reply"] .reply-context')
  const card = page.locator('.matrix-link-card-frame')
  await expect(original.getByText('Bridged message')).toBeVisible()
  await expect(quote.getByText('Bridged message')).toBeVisible()
  await expect(card.getByText('Edited linked message')).toBeVisible()
  for (const surface of [original, quote, card]) {
    const note = surface.getByRole('note')
    await expect(note).toHaveText(WARNING)
    await expect(note).toBeVisible()
    const fitsTimeline = await note.evaluate((element) => {
      const viewport = element.closest('.timeline')!.getBoundingClientRect()
      const range = document.createRange()
      range.selectNodeContents(element)
      return [...range.getClientRects()].every(
        (line) =>
          line.left >= viewport.left - 1 && line.right <= viewport.right + 1,
      )
    })
    expect(fitsTimeline).toBe(true)
  }
  expect(bridgeReads).toBe(0)

  const dialog = page.getByRole('dialog', { name: 'Encryption details' })
  for (const surface of [original, quote, card]) {
    const trigger = surface.getByRole('button', { name: WARNING })
    await expect(trigger).toHaveCSS('text-decoration-line', 'none')
    await activate(trigger)
    await expect(dialog.getByText('@other:hs', { exact: true })).toBeVisible()
    await expect(dialog.getByText('Unavailable for this message')).toBeVisible()
    await expect(
      dialog.getByText('Currently selected room bridge'),
    ).toBeVisible()
    await expect(dialog.getByText('@configured-bridge:hs')).toBeVisible()
    await expect(page).toHaveURL(new RegExp(`${ROOM_URL}$`))
    await dialog.getByRole('button', { name: 'Close' }).click()
    await expect(dialog).toHaveCount(0)
    await expect(trigger).toBeFocused()
  }

  const header = row.locator('.event-head')
  const icon = header.getByRole('button', { name: WARNING })
  const textWarning = original.getByRole('button', { name: WARNING })
  const popupSetting = dialog.getByRole('checkbox', { name: PREFERENCE })
  await activate(textWarning)
  await expect(popupSetting).not.toBeChecked()
  await popupSetting.check()
  await expect(popupSetting).toBeChecked()
  await expect(icon).toBeVisible()
  await expect(icon.locator('svg')).toBeVisible()
  await expect(original.getByRole('note')).toHaveCount(0)
  expect(
    await icon.evaluate((button) => {
      const note = button.parentElement!
      return (
        note.previousElementSibling?.matches('.event-sender') &&
        note.nextElementSibling?.matches('time, .event-time-copy')
      )
    }),
  ).toBe(true)
  await page.keyboard.press('Escape')
  await expect(dialog).toHaveCount(0)
  await expect(icon).toBeFocused()

  const settingsUrl = appUrl('/settings/advanced')
  const setting = page.getByRole('checkbox', { name: PREFERENCE })
  await page.goto(settingsUrl)
  await expect(setting).toBeChecked()
  await page.goto(ROOM_URL)
  await activate(icon)
  await expect(dialog.getByText('Unavailable for this message')).toBeVisible()
  await expect(popupSetting).toBeChecked()
  await popupSetting.uncheck()
  await expect(popupSetting).not.toBeChecked()
  await page.keyboard.press('Escape')
  await expect(dialog).toHaveCount(0)
  await expect(textWarning).toBeFocused()

  await page.goto(settingsUrl)
  await expect(setting).not.toBeChecked()
  await setting.check()

  await page.route(/\/v1\/search\?/, (route) =>
    route.fulfill({
      json: {
        data: {
          results: [{ event: bridged, score: 1 }],
          total: 1,
          next_cursor: null,
        },
      },
    }),
  )
  await page.goto(`${ROOM_URL}?search=all:true+Bridged`)
  const search = page.getByRole('dialog', { name: 'Search messages' })
  const searchWarning = search.getByRole('button', { name: WARNING })
  await activate(searchWarning)
  const close = dialog.getByRole('button', { name: 'Close' })
  await expect(close).toBeFocused()
  await page.keyboard.press('Tab')
  await expect(popupSetting).toBeFocused()
  await expect(popupSetting).toBeChecked()
  await page.keyboard.press('Tab')
  await expect(close).toBeFocused()
  await page.keyboard.press('Escape')
  await expect(dialog).toHaveCount(0)
  await expect(searchWarning).toBeFocused()
})
