import { expect, test } from '@playwright/test'
import { ACCOUNT_ID, ROOM_ID, ROOM_URL, openRoom, signIn } from './helpers'

/**
 * Media rendering end to end (ADR 0064, M-W8). The seed timeline carries one
 * `m.image` pointing at `mxc://hs/e2eimg`, which the mock media route serves as
 * a real PNG behind the bearer guard. This proves in a real browser what jsdom
 * cannot: fetch with an `Authorization` header → `Blob` → `createObjectURL` →
 * an `<img>` the browser actually decodes, plus the lightbox interaction.
 */
test('an inline image loads through the media proxy as a blob url', async ({
  page,
}) => {
  await openRoom(page)

  const img = page.locator('.media-image img').first()
  await expect(img).toHaveAttribute('src', /^blob:/)
  // The browser decoded real bytes, so the image has intrinsic dimensions.
  await expect
    .poll(() => img.evaluate((el: HTMLImageElement) => el.naturalWidth))
    .toBeGreaterThan(0)
})

test('clicking an inline image opens a lightbox that closes on Escape', async ({
  page,
}) => {
  await openRoom(page)

  await page.locator('.media-image img').first().click()
  const dialog = page.getByRole('dialog')
  await expect(dialog).toBeVisible()
  await expect(dialog.locator('img')).toHaveAttribute('src', /^blob:/)

  await page.keyboard.press('Escape')
  await expect(dialog).toBeHidden()
})

for (const format of ['attachment', 'formatted body'] as const) {
  test(`a full-size image without dimensions fits its timeline thumbnail (${format})`, async ({
    page,
    hasTouch,
  }) => {
    const filename = 'bridged-photo.png'
    const url = 'mxc://hs/bridged-photo'
    const pngBase64 = await page.evaluate(() => {
      const canvas = document.createElement('canvas')
      canvas.width = 800
      canvas.height = 1200
      const context = canvas.getContext('2d')!
      context.fillRect(0, 0, canvas.width, canvas.height)
      return canvas.toDataURL('image/png').split(',')[1]
    })
    const content =
      format === 'attachment'
        ? { msgtype: 'm.image', body: filename, url }
        : {
            msgtype: 'm.text',
            body: filename,
            format: 'org.matrix.custom.html',
            formatted_body: `<img src="${url}" alt="${filename}">`,
          }
    await page.route(/\/rooms\/[^/]+\/timeline(\?|$)/, (route) =>
      route.fulfill({
        json: {
          data: {
            next_cursor: null,
            events: [
              {
                account_id: ACCOUNT_ID,
                room_id: ROOM_ID,
                event_id: '$bridged-photo',
                sender: '@alice:hs',
                origin_ts: Date.now(),
                arrival_order: 1,
                type: 'm.room.message',
                body: filename,
                content,
                redacted: false,
              },
            ],
          },
        },
      }),
    )
    await page.route('**/v1/media/*/hs/bridged-photo/thumbnail?**', (route) =>
      route.fulfill({ status: 404 }),
    )
    await page.route('**/v1/media/*/hs/bridged-photo', (route) =>
      route.fulfill({
        contentType: 'image/png',
        body: Buffer.from(pngBase64, 'base64'),
      }),
    )
    await signIn(page)
    await page.goto(ROOM_URL)

    const image = page.getByRole('img', { name: filename, exact: true })
    // Prove the timeline decoded the full-size bytes and lays them out at the
    // same scale in both axes.
    await expect
      .poll(() => image.evaluate((el: HTMLImageElement) => el.naturalHeight))
      .toBe(1200)
    const thumbnail = (await image.boundingBox())!
    expect(thumbnail.height).toBeCloseTo(320, 0)
    expect(thumbnail.width).toBeCloseTo(thumbnail.height * (800 / 1200), 0)

    const open = page.getByRole('button', { name: `Open image: ${filename}` })
    if (hasTouch) await open.tap()
    else await open.press('Enter')

    const dialog = page.getByRole('dialog', { name: filename })
    const fullSize = dialog.locator('.lightbox-image img')
    await expect
      .poll(() => fullSize.evaluate((el: HTMLImageElement) => el.naturalHeight))
      .toBe(1200)
    expect((await fullSize.boundingBox())!.height).toBeGreaterThan(320)

    await page.keyboard.press('Escape')
    await expect(dialog).toBeHidden()
    if (!hasTouch) await expect(open).toBeFocused()
  })
}
