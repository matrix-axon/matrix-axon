import { expect, test, type Page } from '@playwright/test'
import { ACCOUNT_ID, expectLive, signIn } from './helpers'

const ROOT = '!space-one:hs'
const INTERMEDIARY = '!discovered-1:e2e.test'
const LEAF = '!long:hs'
const KNOCKABLE = '!knockable:e2e.test'
const INVITED = '!invited:e2e.test'
const ROOT_URL = `/${ACCOUNT_ID}/rooms/${encodeURIComponent(ROOT)}`

async function openSpaceInfo(page: Page) {
  await page.goto(ROOT_URL)
  await page
    .getByRole('button', { name: 'Open room information' })
    .first()
    .click()
  const panel = page.getByRole('complementary', { name: 'Room information' })
  await expect(panel).toBeVisible()
  return panel
}

const link = (
  parent_room_id: string,
  child_room_id: string,
  joined: boolean,
) => ({
  parent_room_id,
  child_room_id,
  joined,
  origin_ts: 1,
  suggested: false,
})

const summary = (name: string, room_type?: string, join_rule = 'public') => ({
  name,
  room_type,
  join_rule,
  source: 'hierarchy',
  status: 'available',
  observed_at: Date.now(),
  expires_at: Date.now() + 60_000,
  withheld: [],
})

test('browses through an unjoined space and opens its joined room', async ({
  page,
}) => {
  const browseRequests: string[] = []
  const hierarchyRequests: string[] = []
  const roomEntries: string[] = []
  let discovered = false
  let discoveryReads = 0
  await page.route('**/spaces/discovered?*', (route) => {
    discoveryReads += 1
    return route.fulfill({
      json: {
        data: {
          memberships: discovered
            ? [
                {
                  space_id: ROOT,
                  room_id: LEAF,
                  expires_at: Date.now() + 60_000,
                },
              ]
            : [],
        },
      },
    })
  })
  page.on('request', (request) => {
    const path = new URL(request.url()).pathname
    if (path.endsWith('/space/hierarchy')) hierarchyRequests.push(path)
    if (/\/rooms\/(join|knock)$/.test(path)) roomEntries.push(path)
  })
  const started = Date.now()
  const complete = {
    state: 'idle',
    outcome: 'complete',
    support: 'supported',
    started_at: started,
    expires_at: started + 6 * 60 * 60 * 1000,
    pages: 1,
    rooms_cached: 2,
  }
  await page.route(/\/space\/browse(?:\?|$)/, (route) => {
    const method = route.request().method()
    const cursor = new URL(route.request().url()).searchParams.get('cursor')
    browseRequests.push(cursor ?? method)
    if (method === 'POST') {
      discovered = true
      return route.fulfill({ json: { data: complete } })
    }
    return route.fulfill({
      json: {
        data: {
          discovery: complete,
          links:
            cursor === null
              ? [
                  {
                    ...link(ROOT, INTERMEDIARY, false),
                    discovered: summary('Unjoined intermediary', 'm.space'),
                  },
                ]
              : [
                  link(INTERMEDIARY, LEAF, true),
                  link(INTERMEDIARY, ROOT, true),
                ],
          next_cursor: cursor === null ? 'more-browse' : null,
        },
      },
    })
  })

  await signIn(page)
  await page.goto('/')
  await expectLive(page)
  await expect.poll(() => discoveryReads).toBeGreaterThan(0)
  const before = discoveryReads
  await page.request.post('/__e2e/drop-sockets')
  await expect.poll(() => discoveryReads).toBeGreaterThan(before)
  expect(browseRequests).toEqual([])
  expect(hierarchyRequests).toEqual([])

  const panel = await openSpaceInfo(page)
  const browser = panel.getByRole('region', { name: 'Nested space browser' })
  const start = browser.getByRole('button', { name: 'Browse subspaces' })
  await expect(start).toBeVisible()
  expect(browseRequests).toEqual([])
  await start.click()
  await expect(
    browser.getByRole('button', { name: 'Browse Unjoined intermediary' }),
  ).toBeVisible()
  await browser
    .getByRole('button', { name: 'Browse Unjoined intermediary' })
    .click()
  const trail = browser.getByRole('navigation', { name: 'Space path' })
  await expect(trail.locator('[aria-current]')).toHaveText(
    'Unjoined intermediary',
  )
  await expect(trail.locator('[aria-current]')).toBeFocused()
  await browser
    .getByRole('button', { name: 'Load more browse results' })
    .click()
  await expect(
    browser.getByRole('button', { name: 'Browse E2E Space One' }),
  ).toHaveCount(0)
  const leaf = browser.getByRole('button', {
    name: 'Open A Room With A Name Far Too Long For The Sidebar',
    exact: true,
  })
  await expect(leaf).toBeVisible()
  expect(browseRequests).toEqual(['POST', 'GET', 'more-browse'])
  const beforeBrowseReconnect = discoveryReads
  await page.request.post('/__e2e/drop-sockets')
  await expect.poll(() => discoveryReads).toBeGreaterThan(beforeBrowseReconnect)
  await expect
    .poll(() => browseRequests)
    .toEqual(['POST', 'GET', 'more-browse', 'GET', 'more-browse'])
  expect(
    await panel.evaluate((node) => node.scrollWidth - node.clientWidth),
  ).toBeLessThanOrEqual(1)
  await leaf.click()
  await expect(page).toHaveURL(new RegExp(encodeURIComponent(LEAF) + '$'))
  expect(roomEntries).toEqual([])

  await page.goto('/')
  const picker = page.getByRole('region', { name: 'Spaces' })
  await picker
    .getByRole('button', { name: 'E2E Space One', exact: true })
    .click()
  await expect(
    page.getByRole('link', { name: /A Room With A Name/ }),
  ).toBeVisible()
})

test('keeps direct children on an older server', async ({ page }) => {
  await signIn(page)
  await page.route(/\/space\/browse(?:\?|$)/, (route) =>
    route.fulfill({ status: 404, body: 'Not Found' }),
  )
  const panel = await openSpaceInfo(page)
  await panel.getByRole('button', { name: 'Browse subspaces' }).click()
  await expect(
    panel.getByText('Nested browsing is unavailable on this Axon server.'),
  ).toBeVisible()
  await expect(
    panel.getByRole('button', { name: 'Child: E2E Room' }),
  ).toBeVisible()
})

test('keeps browse entry actions explicit and uses account-scoped invites', async ({
  page,
}) => {
  await signIn(page)
  await page.route('**/v1/invites', (route) =>
    route.fulfill({
      json: {
        data: [
          {
            account_id: ACCOUNT_ID,
            room_id: INVITED,
            name: 'Invited room',
            inviter: '@inviter:e2e.test',
            received_at: Date.now(),
          },
        ],
      },
    }),
  )
  const posted: unknown[] = []
  await page.route('**/rooms/knock', (route) => {
    posted.push(route.request().postDataJSON())
    return route.fulfill({ json: { data: { room_id: KNOCKABLE } } })
  })
  await page.route('**/rooms/join', (route) => {
    posted.push(route.request().postDataJSON())
    return route.fulfill({ json: { data: { room_id: INVITED } } })
  })
  const discovery = {
    state: 'idle',
    outcome: 'truncated',
    support: 'supported',
    pages: 1,
    rooms_cached: 2,
  }
  await page.route(/\/space\/browse(?:\?|$)/, (route) =>
    route.fulfill({
      json: {
        data:
          route.request().method() === 'POST'
            ? discovery
            : {
                discovery,
                links: [
                  {
                    ...link(ROOT, KNOCKABLE, false),
                    discovered: summary('Knockable room', undefined, 'knock'),
                  },
                  {
                    ...link(ROOT, INVITED, false),
                    discovered: summary('Invited room', undefined, 'invite'),
                  },
                ],
              },
      },
    }),
  )

  const panel = await openSpaceInfo(page)
  const browser = panel.getByRole('region', { name: 'Nested space browser' })
  await browser.getByRole('button', { name: 'Browse subspaces' }).click()
  await expect(
    browser.getByText('The space directory listed only part of this space'),
  ).toBeVisible()
  await expect(
    browser.getByRole('button', { name: 'Join Knockable room' }),
  ).toHaveCount(0)
  await browser.getByRole('button', { name: 'Knock on Knockable room' }).click()
  expect(posted).toEqual([])
  await page.getByRole('button', { name: 'Send knock' }).click()
  await expect(browser.getByText('Knock sent to Knockable room.')).toBeVisible()
  await expect(page).toHaveURL(new RegExp(encodeURIComponent(ROOT) + '$'))
  await browser
    .getByRole('button', { name: 'Accept invite to Invited room' })
    .click()
  await page.getByRole('button', { name: 'Accept and open' }).click()
  await expect(page).toHaveURL(new RegExp(encodeURIComponent(INVITED) + '$'))
  expect(posted).toEqual([
    { room_id_or_alias: KNOCKABLE, reason: null, server_names: ['e2e.test'] },
    { room_id_or_alias: INVITED },
  ])
})

test('reuses the direct child link routing hints to join a browsed space', async ({
  page,
}) => {
  await signIn(page)
  await page.route('**/space/hierarchy?*', async (route) => {
    const response = await route.fetch()
    const body = await response.json()
    for (const child of body.data.children) {
      if (child.room_id === INTERMEDIARY) child.via = ['route.e2e.test']
    }
    await route.fulfill({ response, json: body })
  })
  const posted: unknown[] = []
  await page.route('**/rooms/join', (route) => {
    posted.push(route.request().postDataJSON())
    return route.fulfill({ json: { data: { room_id: INTERMEDIARY } } })
  })
  const discovery = {
    state: 'idle',
    outcome: 'complete',
    support: 'supported',
    pages: 1,
    rooms_cached: 1,
  }
  await page.route(/\/space\/browse(?:\?|$)/, (route) =>
    route.fulfill({
      json: {
        data:
          route.request().method() === 'POST'
            ? discovery
            : {
                discovery,
                links: [
                  {
                    ...link(ROOT, INTERMEDIARY, false),
                    discovered: summary('Joinable Space', 'm.space'),
                  },
                ],
              },
      },
    }),
  )
  const panel = await openSpaceInfo(page)
  await expect(
    panel.getByRole('button', {
      name: 'Child: Discovered room 1',
      exact: true,
    }),
  ).toBeVisible()
  await panel.getByRole('button', { name: 'Browse subspaces' }).click()
  await panel.getByRole('button', { name: 'Join Joinable Space' }).click()
  expect(posted).toEqual([])
  await page.getByRole('button', { name: 'Join and open' }).click()
  await expect(page).toHaveURL(
    new RegExp(encodeURIComponent(INTERMEDIARY) + '$'),
  )
  expect(posted).toEqual([
    { room_id_or_alias: INTERMEDIARY, server_names: ['route.e2e.test'] },
  ])
})

async function seedRailBrowse(
  page: Page,
  extraLinks: Array<
    ReturnType<typeof link> & { discovered?: ReturnType<typeof summary> }
  > = [],
) {
  const requests: string[] = []
  const discovery = {
    state: 'idle',
    outcome: 'complete',
    support: 'supported',
    pages: 1,
    rooms_cached: 2 + extraLinks.length,
  }
  await page.route(/\/space\/browse(?:\?|$)/, (route) => {
    const method = route.request().method()
    requests.push(method)
    return route.fulfill({
      json: {
        data:
          method === 'POST'
            ? discovery
            : {
                discovery,
                links: [
                  {
                    ...link(ROOT, INTERMEDIARY, false),
                    discovered: summary('Unjoined intermediary', 'm.space'),
                  },
                  link(INTERMEDIARY, LEAF, true),
                  ...extraLinks,
                ],
              },
      },
    })
  })
  return requests
}

const originalRoomUrl = `/${ACCOUNT_ID}/rooms/${encodeURIComponent('!room:hs')}`

test('the space context menu browses without replacing the current room', async ({
  page,
}) => {
  const requests = await seedRailBrowse(page)
  await signIn(page)
  await page.setViewportSize({ width: 1280, height: 800 })
  await page.goto(originalRoomUrl)
  const space = page.getByRole('button', { name: 'E2E Space One', exact: true })
  await space.click({ button: 'right' })
  const menu = page.getByRole('menu', { name: 'Actions for E2E Space One' })
  const browseAction = menu.getByRole('menuitem', { name: 'Browse subspaces' })
  await expect(browseAction).toBeFocused()
  expect(requests).toEqual([])
  await page.keyboard.press('Escape')
  await expect(menu).toHaveCount(0)
  await expect(space).toBeFocused()
  await space.press('Shift+F10')
  await expect(browseAction).toBeFocused()
  await page.keyboard.press('Enter')

  const browser = page.getByRole('dialog', { name: 'Browse E2E Space One' })
  await expect(browser).toBeVisible()
  await expect(page).toHaveURL(originalRoomUrl)
  await expect(space).toHaveAttribute('aria-pressed', 'false')
  const browseChild = browser.getByRole('button', {
    name: 'Browse Unjoined intermediary',
  })
  await expect(browseChild).toBeVisible()
  expect(requests).toEqual(['POST', 'GET'])

  await browser
    .getByRole('button', { name: 'Join Unjoined intermediary' })
    .click()
  const confirmation = page.getByRole('dialog', {
    name: 'Join Unjoined intermediary',
  })
  const cancel = confirmation.getByRole('button', { name: 'Cancel' })
  await expect(cancel).toBeFocused()
  await page.keyboard.press('Tab')
  await expect(
    confirmation.getByRole('button', { name: 'Join and open' }),
  ).toBeFocused()
  await page.keyboard.press('Escape')
  await expect(confirmation).toHaveCount(0)
  await expect(browser).toBeVisible()

  await browseChild.click()
  await browser
    .getByRole('button', {
      name: 'Open A Room With A Name Far Too Long For The Sidebar',
    })
    .click()
  await expect(page).toHaveURL(new RegExp(encodeURIComponent(LEAF) + '$'))
  await expect(browser).toHaveCount(0)
})

test('a touch hold opens browsing, while movement and reorder mode cancel it', async ({
  page,
}) => {
  const requests = await seedRailBrowse(page)
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.clock.install()
  await page.goto('/')
  const space = page.getByRole('button', { name: 'E2E Space One', exact: true })
  await expect(space).toBeVisible()
  const pointer = {
    pointerId: 7,
    pointerType: 'touch',
    isPrimary: true,
    clientX: 10,
    clientY: 10,
  }
  const browser = page.getByRole('dialog', { name: 'Browse E2E Space One' })

  await space.dispatchEvent('pointerdown', pointer)
  await space.dispatchEvent('pointerup', pointer)
  await space.dispatchEvent('click', { detail: 1 })
  await expect(space).toHaveAttribute('aria-pressed', 'true')
  await page
    .getByRole('region', { name: 'Spaces' })
    .getByRole('button', { name: 'All rooms', exact: true })
    .click()
  await expect(space).toHaveAttribute('aria-pressed', 'false')

  await space.dispatchEvent('pointerdown', pointer)
  await space.dispatchEvent('contextmenu', { ...pointer, button: 0 })
  await space.dispatchEvent('pointermove', { ...pointer, clientX: 40 })
  await page.clock.runFor(600)
  await space.dispatchEvent('pointerup', pointer)
  await expect(browser).toHaveCount(0)
  await expect(
    page.getByRole('menu', { name: 'Actions for E2E Space One' }),
  ).toHaveCount(0)

  const reorder = page.getByRole('button', { name: 'Reorder spaces' })
  await reorder.click()
  await space.dispatchEvent('pointerdown', pointer)
  await page.clock.runFor(600)
  await space.dispatchEvent('pointerup', pointer)
  await expect(browser).toHaveCount(0)
  expect(requests).toEqual([])
  await page.getByRole('button', { name: 'Done reordering spaces' }).click()

  await space.dispatchEvent('pointerdown', pointer)
  await page.clock.runFor(600)
  await expect(browser).toBeVisible()
  await space.dispatchEvent('pointerup', pointer)
  await space.dispatchEvent('click', { detail: 1 })
  await expect(space).toHaveAttribute('aria-pressed', 'false')
  await expect(
    browser.getByRole('button', { name: 'Browse Unjoined intermediary' }),
  ).toBeVisible()
  expect(requests).toEqual(['POST', 'GET'])
  const bounds = await browser.locator('.overlay-panel').boundingBox()
  expect(bounds?.x).toBeGreaterThanOrEqual(0)
  expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(390)

  await browser.getByRole('button', { name: 'Close', exact: true }).click()
  await expect(browser).toHaveCount(0)
  await expect(space).toBeFocused()
  await space.click()
  await expect(space).toHaveAttribute('aria-pressed', 'true')
})

test('the mouse menu keeps direct children available on older servers', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1280, height: 800 })
  await page.route(/\/space\/browse(?:\?|$)/, (route) =>
    route.fulfill({ status: 404, body: 'Not Found' }),
  )
  const directReads: Array<string | null> = []
  page.on('request', (request) => {
    const url = new URL(request.url())
    if (url.pathname.endsWith('/space/hierarchy'))
      directReads.push(url.searchParams.get('enrich'))
  })
  await page.goto(originalRoomUrl)
  const root = page.getByRole('button', { name: 'E2E Space One', exact: true })
  await root.click({ button: 'right' })
  await page.getByRole('menuitem', { name: 'Browse subspaces' }).click()
  const browser = page.getByRole('dialog', { name: 'Browse E2E Space One' })
  const direct = browser.getByRole('region', { name: 'Direct children' })
  await expect(
    direct.getByRole('button', { name: 'E2E Room', exact: true }),
  ).toBeVisible()
  await expect(direct.getByRole('button')).toHaveCount(51)
  await direct
    .getByRole('button', { name: 'Load more direct children' })
    .click()
  await expect(direct.getByRole('button')).toHaveCount(101)
  expect(directReads).toEqual([null, null])
  await expect(page).toHaveURL(originalRoomUrl)
})

test('browse rows align actions beside names and wrap within a narrow panel', async ({
  page,
}) => {
  const longName = 'LongSpaceNameWithoutBreaks'.repeat(4)
  await seedRailBrowse(page, [
    link(ROOT, '!room:hs', true),
    {
      ...link(ROOT, '!long-name-space:hs', false),
      discovered: summary(longName, 'm.space', 'knock_restricted'),
    },
    {
      ...link(ROOT, '!invite-only:hs', false),
      discovered: summary('Private room', undefined, 'invite'),
    },
  ])
  await signIn(page)
  await page.setViewportSize({ width: 1280, height: 800 })
  await page.goto('/')
  await page
    .getByRole('button', { name: 'E2E Space One', exact: true })
    .click({ button: 'right' })
  await page.getByRole('menuitem', { name: 'Browse subspaces' }).click()
  const browser = page.getByRole('dialog', { name: 'Browse E2E Space One' })
  const name = browser.getByText('E2E Room', { exact: true })
  const open = browser.getByRole('button', { name: 'Open E2E Room' })
  await expect(open).toBeVisible()
  const nameBox = (await name.boundingBox())!
  const openBox = (await open.boundingBox())!
  expect(openBox.x).toBeGreaterThanOrEqual(nameBox.x + nameBox.width - 1)
  expect(openBox.y).toBeLessThan(nameBox.y + nameBox.height)
  await expect(browser.getByText('Joined', { exact: true })).toHaveCount(0)
  await expect(browser.getByText('Not joined', { exact: true })).toHaveCount(0)
  await expect(
    browser.getByText('Invite required', { exact: true }),
  ).toBeVisible()

  await page.setViewportSize({ width: 320, height: 720 })
  const row = browser
    .locator('.space-browse-child')
    .filter({ has: page.getByText(longName, { exact: true }) })
  for (const action of ['Browse', 'Join', 'Knock on']) {
    await expect(
      row.getByRole('button', { name: `${action} ${longName}` }),
    ).toBeVisible()
  }
  const bounds = await row.evaluate((node) => {
    const label = node.querySelector<HTMLElement>('.space-browse-name')!
    const actions = node.querySelector<HTMLElement>('.space-browse-actions')!
    const panel = node.closest<HTMLElement>('.overlay-panel')!
    const text = document.createRange()
    text.selectNodeContents(label.firstElementChild!)
    return {
      nameBottom: label.getBoundingClientRect().bottom,
      nameLines: text.getClientRects().length,
      actionsTop: actions.getBoundingClientRect().top,
      overflow: panel.scrollWidth - panel.clientWidth,
    }
  })
  expect(bounds.nameLines).toBeGreaterThan(1)
  expect(bounds.actionsTop).toBeGreaterThanOrEqual(bounds.nameBottom - 1)
  expect(bounds.overflow).toBeLessThanOrEqual(1)
})
