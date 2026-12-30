import { expect, test } from '@playwright/test'
import { ACCOUNT_ID, ROOM_ID, ROOM_URL, signIn } from './helpers'

const TARGET = '@dm-peer:hs'
const CREATE_ROOM = `/v1/accounts/${ACCOUNT_ID}/rooms`

test('keeps a pending DM locked when leaving and returning to the form', async ({
  page,
}) => {
  await signIn(page)
  let releaseCreation!: () => void
  const pending = new Promise<void>((resolve) => {
    releaseCreation = resolve
  })
  const requests: unknown[] = []
  await page.route(
    (url) => url.pathname === `${CREATE_ROOM}/dm`,
    async (route) => {
      requests.push(route.request().postDataJSON())
      await pending
      await route.fulfill({ json: { data: { room_id: ROOM_ID } } })
    },
  )
  const dmPath = `/rooms/dm?user=${encodeURIComponent(TARGET)}`
  await page.goto(dmPath)
  const form = page.getByRole('form', { name: 'Start Direct Message' })

  try {
    await form.getByRole('button', { name: 'Start DM' }).click()
    await expect.poll(() => requests).toEqual([{ user_id: TARGET }])
    for (const path of ['/rooms/create', '/settings']) {
      await page.evaluate((path) => {
        history.pushState(null, '', path)
        dispatchEvent(new PopStateEvent('popstate'))
      }, path)
      await expect(page).toHaveURL(path)
      if (path === '/rooms/create') {
        await expect(
          page.getByRole('textbox', { name: 'Name', exact: true }),
        ).toBeFocused()
      } else {
        await expect(form).toHaveCount(0)
      }
      await page.evaluate(() => history.back())
      await expect(page).toHaveURL(dmPath)
      await expect(
        form.getByRole('button', { name: 'Starting...' }),
      ).toBeDisabled()
      // A programmatic submit reaches the handler even with a disabled button.
      await form.dispatchEvent('submit')
    }
  } finally {
    releaseCreation()
  }

  await expect(form.getByRole('button', { name: 'Start DM' })).toBeEnabled()
  await expect(page).toHaveURL(dmPath)
  expect(requests).toEqual([{ user_id: TARGET }])
})

test('starts a private unencrypted DM from the form', async ({ page }) => {
  await signIn(page)
  await page.route(
    (url) => url.pathname === CREATE_ROOM,
    (route) => route.fulfill({ json: { data: { room_id: ROOM_ID } } }),
  )
  await page.goto('/rooms/dm')

  const form = page.getByRole('form', { name: 'Start Direct Message' })
  const encryption = form.getByRole('checkbox', {
    name: 'Encrypt from creation',
  })
  await expect(encryption).toBeChecked()
  await expect(
    page.getByRole('form', { name: 'Create Room' }).getByRole('checkbox', {
      name: 'Encrypt from creation',
    }),
  ).toBeChecked()
  await page.getByRole('textbox', { name: 'User', exact: true }).fill(TARGET)
  await encryption.uncheck()

  const submit = page.getByRole('button', { name: 'Start DM' })
  await expect(submit).toBeEnabled()
  await submit.scrollIntoViewIfNeeded()
  await expect(submit).toBeInViewport({ ratio: 1 })
  expect(
    await submit.evaluate((button) => {
      const form = button.closest('form')!
      return form.scrollWidth <= form.clientWidth
    }),
  ).toBe(true)

  const creation = page.waitForRequest(
    (request) =>
      request.method() === 'POST' &&
      new URL(request.url()).pathname === CREATE_ROOM,
  )
  await submit.click()
  expect((await creation).postDataJSON()).toEqual({
    invite: [TARGET],
    is_direct: true,
    public: false,
    preset: 'trusted_private_chat',
    encrypted: false,
  })
  await expect(page).toHaveURL(ROOM_URL)
})

for (const action of ['retry', 'create a new DM anyway'] as const) {
  test(`offers recovery when an existing DM’s encryption is unknown (${action})`, async ({
    page,
  }) => {
    let absenceConfirmedAt: number | null = null
    const shouldRetry = action === 'retry'
    const creationRequests: unknown[] = []
    page.on('request', (request) => {
      const path = new URL(request.url()).pathname
      if (
        request.method() === 'POST' &&
        (path === CREATE_ROOM || path === `${CREATE_ROOM}/dm`)
      ) {
        creationRequests.push(request.postDataJSON())
      }
    })
    await signIn(page)
    const newRoomId = '!new-dm:hs'
    await page.route(
      (url) => url.pathname === CREATE_ROOM,
      (route) => route.fulfill({ json: { data: { room_id: newRoomId } } }),
    )
    await page.route(
      (url) => url.pathname === '/v1/rooms',
      (route) =>
        route.fulfill({
          json: {
            data: [
              {
                account_id: ACCOUNT_ID,
                account_user_id: '@me:hs',
                room_id: ROOM_ID,
                is_direct: true,
                last_activity_ts: 100,
                notification_count: 0,
                highlight_count: 0,
              },
            ],
          },
        }),
    )
    const roomApi = `${CREATE_ROOM}/${encodeURIComponent(ROOM_ID)}`
    await page.route(
      (url) => url.pathname === `${roomApi}/members`,
      (route) =>
        route.fulfill({
          json: {
            data: [
              { user_id: '@me:hs', membership: 'join' },
              { user_id: TARGET, membership: 'join' },
            ],
          },
        }),
    )
    await page.route(
      (url) => url.pathname === `${roomApi}/metadata`,
      (route) =>
        route.fulfill({
          json: {
            data: {
              encryption: {
                status: 'unknown',
                absence_confirmed_at: absenceConfirmedAt,
                absence_check: { state: shouldRetry ? 'queued' : 'idle' },
              },
            },
          },
        }),
    )
    await page.goto('/rooms/dm')

    await page.getByRole('textbox', { name: 'User', exact: true }).fill(TARGET)
    const form = page.getByRole('form', { name: 'Start Direct Message' })
    const encryption = form.getByRole('checkbox', {
      name: 'Encrypt from creation',
    })
    await encryption.uncheck()
    const submit = page.getByRole('button', { name: 'Start DM' })
    await submit.click()

    await expect(
      page.getByText(
        shouldRetry
          ? 'Axon is still checking the existing DM’s encryption.'
          : 'Axon couldn’t confirm the existing DM’s encryption.',
      ),
    ).toBeVisible()
    await expect(
      page.getByRole('link', { name: 'Open existing DM' }),
    ).toHaveAttribute('href', ROOM_URL)
    await expect(page).toHaveURL('/rooms/dm')
    await expect(encryption).not.toBeChecked()
    expect(creationRequests).toEqual([])

    if (shouldRetry) {
      absenceConfirmedAt = Date.now()
      await submit.click()
      await expect(page).toHaveURL(ROOM_URL)
      expect(creationRequests).toEqual([])
    } else {
      await page.getByRole('button', { name: 'Create a new DM anyway' }).click()
      await expect(page).toHaveURL(
        `/${ACCOUNT_ID}/rooms/${encodeURIComponent(newRoomId)}`,
      )
      expect(creationRequests).toEqual([
        {
          invite: [TARGET],
          is_direct: true,
          public: false,
          preset: 'trusted_private_chat',
          encrypted: false,
        },
      ])
    }
  })
}
