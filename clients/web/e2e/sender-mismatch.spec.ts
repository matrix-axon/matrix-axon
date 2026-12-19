import { expect, test } from '@playwright/test'
import { ACCOUNT_ID, ROOM_ID, ROOM_URL, signIn } from './helpers'

const WARNING = "Encrypted by another user's device, such as a bridge."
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

test('sender mismatch stays beside its message and fits the timeline', async ({
  page,
}) => {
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

  const original = page.locator('[data-event-id="$bridge"] .event-body')
  const quote = page.locator('[data-event-id="$reply"] .reply-context')
  const card = page.locator('.matrix-link-card')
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
})
