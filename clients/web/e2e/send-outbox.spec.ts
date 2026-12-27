import { expect, test, type Page } from '@playwright/test'
import {
  appUrl,
  expectRoomReady,
  reloadFromInsidePage,
  ROOM_URL,
  storageKey,
} from './helpers'

const outboxDatabase = `${storageKey('axon-cache')}-send-outbox`

async function enableRecovery(page: Page) {
  await page.goto(appUrl('/settings/general'))
  await page.evaluate(
    (key) => localStorage.setItem(key, 'e2e-token'),
    storageKey('axon.token'),
  )
  await reloadFromInsidePage(page)
  const setting = page.getByRole('checkbox', {
    name: 'Recover unsent messages on this device',
  })
  await expect(setting).not.toBeChecked()
  await setting.click()
  await expect(setting).toBeChecked()
  await page.goto(ROOM_URL)
  await expectRoomReady(page)
}

async function compose(page: Page, body: string) {
  await page.getByRole('textbox', { name: /^Message/ }).fill(body)
  await page.getByRole('button', { name: 'Send', exact: true }).click()
}

test('an interrupted text send can be retried with its original transaction', async ({
  page,
}, info) => {
  // The first send starts before capabilities have returned an answer.
  await page.route('**/v1/capabilities', (route) =>
    route.abort('internetdisconnected'),
  )
  const ids: string[] = []
  await page.route('**/send-status/*', async (route) => {
    const request = route.request()
    if (request.method() === 'GET') return route.continue()
    ids.push(new URL(request.url()).pathname.split('/').at(-1)!)
    if (ids.length === 1) await route.abort('internetdisconnected')
    else await route.continue()
  })
  await enableRecovery(page)
  const body = `Recover this interrupted message (${info.project.name})`
  await compose(page, body)
  await expect.poll(() => ids.length).toBe(1)
  await reloadFromInsidePage(page)
  const retry = page.getByRole('button', { name: 'Retry', exact: true })
  await expect(retry).toBeVisible()
  await retry.click()
  await expect(retry).toHaveCount(0)
  await expect(page.getByText(body, { exact: true })).toHaveCount(1)
  expect(ids).toHaveLength(2)
  expect(ids[0]).toMatch(/^[\da-f-]{36}$/)
  expect(ids[1]).toBe(ids[0])
})

test('a send whose response was lost settles by receipt after reload', async ({
  page,
}, info) => {
  let canReadReceipt = false
  let posts = 0
  await page.route('**/send-status/*', async (route) => {
    if (route.request().method() === 'GET') {
      return canReadReceipt
        ? route.continue()
        : route.fulfill({
            status: 409,
            json: { error: { code: 'send_outcome_unconfirmed' } },
          })
    }
    posts += 1
    expect((await route.fetch()).ok()).toBe(true)
    await route.abort('connectionreset')
  })
  await enableRecovery(page)
  const body = `Accepted before the connection broke (${info.project.name})`
  await compose(page, body)
  await expect(page.getByText(/Delivery unconfirmed/)).toBeVisible()
  canReadReceipt = true
  await reloadFromInsidePage(page)
  await expect(page.getByText(body, { exact: true })).toHaveCount(1)
  await expect(page.getByText(/Delivery unconfirmed/)).toHaveCount(0)
  expect(posts).toBe(1)
})

test('an interrupted reply reopens in the original thread', async ({
  page,
}) => {
  const replies: string[] = []
  await page.route('**/send-status/*', async (route) => {
    if (route.request().method() === 'GET') return route.continue()
    replies.push(route.request().postDataJSON().message.thread_root)
    await route.abort('internetdisconnected')
  })
  await enableRecovery(page)
  await page.goto(`${ROOM_URL}?thread=%24seed-image%3Ahs`)
  const thread = page.getByRole('complementary', { name: 'Thread' })
  const body = 'Keep my reply in the original thread'
  await thread.getByRole('textbox', { name: 'Reply in thread' }).fill(body)
  await thread.getByRole('button', { name: 'Send', exact: true }).click()
  await expect.poll(() => replies).toEqual(['$seed-image:hs'])
  await reloadFromInsidePage(page)
  await page.getByRole('button', { name: /Review unsent replies/ }).click()
  await expect(thread.getByText(body, { exact: true })).toBeVisible()
  await expect(
    thread.getByRole('button', { name: 'Retry', exact: true }),
  ).toBeVisible()
  await expect(page.getByText(body, { exact: true })).toHaveCount(1)
})

test('a media send whose response was lost settles after reload', async ({
  page,
}, info) => {
  let canReadReceipt = false
  let posts = 0
  await page.route('**/send-media', async (route) => {
    posts += 1
    expect((await route.fetch()).ok()).toBe(true)
    await route.abort('connectionreset')
  })
  await page.route('**/send-media/status/*', (route) =>
    canReadReceipt
      ? route.continue()
      : route.fulfill({
          status: 409,
          json: { error: { code: 'send_outcome_unconfirmed' } },
        }),
  )
  await enableRecovery(page)
  await page.getByLabel('Attach a file').setInputFiles({
    name: 'receipt.txt',
    mimeType: 'text/plain',
    buffer: Buffer.from('content'),
  })
  const caption = `Recovered media send (${info.project.name})`
  await compose(page, caption)
  await expect(page.getByText(/Delivery unconfirmed/)).toBeVisible()
  await expect(
    page.getByRole('button', { name: 'Choose file again' }),
  ).toHaveCount(0)
  canReadReceipt = true
  await reloadFromInsidePage(page)
  await expect(page.getByText(caption, { exact: true })).toBeVisible()
  await expect(
    page.getByRole('button', { name: 'Check delivery' }),
  ).toHaveCount(0)
  expect(posts).toBe(1)
})

test('reloading during an upload keeps the filename and sign-out erases it', async ({
  page,
}) => {
  await enableRecovery(page)
  await page.route('**/media/uploads?*', () => {})
  const uploading = page.waitForRequest(
    (request) =>
      request.method() === 'POST' && request.url().includes('/media/uploads?'),
  )
  await page.getByLabel('Attach a file').setInputFiles({
    name: 'interrupted-upload.pdf',
    mimeType: 'application/pdf',
    buffer: Buffer.alloc(256 * 1024, 42),
  })
  await compose(page, 'Caption to recover')
  await uploading
  await reloadFromInsidePage(page)
  await expect(
    page.getByText('Caption to recover', { exact: true }),
  ).toBeVisible()
  await expect(
    page.getByText(/File wasn’t sent.*interrupted-upload\.pdf/),
  ).toBeVisible()
  await expect(
    page.getByRole('button', { name: 'Choose file again' }),
  ).toBeVisible()
  await page.goto(appUrl('/settings/accounts'))
  await page.getByRole('button', { name: 'Sign out', exact: true }).click()
  await expect(page.getByLabel('Access token')).toBeVisible()
  await expect
    .poll(() =>
      page.evaluate(
        (name) =>
          new Promise<unknown>((resolve, reject) => {
            const request = indexedDB.open(name)
            request.onerror = () => reject(request.error)
            request.onsuccess = () => {
              const db = request.result
              const value = db
                .transaction('outbox', 'readonly')
                .objectStore('outbox')
                .get('v1')
              value.onsuccess = () => {
                db.close()
                resolve(value.result ?? null)
              }
              value.onerror = () => {
                db.close()
                reject(value.error)
              }
            }
          }),
        outboxDatabase,
      ),
    )
    .toBeNull()
})
