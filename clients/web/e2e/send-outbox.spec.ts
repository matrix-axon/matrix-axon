import { expect, test, type Page, type Request } from '@playwright/test'
import {
  appUrl,
  expectRoomReady,
  expectSendsSettled,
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
  const capabilities = page.waitForRequest((request) =>
    request.url().endsWith('/v1/capabilities'),
  )
  await page.goto(ROOM_URL)
  const capabilityRequest = await capabilities
  const capabilityResponse = await capabilityRequest.response()
  if (capabilityResponse !== null) await capabilityResponse.finished()
  await expectRoomReady(page)
}

async function compose(page: Page, body: string) {
  await page.getByRole('textbox', { name: /^Message/ }).fill(body)
  await page.getByRole('button', { name: 'Send', exact: true }).click()
}

test('an interrupted text send can be retried with its original transaction', async ({
  page,
}, info) => {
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

test('an offline send remains retryable with a cached legacy capability', async ({
  page,
}, info) => {
  // The webview may still report online when its Axon connection is down.
  await page.addInitScript(() => {
    Object.defineProperty(navigator, 'onLine', { get: () => true })
  })
  let unreachable = false
  let upgraded = false
  let legacyPosts = 0
  let receiptPosts = 0
  await page.route('**/v1/capabilities', (route) => {
    if (unreachable) return route.abort('internetdisconnected')
    if (upgraded) return route.continue()
    return route.fulfill({ json: { data: { edit_url_previews: true } } })
  })
  await page.route('**/rooms/*/send', (route) => {
    legacyPosts += 1
    return route.abort('internetdisconnected')
  })
  await page.route('**/send-status/*', (route) => {
    if (route.request().method() === 'POST') receiptPosts += 1
    return route.continue()
  })

  await enableRecovery(page)
  unreachable = true
  // The mock server keeps timeline history between attempts.
  const body = `Offline with a legacy capability (${info.project.name}, run ${info.repeatEachIndex}, attempt ${info.retry})`
  await compose(page, body)
  const retry = page.getByRole('button', { name: 'Retry', exact: true })
  await expect(retry).toBeVisible()
  expect(legacyPosts).toBe(0)
  expect(receiptPosts).toBe(0)

  unreachable = false
  upgraded = true
  await reloadFromInsidePage(page)
  await expect(retry).toBeVisible()
  await retry.click()
  // The pending echo already shows the text while the receipt POST is queued.
  await expect.poll(() => receiptPosts).toBe(1)
  await expectSendsSettled(page)
  await expect(
    page.getByRole('button', { name: 'Discard', exact: true }),
  ).toHaveCount(0)
  await expect(page.getByText(body, { exact: true })).toHaveCount(1)
  expect(receiptPosts).toBe(1)
  expect(legacyPosts).toBe(0)
})

test('an unknown receipt capability permits a send to a legacy server', async ({
  page,
}, info) => {
  let reachable = false
  let legacyPosts = 0
  let receiptPosts = 0
  await page.route('**/v1/capabilities', (route) =>
    reachable
      ? route.fulfill({
          status: 404,
          json: { error: { code: 'not_found', message: 'route not found' } },
        })
      : route.abort('internetdisconnected'),
  )
  await page.route('**/rooms/*/send', (route) => {
    legacyPosts += 1
    return route.continue()
  })
  await page.route('**/send-status/*', (route) => {
    receiptPosts += 1
    return route.fulfill({
      status: 404,
      json: { error: { code: 'not_found', message: 'route not found' } },
    })
  })

  await enableRecovery(page)
  reachable = true
  const body = `Legacy send while capability unknown (${info.project.name})`
  await compose(page, body)
  await expect.poll(() => legacyPosts).toBe(1)
  await expect(page.getByText(body, { exact: true })).toHaveCount(1)
  await expect(
    page.getByRole('button', { name: 'Discard', exact: true }),
  ).toHaveCount(0)
  expect(receiptPosts).toBe(0)
})

test('a missing receipt POST allows retry against a downgraded server', async ({
  page,
}, info) => {
  let downgraded = false
  let receiptPosts = 0
  let legacyPosts = 0
  await page.route('**/v1/capabilities', (route) =>
    downgraded
      ? route.fulfill({ json: { data: { message_send_receipts: false } } })
      : route.continue(),
  )
  await page.route('**/send-status/*', (route) => {
    if (route.request().method() === 'POST') receiptPosts += 1
    return route.fulfill({
      status: 404,
      json: { error: { code: 'not_found', message: 'route not found' } },
    })
  })
  await page.route('**/rooms/*/send', (route) => {
    legacyPosts += 1
    return route.continue()
  })
  await enableRecovery(page)
  downgraded = true
  const body = `Retried after a server downgrade (${info.project.name})`
  await compose(page, body)
  const retry = page.getByRole('button', { name: 'Retry', exact: true })
  await expect(retry).toBeVisible()
  expect(receiptPosts).toBe(1)
  await retry.click()
  await expect.poll(() => legacyPosts).toBe(1)
  await expect(page.getByText(body, { exact: true })).toHaveCount(1)
  await expect(retry).toHaveCount(0)
  expect(receiptPosts).toBe(1)
})

test('a pre-dispatch 503 keeps the selected file available for Retry', async ({
  page,
}, info) => {
  const transactions: string[] = []
  await page.route('**/send-media', async (route) => {
    transactions.push(route.request().postDataJSON().txn_id)
    if (transactions.length > 1) return route.continue()
    return route.fulfill({
      status: 503,
      json: {
        error: {
          code: 'service_unavailable',
          message: 'Account not connected',
        },
      },
    })
  })
  await enableRecovery(page)
  await page.getByLabel('Attach a file').setInputFiles({
    name: 'retry.txt',
    mimeType: 'text/plain',
    buffer: Buffer.from('retry this file'),
  })
  const caption = `Retry this upload (${info.project.name})`
  await compose(page, caption)
  const retry = page.getByRole('button', { name: 'Retry', exact: true })
  await expect(retry).toBeVisible()
  await retry.click()
  await expect
    .poll(() => transactions)
    .toEqual([expect.any(String), transactions[0]])
  await expect(retry).toHaveCount(0)
  await expect(page.getByText(caption, { exact: true })).toHaveCount(1)
})

test('a second tab leaves a queued upload alone and can disable recovery without canceling it', async ({
  page,
  context,
}, info) => {
  await enableRecovery(page)
  const caption = `Upload still running (${info.project.name})`
  const upload = page.waitForRequest('**/media/uploads?*')
  let releaseUpload!: () => void
  const blocked = new Promise<void>((resolve) => {
    releaseUpload = resolve
  })
  await page.route('**/media/uploads?*', async (route) => {
    await blocked
    await route.continue()
  })
  await page.getByLabel('Attach a file').setInputFiles({
    name: 'still-uploading.txt',
    mimeType: 'text/plain',
    buffer: Buffer.from('file still uploading'),
  })
  await compose(page, caption)
  await upload
  const second = await context.newPage()
  await second.goto(ROOM_URL)
  await expectRoomReady(second)
  // Confirm the second tab can see the first tab's real browser lock.
  await expect
    .poll(() =>
      second.evaluate(async () =>
        (await navigator.locks.query()).held?.some(({ name }) =>
          name?.startsWith('axon.send-outbox.attempt:'),
        ),
      ),
    )
    .toBe(true)
  await expect(
    second.getByRole('button', { name: 'Choose file again' }),
  ).toHaveCount(0)
  await second.goto(appUrl('/settings/general'))
  const setting = second.getByRole('checkbox', {
    name: 'Recover unsent messages on this device',
  })
  await expect(setting).toBeChecked()
  await setting.click()
  await expect(setting).not.toBeChecked()
  const dispatch = page.waitForResponse((response) =>
    response.url().endsWith('/send-media'),
  )
  releaseUpload()
  expect((await dispatch).ok()).toBe(true)
  await expect(page.getByText(caption, { exact: true })).toHaveCount(1)
  await expect(
    page.getByRole('button', { name: 'Retry', exact: true }),
  ).toHaveCount(0)
})

test('retry can send the failed file while a later file is still in flight', async ({
  page,
}) => {
  const transactions: string[] = []
  let releaseLater!: () => void
  const later = new Promise<void>((resolve) => {
    releaseLater = resolve
  })
  await page.route('**/send-media', async (route) => {
    transactions.push(route.request().postDataJSON().txn_id)
    if (transactions.length === 1)
      return route.fulfill({
        status: 400,
        json: { error: { code: 'bad_request', message: 'Definite refusal' } },
      })
    if (transactions.length === 2) await later
    await route.continue()
  })
  await enableRecovery(page)
  await page.getByLabel('Attach a file').setInputFiles(
    ['first.txt', 'second.txt'].map((name) => ({
      name,
      mimeType: 'text/plain',
      buffer: Buffer.from(name),
    })),
  )
  await compose(page, 'The file that needs retry')
  try {
    await expect.poll(() => transactions.length).toBe(2)
    await page.getByRole('button', { name: 'Retry', exact: true }).click()
    await expect
      .poll(() => transactions)
      .toEqual([expect.any(String), expect.any(String), transactions[0]])
  } finally {
    releaseLater()
  }
})

test('a second view skips an active text attempt and the origin shows one live event', async ({
  page,
  context,
}, info) => {
  let sentEventId: string | undefined
  let dispatch!: () => void
  const beforeDispatch = new Promise<void>((resolve) => {
    dispatch = resolve
  })
  let respond!: () => void
  const beforeResponse = new Promise<void>((resolve) => {
    respond = resolve
  })
  await page.route('**/send-status/*', async (route) => {
    if (route.request().method() === 'GET') return route.continue()
    await beforeDispatch
    const response = await route.fetch()
    expect(response.ok()).toBe(true)
    sentEventId = (await response.json()).data.event_id
    await beforeResponse
    await route.fulfill({ response })
  })
  await enableRecovery(page)
  const body = `In-flight outbox test (${info.project.name})`
  const posting = page.waitForRequest(
    (request) =>
      request.method() === 'POST' && request.url().includes('/send-status/'),
  )
  await compose(page, body)
  await posting
  try {
    const other = await context.newPage()
    await other.goto(ROOM_URL)
    await expectRoomReady(other)
    await expect(other.getByText(body, { exact: true })).toHaveCount(0)
    await expect(
      other.getByRole('button', { name: 'Retry', exact: true }),
    ).toHaveCount(0)
    dispatch()
    await expect(other.getByText(body, { exact: true })).toBeVisible()
    await expect.poll(() => sentEventId).toBeDefined()
    await expect(
      page
        .locator(`[data-event-id="${sentEventId}"]`)
        .getByText(body, { exact: true }),
    ).toBeVisible()
    await expect(page.getByText(body, { exact: true })).toHaveCount(1)
  } finally {
    dispatch()
    respond()
  }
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

test('closing a thread lets its queued attachments finish', async ({
  page,
}, info) => {
  await enableRecovery(page)
  await page.goto(`${ROOM_URL}?thread=%24seed-image%3Ahs`)
  const thread = page.getByRole('complementary', { name: 'Thread' })
  const posts: string[] = []
  await page.route('**/send-media', async (route) => {
    posts.push(route.request().postDataJSON().thread_root)
    await route.continue()
  })
  let releaseUpload!: () => void
  const blocked = new Promise<void>((resolve) => {
    releaseUpload = resolve
  })
  const upload = page.waitForRequest('**/media/uploads?*')
  await page.route('**/media/uploads?*', async (route) => {
    await blocked
    await route.continue()
  })
  await thread.getByLabel('Attach a file').setInputFiles(
    ['first', 'second'].map((name) => ({
      name: `${name}-${info.project.name}.txt`,
      mimeType: 'text/plain',
      buffer: Buffer.from(name),
    })),
  )
  await thread.getByRole('button', { name: 'Send', exact: true }).click()
  await upload
  await thread.getByRole('button', { name: 'Close', exact: true }).click()
  await expect(thread).toHaveCount(0)
  releaseUpload()
  await expect.poll(() => posts).toEqual(['$seed-image:hs', '$seed-image:hs'])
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
  const isUpload = (request: Request) =>
    request.method() === 'POST' && request.url().includes('/media/uploads?')
  const uploading = page.waitForRequest(isUpload)
  const file = {
    name: 'interrupted-upload.pdf',
    mimeType: 'application/pdf',
    buffer: Buffer.alloc(256 * 1024, 42),
  }
  await page.getByLabel('Attach a file').setInputFiles(file)
  await compose(page, 'Caption to recover')
  await uploading
  await reloadFromInsidePage(page)
  await expect(
    page.getByText('Caption to recover', { exact: true }),
  ).toBeVisible()
  await expect(
    page.getByText(/File wasn’t sent.*interrupted-upload\.pdf/),
  ).toBeVisible()
  const chooseAgain = page.getByRole('button', { name: 'Choose file again' })
  await expect(chooseAgain).toBeVisible()
  // Global input styling must not put a second file picker in the timeline.
  const nativeInput = page.locator('.local-echo-status input[type="file"]')
  await expect(nativeInput).toHaveCSS('clip-path', 'inset(50%)')
  const [chooser] = await Promise.all([
    page.waitForEvent('filechooser'),
    chooseAgain.click(),
  ])
  const reuploading = page.waitForRequest(isUpload)
  await chooser.setFiles(file)
  await reuploading
  await expect(
    page.getByText('Caption to recover', { exact: true }),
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
