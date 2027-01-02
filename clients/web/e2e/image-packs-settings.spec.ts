import { expect, test, type Page } from '@playwright/test'
import { signIn } from './helpers'

/**
 * Settings → Emoji & stickers (ADR 0156 § 7) in a real browser: the layout,
 * which unit tests cannot see, and a switch kept across a reload.
 */

const PACK_ROOM = '!packs:hs'
const LONG = 'w'.repeat(120)

/** A server that manages packs, keeping what is switched. */
async function servePacks(page: Page) {
  const enabled = new Set<string>()
  const pack = (room_id: string, state_key: string, change: object) => ({
    room_id,
    state_key,
    event_id: '$pack',
    event_type: 'm.room.image_pack',
    display_name: null,
    avatar_url: null,
    attribution: null,
    usage: ['emoticon', 'sticker'],
    image_count: 12,
    images: null,
    unusable_shortcodes: [],
    own: false,
    can_edit: false,
    partial: false,
    enabled: enabled.has(`${room_id} ${state_key}`),
    ...change,
  })
  await page.route('**/v1/capabilities', (route) =>
    route.fulfill({ json: { data: { image_pack_management: true } } }),
  )
  await page.route('**/image-packs', (route) =>
    route.fulfill({
      json: {
        data: {
          packs: [
            pack('!mine:hs', 'a', { own: true, display_name: 'Holiday' }),
            pack('!mine:hs', 'b', { own: true, display_name: 'Work' }),
            pack(PACK_ROOM, '', { display_name: LONG }),
          ],
          unavailable: [{ room_id: '!gone:hs', state_key: '', joined: false }],
          partial: false,
        },
      },
    }),
  )
  await page.route('**/image-packs/enabled', async (route) => {
    const body = route.request().postDataJSON() as {
      room_id: string
      state_key: string
      enabled: boolean
    }
    const key = `${body.room_id} ${body.state_key}`
    if (body.enabled) enabled.add(key)
    else enabled.delete(key)
    await route.fulfill({ json: { data: {} } })
  })
}

test('a pack is switched on for every room, and stays on after a reload', async ({
  page,
}) => {
  await servePacks(page)
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto('/settings')
  await page
    .getByRole('navigation', { name: 'Settings' })
    .getByRole('link', { name: 'Emoji & stickers' })
    .click()
  await expect(page).toHaveURL(/\/settings\/emoji$/)

  // The mock has two accounts, so the page starts with their names only.
  const account = page.getByRole('button', { name: 'Me @me:hs' })
  await expect(account).toBeVisible()
  await expect(page.getByRole('button', { name: /@other:hs/ })).toBeVisible()
  await expect(page.getByRole('table')).toHaveCount(0)
  await account.click()

  const box = page.getByRole('checkbox', { name: 'Use in all rooms Holiday' })
  const all = page.getByRole('checkbox', { name: 'Use in all rooms All packs' })
  await expect(box).not.toBeChecked()
  await box.focus()
  await page.keyboard.press('Space')
  await expect(box).toBeChecked()
  // Saving does not take the focus away.
  await expect(box).toBeFocused()
  await expect(all).toHaveJSProperty('indeterminate', true)

  await page.reload()
  await account.click()
  await expect(box).toBeChecked()
  await all.click()
  for (const each of await page.getByRole('checkbox').all()) {
    await expect(each).toBeChecked()
  }
  await expect(page.getByText('Saving…')).toHaveCount(0)
  await page.reload()
  await account.click()
  await expect(all).toBeChecked()

  await account.click()
  await expect(page.getByRole('table')).toBeHidden()
})

test('the current tab is in view when the row is too narrow for all of them', async ({
  page,
}) => {
  await servePacks(page)
  await signIn(page)
  await page.setViewportSize({ width: 768, height: 800 })
  await page.goto('/settings/advanced')
  const tabs = page.getByRole('navigation', { name: 'Settings' })
  await expect(tabs.getByRole('link')).toHaveCount(5)
  // Or there is nothing to scroll and this proves nothing.
  expect(
    await tabs.evaluate((nav) => nav.scrollWidth - nav.clientWidth),
  ).toBeGreaterThan(0)
  await expect
    .poll(() =>
      tabs.evaluate((nav) => {
        const row = nav.getBoundingClientRect()
        const tab = nav
          .querySelector('[aria-current="page"]')!
          .getBoundingClientRect()
        return tab.left >= row.left - 1 && tab.right <= row.right + 1
      }),
    )
    .toBe(true)
})

for (const width of [320, 390]) {
  test(`${width}px: both columns fit, whatever a pack is called`, async ({
    page,
  }) => {
    await servePacks(page)
    await signIn(page)
    await page.setViewportSize({ width, height: 844 })
    await page.goto('/settings/emoji')
    await page.getByRole('button', { name: 'Me @me:hs' }).click()
    await expect(page.getByText(LONG)).toBeVisible()

    // A panel wider than the screen would scroll the page sideways.
    expect(
      await page
        .locator('.settings-back-pane')
        .evaluate((pane) => pane.scrollWidth - pane.clientWidth),
    ).toBeLessThanOrEqual(0)
    const targets = await page
      .locator('.image-pack-check')
      .evaluateAll((labels) =>
        labels.map((label) => {
          const { left, right, width, height } = label.getBoundingClientRect()
          return { left, right, width, height }
        }),
      )
    expect(targets).toHaveLength(4)
    for (const target of targets) {
      // One column, on the screen, with room for a finger.
      expect(target.left).toBe(targets[0].left)
      expect(target.right).toBeLessThanOrEqual(width)
      expect(target.width).toBeGreaterThanOrEqual(44)
      expect(target.height).toBeGreaterThanOrEqual(44)
    }
  })
}
