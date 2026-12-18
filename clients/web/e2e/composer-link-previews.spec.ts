import { expect, test, type Page } from '@playwright/test'
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { ACCOUNT_ID, ROOM_ID, ROOM_URL, expectLive, signIn } from './helpers'

/**
 * Composer link previews in a browser (ADR 0132): no device source, so a
 * card offers the homeserver, which is asked from its button, or on its own
 * when the user chose `homeserver-auto` (§ 2, as amended). Covers
 * what jsdom cannot: the thumbnail bytes on the upload, the card's image,
 * and the strip's fit at phone width.
 */

// Deterministic 480×270 raster, the same fixture as the timeline cards.
const PNG = readFileSync(
  new URL('./fixtures/link-preview.png', import.meta.url),
)
const LINK = 'https://news.example.org/story'
const THUMBNAIL_ID = '44444444-4444-4444-8444-444444444444'

/**
 * What the mock server staged. Its record, not a route handler's: Playwright
 * hands a WebKit route an empty body for a `File` upload (measured: 0 bytes
 * under webkit-desktop, all 1,008 under chromium).
 */
async function staged(page: Page) {
  const res = await page.request.get('/__e2e/uploads')
  return (
    (await res.json()) as {
      data: { kind: string; content_type: string | null; sha1: string }[]
    }
  ).data
}

async function routePreviews(
  page: Page,
  setting: string | null = 'device+homeserver',
) {
  const generated: unknown[] = []
  const sent: Record<string, unknown>[] = []
  const external: string[] = []
  await page.context().route(/^https?:\/\/news\.example\.org\//, (route) => {
    external.push(route.request().url())
    return route.abort()
  })
  if (setting !== null)
    await page.addInitScript(
      (linkPreviews) =>
        localStorage.setItem(
          'axon.settings',
          JSON.stringify({ version: 1, linkPreviews }),
        ),
      setting,
    )
  await page.route(/\/link-previews\/generate$/, (route) => {
    generated.push(route.request().postDataJSON())
    return route.fulfill({
      json: {
        data: {
          status: 'ready',
          thumbnail_status: 'ready',
          image_expires_at: null,
          preview: {
            matched_url: LINK,
            title: 'A story with a long title that should stay on its card',
            description: 'What the homeserver read from the page.',
            site_name: 'Example News',
            image_upload_id: THUMBNAIL_ID,
          },
        },
      },
    })
  })
  await page.route(
    new RegExp(`/media/uploads/${THUMBNAIL_ID}/preview$`),
    (route) => route.fulfill({ contentType: 'image/png', body: PNG }),
  )
  await page.route(/\/rooms\/[^/]+\/send$/, (route) => {
    sent.push(route.request().postDataJSON() as Record<string, unknown>)
    return route.fulfill({
      json: { data: { event_id: `$sent-${sent.length}` } },
    })
  })
  return { generated, sent, external }
}

test('sending a multiline draft with a bare URL preserves its line breaks', async ({
  page,
}) => {
  const { sent } = await routePreviews(page)
  await page.route(/\/events\/(?:%24|\$)sent-1$/, (route) =>
    route.fulfill({
      json: {
        data: {
          account_id: ACCOUNT_ID,
          event_id: '$sent-1',
          room_id: ROOM_ID,
          sender: '@me:hs',
          origin_ts: Date.now(),
          type: 'm.room.message',
          body: sent[0].body,
          content: { msgtype: 'm.text', ...sent[0] },
          redacted: false,
          edited: false,
        },
      },
    }),
  )
  await signIn(page)
  await page.goto(ROOM_URL)
  await expectLive(page)

  const body = `First line\nSecond line\n${LINK}`
  const field = page.getByRole('textbox', { name: /^Message/ })
  await field.fill(body)
  await expect(field).toHaveValue(body)
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  await expect.poll(() => sent.length).toBe(1)
  expect(sent[0].body).toBe(body)

  const message = page.locator('[data-event-id="$sent-1"] .body-html')
  await expect(message.getByRole('link', { name: LINK })).toHaveAttribute(
    'href',
    LINK,
  )
  await expect.poll(() => message.innerText()).toBe(body)
})

test('a browser card asks the homeserver on request and survives a link label edit', async ({
  page,
}) => {
  const seen = await routePreviews(page)
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto(ROOM_URL)
  await expectLive(page)
  // The mock server outlives one run, so count from here.
  const before = (await staged(page)).length
  const field = page.getByRole('textbox', { name: /^Message/ })
  await field.fill(`read this ${LINK} `)

  const strip = page.getByRole('list', { name: 'Link previews to send' })
  const card = strip.getByRole('listitem')
  await expect(card).toContainText('news.example.org')
  await expect(card).toContainText('It will see the link')
  // Nothing is asked until the user does.
  await page.waitForTimeout(600)
  expect(seen.generated).toEqual([])

  await card.getByRole('button', { name: 'Try homeserver' }).click()
  await expect(card).toContainText('Example News')
  const image = card.locator('img')
  await expect
    .poll(() =>
      image.evaluate(
        (img: HTMLImageElement) => img.complete && img.naturalWidth > 0,
      ),
    )
    .toBe(true)
  expect(seen.generated).toEqual([{ url: LINK }])

  // The strip fits a phone: the card stays inside the viewport and the page
  // gains no sideways scroll.
  const box = (await card.boundingBox())!
  expect(box.x).toBeGreaterThanOrEqual(0)
  expect(box.x + box.width).toBeLessThanOrEqual(390)
  expect(
    await page.evaluate(
      () => document.documentElement.scrollWidth <= window.innerWidth,
    ),
  ).toBe(true)
  const thumbnail = (await image.boundingBox())!
  expect(thumbnail.height).toBeLessThanOrEqual(box.height)

  // Label the same URL and leave the closing parenthesis at the end of the draft.
  const labeledLink = `[A story](${LINK})`
  await field.fill(labeledLink)
  await expect(card).toContainText('Example News')
  await expect(image).toBeVisible()

  // At phone width Enter is a new line; Send sends.
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  await expect.poll(() => seen.sent.length).toBe(1)
  expect(seen.sent[0].body).toBe(labeledLink)
  expect(seen.generated).toEqual([{ url: LINK }])
  const [preview] = seen.sent[0].url_previews as Record<string, unknown>[]
  expect(preview).toEqual({
    matched_url: LINK,
    title: 'A story with a long title that should stay on its card',
    description: 'What the homeserver read from the page.',
    site_name: 'Example News',
    image_upload_id: expect.any(String),
  })
  // A fresh upload of the bytes read back, never the generated handle.
  expect(preview.image_upload_id).not.toBe(THUMBNAIL_ID)
  const uploads = (await staged(page)).slice(before)
  expect(uploads).toHaveLength(1)
  expect(uploads[0]).toMatchObject({
    kind: 'image',
    content_type: 'image/png',
    sha1: createHash('sha1').update(PNG).digest('hex'),
  })
  await expect(strip).toBeHidden()
  expect(seen.external).toEqual([])
})

test('a discarded card sends the "no previews" marker', async ({ page }) => {
  const seen = await routePreviews(page)
  await signIn(page)
  await page.goto(ROOM_URL)
  await expectLive(page)
  const field = page.getByRole('textbox', { name: /^Message/ })
  await field.fill(`read this ${LINK} `)
  await page
    .getByRole('button', { name: 'Remove the preview of news.example.org' })
    .click()
  await expect(
    page.getByRole('list', { name: 'Link previews to send' }),
  ).toBeHidden()
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  await expect.poll(() => seen.sent.length).toBe(1)
  expect(seen.sent[0].url_previews).toEqual([])
  expect(seen.generated).toEqual([])
  expect(seen.external).toEqual([])
})

test('a browser that never chose starts with cards that ask first', async ({
  page,
}) => {
  const seen = await routePreviews(page, null)
  await signIn(page)
  await page.goto(ROOM_URL)
  await expectLive(page)
  const field = page.getByRole('textbox', { name: /^Message/ })
  await field.fill(`read this ${LINK} `)
  const card = page
    .getByRole('list', { name: 'Link previews to send' })
    .getByRole('listitem')
  await expect(
    card.getByRole('button', { name: 'Try homeserver' }),
  ).toBeVisible()
  await page.waitForTimeout(600)
  expect(seen.generated).toEqual([])

  // Sent without a tap: no choice was made, so the field is left out and
  // recipients stay free to preview, as with previews off.
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  await expect.poll(() => seen.sent.length).toBe(1)
  expect(seen.sent[0]).not.toHaveProperty('url_previews')
  expect(seen.generated).toEqual([])
})

test('a link typed last and sent with nothing after it leaves the field out', async ({
  page,
}) => {
  const seen = await routePreviews(page, null)
  await signIn(page)
  await page.goto(ROOM_URL)
  await expectLive(page)
  const field = page.getByRole('textbox', { name: /^Message/ })
  // No whitespace follows the link, so it never gets a card: no choice.
  await field.pressSequentially(`read this ${LINK}`)
  await expect(
    page.getByRole('list', { name: 'Link previews to send' }),
  ).toHaveCount(0)
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  await expect.poll(() => seen.sent.length).toBe(1)
  expect(seen.sent[0]).not.toHaveProperty('url_previews')
  expect(seen.generated).toEqual([])
})

test('homeserver-auto asks the homeserver with no tap, and sends the card', async ({
  page,
}) => {
  const seen = await routePreviews(page, 'homeserver-auto')
  await signIn(page)
  await page.goto(ROOM_URL)
  await expectLive(page)
  const field = page.getByRole('textbox', { name: /^Message/ })
  // Typed a character at a time: nothing is asked while the link is unfinished.
  await field.pressSequentially(`read this ${LINK}`)
  await page.waitForTimeout(600)
  expect(seen.generated).toEqual([])
  await field.press(' ')

  const card = page
    .getByRole('list', { name: 'Link previews to send' })
    .getByRole('listitem')
  await expect(card).toContainText('Example News')
  await expect(
    card.getByRole('button', { name: 'Try homeserver' }),
  ).toHaveCount(0)
  expect(seen.generated).toEqual([{ url: LINK }])

  await page.getByRole('button', { name: 'Send', exact: true }).click()
  await expect.poll(() => seen.sent.length).toBe(1)
  expect(seen.sent[0].url_previews).toEqual([
    expect.objectContaining({ matched_url: LINK, site_name: 'Example News' }),
  ])
  expect(seen.generated).toEqual([{ url: LINK }])
  expect(seen.external).toEqual([])
})
