import { expect, test } from '@playwright/test'
import { expectRoomReady, openRoom, ROOM_URL, signIn } from './helpers'

/**
 * The state-events control moved from the room header into Settings, which
 * makes it a *persisted preference* rather than per-room view state, and became
 * a three-way tier (ADR 0083). Persistence through real `localStorage` and a
 * reload is the part unit tests (which inject an in-memory store) cannot prove.
 */
test.describe.configure({ mode: 'serial' })

test('the room header no longer carries a state-events checkbox', async ({
  page,
}) => {
  await openRoom(page)

  await expect(page.getByLabel('State events')).toHaveCount(0)
  await expect(page.getByRole('button', { name: 'Jump' })).toBeVisible()
})

test('the three state-event tiers filter the timeline, and survive a reload', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto(ROOM_URL)
  await expectRoomReady(page)

  // The default tier renders the seeded join as a notice and hides the seeded
  // topic change (ADR 0083).
  await expect(page.locator('.event-row.state-event')).toHaveCount(1)
  await expect(page.getByText('@me joined the room')).toBeVisible()

  await page.goto('/settings/general')
  await expect(page.getByLabel('Membership and profile changes')).toBeChecked()
  await page.getByLabel('All state events').check()

  await page.goto(ROOM_URL)
  await expect(page.locator('.event-row.state-event')).toHaveCount(2)

  // The preference outlives the tab, unlike the checkbox it replaced.
  await page.reload()
  await expectRoomReady(page)
  await expect(page.locator('.event-row.state-event')).toHaveCount(2)

  await page.goto('/settings/general')
  await expect(page.getByLabel('All state events')).toBeChecked()
  await page.getByLabel('Hidden').check()

  await page.goto(ROOM_URL)
  await expect(page.locator('.event-row.state-event')).toHaveCount(0)
})

test('the timeline checkboxes render as checkboxes, not full-width text fields', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1100, height: 700 })
  await page.goto('/settings/general')

  // The global `input` rule sizes text fields (width: 100%, padded, bordered)
  // and only radios and checkboxes are exempt.
  const box = await page.getByLabel('Hide deleted messages').evaluate((el) => ({
    width: el.clientWidth,
    rowHeight: el.closest('.setting-row')!.clientHeight,
  }))
  expect(box.width).toBeLessThan(32)
  expect(box.rowHeight).toBeLessThan(40) // one line, not a wrapped label
})

// ADR 0148: four Settings pages, a tab row beside the room list on a wide
// screen and a menu on a phone. Layout is the part unit tests cannot see.
test('Settings → Accounts keeps the room list beside it, and the tabs move between pages', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto('/settings')

  const tabs = page.getByRole('navigation', { name: 'Settings' })
  await expect(tabs.getByRole('link', { name: 'General' })).toHaveAttribute(
    'aria-current',
    'page',
  )
  await tabs.getByRole('link', { name: 'Accounts' }).click()
  await expect(page).toHaveURL(/\/settings\/accounts$/)
  await expect(page.getByRole('heading', { name: 'Add account' })).toBeVisible()
  await expect(page.locator('.shell-body')).toHaveClass(/mode-room-entry/)
  await expect(page.locator('.sidebar')).toBeVisible()

  await tabs.getByRole('link', { name: 'Advanced' }).click()
  await expect(page).toHaveURL(/\/settings\/advanced$/)
  await expect(page.getByRole('heading', { name: 'Debug' })).toBeVisible()

  await page.keyboard.press('Escape')
  await expect(page).toHaveURL(/\/$/)
})

test('the tab row stays inside the settings pane at the two-pane breakpoint', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 768, height: 800 })
  await page.goto('/settings/notifications')
  const tabs = page.getByRole('navigation', { name: 'Settings' })
  await expect(tabs).toBeVisible()

  const geometry = await page.evaluate(() => {
    const nav = document.querySelector<HTMLElement>('.settings-tabs')!
    const main = document.querySelector<HTMLElement>('.shell main')!
    return {
      navRight: nav.getBoundingClientRect().right,
      mainRight: main.getBoundingClientRect().right,
      pageOverflow:
        document.documentElement.scrollWidth -
        document.documentElement.clientWidth,
    }
  })
  // A row too wide for the pane scrolls itself; it never widens the page.
  expect(geometry.navRight).toBeLessThanOrEqual(geometry.mainRight + 1)
  expect(geometry.pageOverflow).toBeLessThanOrEqual(0)
})

test('narrow: Settings is a menu, and each page leads back to it', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/settings')

  const menu = page.getByRole('navigation', { name: 'Settings' })
  await expect(menu.getByRole('link')).toHaveCount(4)
  await expect(page.getByRole('heading', { name: 'Theme' })).toHaveCount(0)

  await menu.getByRole('link', { name: 'General' }).click()
  await expect(page).toHaveURL(/\/settings\/general$/)
  await expect(
    page.getByRole('heading', { level: 1, name: 'General' }),
  ).toBeVisible()
  await expect(page.getByRole('heading', { name: 'Theme' })).toBeVisible()

  // The browser's Back returns to the menu.
  await page.goBack()
  await expect(page).toHaveURL(/\/settings$/)
  await expect(menu.getByRole('link')).toHaveCount(4)

  // So does the page's own link.
  await menu.getByRole('link', { name: 'Notifications' }).click()
  // Not the top bar's Settings link, which shares the name.
  await page.locator('.settings-back-link').click()
  await expect(page).toHaveURL(/\/settings$/)
  await expect(menu.getByRole('link')).toHaveCount(4)
})

// On a phone a Settings page scrolls itself, so a pane reused from one page to
// the next would carry its offset across. Through the menu it cannot, because
// the pane stops scrolling there. A link straight from one page to another
// can: ADR 0148 step 3 adds one (Notifications' badge note to General's
// Install app panel), and the anchor added below stands in for it.
test('narrow: each Settings page opens at its top, however far the last one was scrolled', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/settings/general')
  const pane = page.locator('.settings-back-pane')
  const scrollToBottom = () =>
    pane.evaluate((element) => {
      element.scrollTop = element.scrollHeight
      return element.scrollTop
    })
  const offset = () => pane.evaluate((element) => element.scrollTop)
  await expect(
    page.getByRole('heading', { level: 1, name: 'General' }),
  ).toBeVisible()
  expect(await scrollToBottom()).toBeGreaterThan(0)

  // Through the menu.
  await page.locator('.settings-back-link').click()
  await expect(page).toHaveURL(/\/settings$/)
  await page
    .getByRole('navigation', { name: 'Settings' })
    .getByRole('link', { name: 'Accounts' })
    .click()
  await expect(
    page.getByRole('heading', { level: 1, name: 'Accounts' }),
  ).toBeVisible()
  expect(await offset()).toBe(0)

  // Straight from one page to another.
  expect(await scrollToBottom()).toBeGreaterThan(0)
  await pane.evaluate((element) => {
    const link = document.createElement('a')
    link.href = '/settings/general'
    link.textContent = 'Straight to General'
    element.querySelector('.settings-page')!.append(link)
  })
  await page.getByRole('link', { name: 'Straight to General' }).click()
  await expect(
    page.getByRole('heading', { level: 1, name: 'General' }),
  ).toBeVisible()
  expect(await offset()).toBe(0)
})

test('account notifications are set per account and stay inside a phone screen', async ({
  page,
}) => {
  await signIn(page)
  // The mock keeps no write, so this keeps them, as a real server does.
  const both = (mode: string) => ({ encrypted: mode, unencrypted: mode })
  const kept = new Map<
    string,
    { defaults: object; all_disabled: boolean; keywords: string[] }
  >()
  await page.route('**/notification-settings', async (route) => {
    const url = route.request().url()
    const settings = kept.get(url) ?? {
      defaults: { group: both('all'), one_to_one: both('all') },
      all_disabled: false,
      keywords: [],
    }
    if (route.request().method() === 'PUT') {
      const change = route.request().postDataJSON() as Partial<
        typeof settings
      > & { add_keyword?: string; remove_keyword?: string }
      const { add_keyword: added, remove_keyword: removed } = change
      const others = settings.keywords.filter(
        (keyword) => keyword !== added && keyword !== removed,
      )
      kept.set(url, {
        defaults: { ...settings.defaults, ...change.defaults },
        all_disabled: change.all_disabled ?? settings.all_disabled,
        keywords: added === undefined ? others : [...others, added],
      })
    }
    await route.fulfill({ json: { data: kept.get(url) ?? settings } })
  })
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/settings/notifications')

  // The mock has two accounts, so each has a group of its own.
  const accounts = page.getByRole('group', { name: /^Notifications for/ })
  await expect(accounts).toHaveCount(2)
  const others = accounts
    .first()
    .getByRole('combobox', { name: 'All other rooms' })
  await expect(others).toHaveValue('all')

  // The two dropdowns start at the same edge and are equally wide.
  const boxes = await accounts
    .first()
    .getByRole('combobox')
    .evaluateAll((selects) =>
      selects.map((select) => {
        const { left, width } = select.getBoundingClientRect()
        return { left, width }
      }),
    )
  expect(boxes).toHaveLength(2)
  expect(boxes[1]).toEqual(boxes[0])

  const write = page.waitForRequest(
    (request) =>
      request.method() === 'PUT' &&
      request.url().endsWith('/notification-settings'),
  )
  await others.selectOption('mentions_and_keywords')
  expect((await write).postDataJSON()).toEqual({
    defaults: {
      group: {
        encrypted: 'mentions_and_keywords',
        unencrypted: 'mentions_and_keywords',
      },
    },
  })
  await expect(others).toBeEnabled()
  await expect(others).toHaveValue('mentions_and_keywords')

  // The note opens over the panel, inside the screen.
  const info = accounts
    .first()
    .getByRole('button', { name: 'About turning off notifications' })
  await info.click()
  const note = page.getByRole('note', { name: 'Turning off notifications' })
  await expect(note).toBeInViewport({ ratio: 1 })
  await note.getByRole('button', { name: 'Close' }).click()
  await expect(note).toHaveCount(0)

  const disable = accounts.first().getByLabel('Disable all notifications')
  await disable.check()
  await expect(disable).toBeEnabled()
  await expect(disable).toBeChecked()
  // The defaults change nothing while everything is off.
  await expect(others).toBeHidden()
  await disable.uncheck()
  await expect(others).toHaveValue('mentions_and_keywords')

  // One choice for every account writes to each of them.
  const all = page.getByRole('group', { name: 'All accounts' })
  await all.getByLabel('Rooms with two people').selectOption('all')
  await all.getByLabel('All other rooms').selectOption('mentions_and_keywords')
  for (const account of [accounts.first(), accounts.last()]) {
    await expect(account.getByLabel('All other rooms')).toHaveValue(
      'mentions_and_keywords',
    )
  }

  // A keyword as long as the server allows wraps inside its own row.
  const long = 'w'.repeat(100)
  const field = accounts.first().getByLabel('Add a keyword')
  for (const keyword of ['release notes', long]) {
    await field.fill(keyword)
    await field.press('Enter')
    await expect(
      accounts.first().getByRole('button', { name: `Remove ${keyword}` }),
    ).toBeEnabled()
    // Ready for the next one without another tap.
    await expect(field).toHaveValue('')
    await expect(field).toBeFocused()
  }
  // A finger needs more room than a mouse, and this button does not ask.
  if (await page.evaluate(() => matchMedia('(pointer: coarse)').matches)) {
    const target = (await accounts
      .first()
      .getByRole('button', { name: 'Remove release notes' })
      .boundingBox())!
    expect(target.width).toBeGreaterThanOrEqual(44)
    expect(target.height).toBeGreaterThanOrEqual(44)
  }
  await expect(accounts.last().getByRole('listitem')).toHaveCount(0)
  await all.getByLabel('Add a keyword to every account').fill('axon')
  await all.getByRole('button', { name: 'Add', exact: true }).click()
  await expect(all.getByLabel('Add a keyword to every account')).toHaveValue('')
  await expect(all.getByLabel('Add a keyword to every account')).toBeFocused()
  await expect(accounts.last().getByRole('listitem')).toHaveText(['axon×'])
  await expect(accounts.first().getByRole('listitem')).toHaveCount(3)
  await accounts
    .first()
    .getByRole('button', { name: 'Remove release notes' })
    .click()
  await expect(accounts.first().getByRole('listitem')).toHaveCount(2)
  await all.getByRole('button', { name: 'Remove axon from every' }).click()
  await expect(accounts.last().getByRole('listitem')).toHaveCount(0)
  await expect(accounts.first().getByRole('listitem')).toHaveCount(1)
  await all.getByLabel('Add a keyword to every account').fill('deploy')
  await all.getByRole('button', { name: 'Add', exact: true }).click()
  await expect(accounts.last().getByRole('listitem')).toHaveCount(1)
  await accounts.first().getByRole('button', { name: 'Remove all' }).click()
  await accounts.first().getByRole('button', { name: 'Confirm' }).click()
  await expect(accounts.first().getByRole('listitem')).toHaveCount(0)
  await expect(accounts.last().getByRole('listitem')).toHaveCount(1)
  await field.fill(long)
  await field.press('Enter')
  await expect(accounts.first().getByRole('listitem')).toHaveCount(1)
  // The question is open, and the long keyword in both lists, for the width
  // check below.
  await all.getByRole('button', { name: 'Remove all' }).click()
  await expect(all.getByRole('listitem')).toHaveCount(2)

  const overflow = await page.evaluate(
    () =>
      document.documentElement.scrollWidth -
      document.documentElement.clientWidth,
  )
  expect(overflow).toBeLessThanOrEqual(0)
})
