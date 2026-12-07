import { expect, test, type Page } from '@playwright/test'
import {
  ACCOUNT_ID,
  BASE_PATH,
  ROOM_ID,
  ROOM_URL,
  appUrl,
  shortcutForProject,
  signIn,
  storageKey,
  ignoreLateRouteErrors,
} from './helpers'

ignoreLateRouteErrors()

/**
 * Serving under a base path (ADR 0144 §§ 3-4, 8). Every case runs on both
 * lanes: at the root, where it pins today's behaviour, and on the prefixed
 * lane (`AXON_E2E_BASE_PATH=/axon`, `pnpm test:e2e:prefixed`), where the mock
 * serves a bundle relocated by `relocate-web.sh` and strips the prefix as the
 * server does.
 *
 * The mock answers both forms, as the server does, so a URL that lost its base
 * would still load. Each case therefore asserts the final URL keeps the base,
 * and that no document load happened where none should.
 */

/** A marker on `window` that only a document load clears. */
async function markDocument(page: Page): Promise<void> {
  await page.evaluate(() => {
    ;(window as unknown as { __axonDocument: number }).__axonDocument = 1
  })
}

async function sameDocument(page: Page): Promise<boolean> {
  return page.evaluate(
    () =>
      (window as unknown as { __axonDocument?: number }).__axonDocument === 1,
  )
}

/** Every path the address bar was given, through the History API or a load. */
async function recordAddresses(page: Page): Promise<void> {
  await page.addInitScript(() => {
    const seen: string[] = [location.pathname]
    ;(window as unknown as { __axonAddresses: string[] }).__axonAddresses = seen
    for (const name of ['pushState', 'replaceState'] as const) {
      const original = History.prototype[name]
      History.prototype[name] = function (this: History, ...args) {
        const result = original.apply(this, args)
        seen.push(location.pathname)
        return result
      }
    }
  })
}

async function addresses(page: Page): Promise<string[]> {
  return page.evaluate(
    () => (window as unknown as { __axonAddresses: string[] }).__axonAddresses,
  )
}

const pathOf = (page: Page) => new URL(page.url()).pathname

test('a deep link loads, and reloads, at its address under the base', async ({
  page,
}) => {
  await signIn(page)
  await page.goto(ROOM_URL)
  await expect(page.locator('.timeline')).toBeVisible()
  expect(pathOf(page)).toBe(ROOM_URL)

  await page.reload()
  await expect(page.locator('.timeline')).toBeVisible()
  expect(pathOf(page)).toBe(ROOM_URL)
})

test('an in-app link reaches its page without a document load', async ({
  page,
}) => {
  await signIn(page)
  await page.goto(ROOM_URL)
  await expect(page.locator('.timeline')).toBeVisible()
  await markDocument(page)

  await page.getByRole('link', { name: 'Settings' }).click()
  await expect(page).toHaveURL((url) => url.pathname === appUrl('/settings'))
  expect(await sameDocument(page)).toBe(true)

  // And back into a room from the list, the router's own click handling. The
  // narrow layout shows one pane at a time, so Settings has no list beside it:
  // the way back to the list is the header's home link, itself an in-app link.
  await page.getByRole('link', { name: 'axon', exact: true }).click()
  await expect(page).toHaveURL((url) => url.pathname === appUrl('/'))
  await expect(page.locator('a.room-link').first()).toBeVisible()
  expect(await sameDocument(page)).toBe(true)
  await page.locator('a.room-link').first().click()
  await expect(page.locator('.timeline')).toBeVisible()
  expect(pathOf(page).startsWith(appUrl(`/${ACCOUNT_ID}/rooms/`))).toBe(true)
  expect(await sameDocument(page)).toBe(true)
})

test('a page loaded outside the base is moved under it, keeping its query', async ({
  page,
}) => {
  test.skip(BASE_PATH === '', 'only the prefixed lane has an outside')
  await signIn(page)
  const outside = `/${ACCOUNT_ID}/rooms/${encodeURIComponent(ROOM_ID)}`
  await page.goto(`${outside}?via=hs#top`)
  await expect(page.locator('.timeline')).toBeVisible()
  const url = new URL(page.url())
  expect(url.pathname).toBe(ROOM_URL)
  expect(url.search).toBe('?via=hs')
  expect(url.hash).toBe('#top')
})

test('a mention pill for a user with a DM opens that room, never /rooms/dm', async ({
  page,
  request,
}) => {
  const friend = '@base-path-friend:hs'
  const dmRoomId = '!base-path-dm:hs'
  // The DM the pill should find: a direct room whose roster is exactly the
  // two of us, added to whatever the mock lists.
  await page.route(/\/v1\/rooms(\?|$)/, async (route) => {
    const response = await route.fetch()
    const body = await response.json()
    const template = body.data[0]
    body.data.push({
      ...template,
      account_id: ACCOUNT_ID,
      room_id: dmRoomId,
      name: null,
      is_direct: true,
      tags: [],
      last_activity_ts: 1,
    })
    await route.fulfill({ response, json: body })
  })
  await page.route(
    new RegExp(`/rooms/${encodeURIComponent(dmRoomId)}/members$`),
    (route) =>
      route.fulfill({
        json: {
          data: [
            { user_id: '@me:hs', membership: 'join' },
            { user_id: friend, membership: 'join' },
          ],
        },
      }),
  )
  const nonce = `base-path-pill-${Date.now()}`
  await request.post(
    `/v1/accounts/${ACCOUNT_ID}/rooms/${encodeURIComponent(ROOM_ID)}/send`,
    { data: { body: `${nonce} https://matrix.to/#/${friend}` } },
  )
  await recordAddresses(page)
  await signIn(page)
  await page.goto(ROOM_URL)
  const pill = page
    .locator('.event-row', { hasText: nonce })
    .locator('a.mention-pill')
  await expect(pill).toBeVisible()
  await expect(pill).toHaveAttribute(
    'href',
    appUrl(`/rooms/dm?user=${encodeURIComponent(friend)}`),
  )
  await markDocument(page)

  await pill.click()
  const dmUrl = appUrl(
    `/${encodeURIComponent(ACCOUNT_ID)}/rooms/${encodeURIComponent(dmRoomId)}`,
  )
  await expect(page).toHaveURL((url) => url.pathname === dmUrl)
  expect(await sameDocument(page)).toBe(true)
  const shown = await addresses(page)
  expect(shown).not.toContain(appUrl('/rooms/dm'))
  expect(shown).not.toContain('/rooms/dm')
})

test('a matrixLink launch for a joined room opens it under the base, once', async ({
  page,
}) => {
  // What the protocol handler in the manifest delivers (`./?matrixLink=%s`).
  await recordAddresses(page)
  await signIn(page)
  const link = `https://matrix.to/#/${ROOM_ID}?via=hs`
  await page.goto(appUrl(`/?matrixLink=${encodeURIComponent(link)}`))
  await expect(page.locator('.timeline')).toBeVisible()
  const url = new URL(page.url())
  expect(url.pathname).toBe(ROOM_URL)
  expect(url.search).toBe('')
  // Never the base twice, even for a moment (`/axon/axon/...` is NotFound).
  if (BASE_PATH !== '') {
    const doubled = `${BASE_PATH}${BASE_PATH}/`
    const shown = await addresses(page)
    expect(shown.filter((address) => address.startsWith(doubled))).toEqual([])
  }
})

test('an OAuth return lands on its stored returnTo, under the base', async ({
  page,
}) => {
  await page.addInitScript(
    ({ key, callback }) => {
      sessionStorage.setItem(
        key,
        JSON.stringify({
          state: 'state-return',
          codeVerifier: 'verifier-return',
          provider: 'google',
          redirectUri: `${window.location.origin}${callback}`,
          createdAt: Date.now(),
          returnTo: '/settings',
        }),
      )
    },
    {
      key: storageKey('axon.oauth.pending'),
      callback: appUrl('/oauth/callback'),
    },
  )
  await page.goto(appUrl('/oauth/callback?code=code-1&state=state-return'))
  await expect(page).toHaveURL((url) => url.pathname === appUrl('/settings'))
  await expect(page.getByRole('heading', { name: 'Settings' })).toBeVisible()
})

test('every request the page makes goes under the base', async ({
  page,
}, info) => {
  // The mock answers both forms, as the server does, so a URL that lost its
  // base would still be served. Only the request log shows it.
  const requested: string[] = []
  page.on('request', (request) => {
    const url = new URL(request.url())
    if (url.protocol.startsWith('http')) requested.push(url.pathname)
  })
  await signIn(page)
  await page.goto(ROOM_URL)
  await expect(page.locator('.timeline')).toBeVisible()

  // The emoji data, fetched by the picker from beside the bundle.
  const input = page.locator('.room-stream .composer textarea')
  await input.focus()
  await input.press(
    `${shortcutForProject(info.project.name, 'Control', 'Meta')}+;`,
  )
  const dialog = page.getByRole('dialog', { name: 'Emoji picker' })
  await expect(
    dialog.locator('emoji-picker').getByRole('menuitem').first(),
  ).toBeVisible()
  // The update check, which reads the manifest beside the bundle.
  await expect
    .poll(() => requested.some((path) => path.endsWith('/version.json')))
    .toBe(true)

  for (const name of [
    '/assets/',
    '/emoji-picker-data-en.json',
    '/version.json',
    '/v1/',
  ]) {
    expect(
      requested.some((path) => path.startsWith(appUrl(name))),
      `${name} requested under the base`,
    ).toBe(true)
  }
  const outside = requested.filter((path) => !path.startsWith(appUrl('/')))
  expect(outside).toEqual([])
})

test('the web manifest resolves to this instance, and to / at the root', async ({
  page,
  browserName,
}) => {
  await page.goto(appUrl('/'))
  const resolved = await page.evaluate(async () => {
    const link = document.querySelector<HTMLLinkElement>('link[rel=manifest]')!
    const manifest = await (await fetch(link.href)).json()
    const start = new URL(manifest.start_url, link.href)
    return {
      // The manifest spec's rule: an `id` resolves against the *origin* of
      // `start_url`, and an absent one is `start_url` itself.
      id:
        manifest.id === undefined
          ? start.href
          : new URL(manifest.id, start.origin).href,
      start: start.href,
      scope: new URL(manifest.scope, link.href).href,
      icon: new URL(manifest.icons[0].src, link.href).href,
      handler: new URL(manifest.protocol_handlers[0].url, link.href).href,
    }
  })
  const origin = new URL(page.url()).origin
  const home = `${origin}${appUrl('/')}`
  // At the root, exactly the identity an installed PWA already has: the old
  // `"id": "/"` resolved to the origin root too.
  expect(resolved).toEqual({
    id: home,
    start: home,
    scope: home,
    icon: `${home}icon-152.png`,
    handler: `${home}?matrixLink=%s`,
  })

  if (browserName === 'chromium') {
    // And the id the browser itself computes, not our reading of the spec.
    const cdp = await page.context().newCDPSession(page)
    const { manifest } = await cdp.send('Page.getAppManifest')
    expect(manifest?.id).toBe(home)
  }
})
