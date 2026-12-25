import { expect, test } from '@playwright/test'
import {
  ACCOUNT_ID,
  appUrl,
  expectLive,
  expectRoomReady,
  ROOM_ID,
  ROOM_URL,
  signIn,
} from './helpers'

/**
 * A send that axon gave up waiting for (issue #1379). The row must not say the
 * message failed while the homeserver may still finish it, its controls must
 * fit on a phone, and the event itself must settle it.
 */
const SEND_URL = appUrl(
  `/v1/accounts/${ACCOUNT_ID}/rooms/${encodeURIComponent(ROOM_ID)}/send`,
)

// The mock keeps what a send adds to the room, for every later spec.
test.afterEach(async ({ page }) => {
  await page.unrouteAll({ behavior: 'ignoreErrors' })
  await page.request.post('/__e2e/reset-timeline')
})

test('a timed-out send waits for its event, which replaces it', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 360, height: 740 })
  await page.route(/\/rooms\/[^/]+\/send$/, (route) =>
    route.fulfill({
      status: 504,
      json: { error: { code: 'gateway_timeout', message: 'send timed out' } },
    }),
  )
  await page.goto(ROOM_URL)
  await expectRoomReady(page)
  await expectLive(page)

  const body = 'did this one arrive?'
  await page.getByRole('textbox', { name: /^Message/ }).fill(body)
  await page.getByRole('button', { name: 'Send', exact: true }).click()

  const row = page.locator('.event-row', { hasText: body })
  const status = row.locator('.local-echo-status')
  await expect(status).toContainText('May not have been sent.')
  await expect(page.getByText('Failed to send')).toHaveCount(0)
  for (const name of ['Discard', 'Send again anyway']) {
    await expect(row.getByRole('button', { name })).toBeInViewport({ ratio: 1 })
  }

  // The homeserver finishes it after all. `page.request` is not routed.
  const landed = await page.request.post(SEND_URL, { data: { body } })
  expect(landed.ok()).toBe(true)

  await expect(status).toHaveCount(0)
  await expect(row).toHaveCount(1)
})
