import { expect, test, type Locator, type Page } from '@playwright/test'
import {
  ACCOUNT_ID,
  ACCOUNT_ID_2,
  ROOM_ID,
  ROOM_URL,
  expectRoomReady,
  ignoreLateRouteErrors,
  signIn,
  storageKey,
} from './helpers'

ignoreLateRouteErrors()

async function expectWithinViewport(page: Page, target: Locator) {
  await expect(target).toBeVisible()
  const viewport = page.viewportSize()!
  const box = (await target.boundingBox())!
  expect(box.x).toBeGreaterThanOrEqual(0)
  expect(box.y).toBeGreaterThanOrEqual(0)
  expect(box.x + box.width).toBeLessThanOrEqual(viewport.width)
  expect(box.y + box.height).toBeLessThanOrEqual(viewport.height)
}

test('outgoing messages show the withheld key report after sending and reloading', async ({
  page,
}) => {
  const body = 'This room key was withheld from some devices'
  const report = { device_count: 3, user_count: 2 }
  const event = {
    account_id: ACCOUNT_ID,
    room_id: ROOM_ID,
    event_id: '$outgoing-withheld',
    sender: '@me:hs',
    type: 'm.room.message',
    body,
    content: { msgtype: 'm.text', body },
    origin_ts: 3_000,
    arrival_order: 3_000,
    state_key: null,
    redacted: false,
    edited: false,
    edit_count: 0,
    relates_to: null,
  }
  let sent = false
  await page.route('**/v1/accounts/*/rooms/*/timeline*', (route) =>
    sent
      ? route.fulfill({
          json: {
            data: {
              events: [
                { ...event, room_key_withheld: report },
                {
                  ...event,
                  event_id: '$incoming-fixture',
                  origin_ts: 2_000,
                  arrival_order: 2_000,
                  sender: '@alice:hs',
                  body: 'Incoming message fixture',
                  content: {
                    msgtype: 'm.text',
                    body: 'Incoming message fixture',
                  },
                  room_key_withheld: report,
                },
              ],
              next_cursor: null,
            },
          },
        })
      : route.continue(),
  )
  await page.route('**/v1/accounts/*/events/*', (route) =>
    decodeURIComponent(route.request().url()).endsWith(event.event_id)
      ? route.fulfill({ json: { data: event } })
      : route.continue(),
  )
  await page.route('**/v1/accounts/*/rooms/*/send', (route) => {
    sent = true
    return route.fulfill({
      json: { data: { event_id: event.event_id, room_key_withheld: report } },
    })
  })
  await signIn(page)
  await page.goto(ROOM_URL)
  await expectRoomReady(page)
  await page.getByRole('textbox', { name: /^Message/ }).fill(body)
  const badge = page
    .locator('.event-row', { hasText: body })
    .getByRole('button', {
      name: 'Room key withheld',
    })
  await expect(badge).toHaveCount(0)
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  await expect(badge).toBeVisible()
  await badge.scrollIntoViewIfNeeded()
  await expectWithinViewport(page, badge)
  const details = page.getByText(/from 3 devices across 2 Matrix accounts/)
  await expect(details).toBeHidden()
  await badge.press('Enter')
  await expect(badge).toHaveAttribute('aria-expanded', 'true')
  await expect(details).toBeVisible()
  await expect(details).toContainText('This can include your own devices.')
  await expectWithinViewport(page, details)
  await badge.click()
  await expect(details).toBeHidden()

  await page.evaluate(() => location.reload())
  await expect(badge).toBeVisible()
  await expect(page.getByText('Incoming message fixture')).toBeVisible()
  await expect(
    page.getByRole('button', { name: 'Room key withheld' }),
  ).toHaveCount(1)
})

test('identity warnings leave room sending available and the review dialog fits', async ({
  page,
}) => {
  let warnings = [
    {
      user_id: `@${'long-matrix-id'.repeat(7)}:hs`,
      kind: 'pin_violation',
      fingerprint: 'a'.repeat(64),
    },
    ...Array.from({ length: 8 }, (_, index) => ({
      user_id: `@member-${index}:hs`,
      kind: 'verification_violation',
      fingerprint: 'b'.repeat(64),
    })),
  ]
  await page.route('**/v1/accounts/*/rooms/*/info', (route) =>
    route.fulfill({ json: { data: { identity_changes: warnings } } }),
  )
  await page.route(
    '**/v1/accounts/*/users/*/identity/withdraw_verification',
    (route) => {
      const userId = decodeURIComponent(
        new URL(route.request().url()).pathname.split('/').at(-3)!,
      )
      warnings = warnings.filter((warning) => warning.user_id !== userId)
      return route.fulfill({ status: 204 })
    },
  )
  // Keep the mock server's shared timeline unchanged for later specs.
  await page.route('**/v1/accounts/*/rooms/*/send', (route) =>
    route.fulfill({ json: { data: { event_id: '$warning-test' } } }),
  )

  await signIn(page)
  await page.goto(ROOM_URL)
  await expectRoomReady(page)
  const review = page.getByRole('button', { name: 'Review identity changes' })
  await expect(review).toHaveCount(2)
  const composer = page.getByRole('textbox', { name: /^Message/ })
  await expectWithinViewport(page, composer)
  await composer.fill('Sending with a pending identity warning')
  const sent = page.waitForRequest(
    (request) => request.method() === 'POST' && request.url().endsWith('/send'),
  )
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  expect((await sent).postDataJSON().body).toBe(
    'Sending with a pending identity warning',
  )

  await review.last().click()
  const dialog = page.getByRole('dialog', { name: 'Review identity changes' })
  await expectWithinViewport(page, dialog.locator('.overlay-panel'))
  await expect(dialog.getByText(warnings[0].user_id)).toBeVisible()
  await expect(dialog.getByRole('button', { name: 'Close' })).toBeFocused()
  const lastAction = dialog.getByRole('button', {
    name: 'Withdraw verification for @member-7:hs',
  })
  await lastAction.scrollIntoViewIfNeeded()
  await expectWithinViewport(page, lastAction)
  await lastAction.press('Enter')
  await expect(lastAction).toHaveCount(0)
  await expect(
    dialog.getByRole('button', {
      name: 'Withdraw verification for @member-6:hs',
    }),
  ).toBeFocused()
  await page.keyboard.press('Escape')
  await expect(dialog).toHaveCount(0)
  await expect(review.last()).toBeFocused()
})

test('a failed acknowledgment keeps focus and ignores duplicate activation', async ({
  page,
}) => {
  let fingerprint = 'a'.repeat(64)
  let attempts = 0
  const pending = Promise.withResolvers<void>()
  await page.route('**/v1/accounts/*/rooms/*/info', (route) =>
    route.fulfill({
      json: {
        data: {
          identity_changes: [
            { user_id: '@member:hs', kind: 'pin_violation', fingerprint },
          ],
        },
      },
    }),
  )
  await page.route(
    '**/v1/accounts/*/users/*/identity/accept',
    async (route) => {
      attempts += 1
      await pending.promise
      fingerprint = 'b'.repeat(64)
      await route.fulfill({
        status: 409,
        json: {
          error: {
            code: 'conflict',
            message: 'The identity warning changed. Review it again.',
          },
        },
      })
    },
  )

  await signIn(page)
  await page.goto(ROOM_URL)
  await expectRoomReady(page)
  await page
    .getByRole('button', { name: 'Review identity changes' })
    .last()
    .click()
  const dialog = page.getByRole('dialog', { name: 'Review identity changes' })
  const action = dialog.getByRole('button', {
    name: 'Accept new identity for @member:hs',
  })
  const click = await action.elementHandle()
  try {
    await action.press('Enter')
    await expect.poll(() => attempts).toBe(1)
    await expect(action).toBeDisabled()
    await expect(action).toBeFocused()
    await page.keyboard.press('Enter')
    const refreshed = page.waitForResponse(
      (response) =>
        response.request().method() === 'GET' &&
        response.url().endsWith('/info'),
    )
    pending.resolve()
    await expect(dialog.getByRole('alert')).toContainText(
      'The identity warning changed',
    )
    const response = await refreshed
    expect((await response.json()).data.identity_changes[0].fingerprint).toBe(
      fingerprint,
    )
    await expect(action).toBeEnabled()
    await expect(action).toBeFocused()
    expect(
      await click?.evaluate((button) => button === document.activeElement),
    ).toBe(true)
    expect(attempts).toBe(1)
  } finally {
    pending.resolve()
  }
})

test('own-identity recovery opens in place and keeps the room draft', async ({
  page,
}) => {
  await page.route('**/v1/accounts', async (route) => {
    const response = await route.fetch()
    const body = await response.json()
    for (const account of body.data) {
      if (account.account_id === ACCOUNT_ID) {
        account.own_identity_changed = true
        account.verified = false
      }
    }
    await route.fulfill({ response, json: body })
  })

  await signIn(page)
  await page.goto(ROOM_URL)
  await expectRoomReady(page)
  const warning = page.locator('.trust-warning').filter({
    hasText: 'Your Matrix identity changed.',
  })
  await expect(
    warning.getByRole('button', { name: 'Verify device' }),
  ).toBeVisible()
  const draft = 'Draft before opening account recovery'
  await page.getByRole('textbox', { name: /^Message/ }).fill(draft)
  await page.evaluate(() => {
    document.documentElement.dataset.identityReviewTest = 'same-document'
  })
  await warning.getByRole('link', { name: 'Recover keys' }).click()
  await expect(page).toHaveURL(
    new RegExp(`/settings/accounts\\?recover=${ACCOUNT_ID}$`),
  )
  const recoveryKey = page.getByLabel('Recovery key', { exact: true })
  await expect(recoveryKey).toHaveCount(1)
  await expect(recoveryKey).toBeFocused()
  await expect(page.locator('html')).toHaveAttribute(
    'data-identity-review-test',
    'same-document',
  )

  await page.evaluate(() => history.back())
  await expect(page.getByRole('textbox', { name: /^Message/ })).toHaveValue(
    draft,
  )
  await expect(page.locator('html')).toHaveAttribute(
    'data-identity-review-test',
    'same-document',
  )
})

test('a trust-refused send retries only after the reviewed identities are withdrawn', async ({
  page,
}) => {
  const identity = {
    user_id: `@${'long-matrix-id'.repeat(7)}:hs`,
    kind: 'verification_violation',
    fingerprint: 'a'.repeat(64),
  }
  const unrelated = { ...identity, user_id: '@unrelated:hs' }
  let warnings = [identity, unrelated]
  const sends: unknown[] = []
  const withdrawals: unknown[] = []
  await page.route('**/v1/accounts/*/rooms/*/info', (route) =>
    route.fulfill({ json: { data: { identity_changes: warnings } } }),
  )
  await page.route(
    '**/v1/accounts/*/users/*/identity/withdraw_verification',
    (route) => {
      const user = decodeURIComponent(
        new URL(route.request().url()).pathname.split('/').at(-3)!,
      )
      withdrawals.push([user, route.request().postDataJSON()])
      warnings = warnings.filter((change) => change.user_id !== user)
      return route.fulfill({ status: 204 })
    },
  )
  await page.route('**/v1/accounts/*/rooms/*/send', (route) => {
    sends.push(route.request().postDataJSON())
    return identity === warnings[0]
      ? route.fulfill({
          status: 409,
          json: {
            error: {
              code: 'verified_user_changed_identity',
              message: 'Trust refused',
            },
            user_ids: [identity.user_id],
          },
        })
      : route.fulfill({ json: { data: { event_id: '$trust-retry' } } })
  })

  await signIn(page)
  await page.goto(ROOM_URL)
  await expectRoomReady(page)
  const message = 'Keep this message for the trust retry.'
  await page.getByRole('textbox', { name: /^Message/ }).fill(message)
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  await page.getByRole('button', { name: 'Review blocked send' }).click()
  const dialog = page.getByRole('dialog', { name: 'Review blocked send' })
  await expectWithinViewport(page, dialog.locator('.overlay-panel'))
  await expect(dialog.getByText(identity.user_id)).toBeVisible()
  await expect(dialog.getByText(unrelated.user_id)).toHaveCount(0)
  expect(withdrawals).toEqual([])
  expect(sends).toHaveLength(1)

  const action = dialog.getByRole('button', {
    name: 'Withdraw verification and send',
  })
  await action.scrollIntoViewIfNeeded()
  await expectWithinViewport(page, action)
  await action.click()
  await expect.poll(() => sends.length).toBe(2)
  expect(sends[1]).toEqual(sends[0])
  expect(sends[1]).toMatchObject({ body: message })
  expect(withdrawals).toEqual([
    [identity.user_id, { fingerprint: identity.fingerprint }],
  ])
  await expect(dialog).toHaveCount(0)
})

test('the account impact review wraps long Matrix IDs and keeps confirmation reachable', async ({
  page,
}) => {
  const room = `!${'room'.repeat(32)}:hs`
  const member = `@${'bridge'.repeat(23)}:hs`
  const affectedRooms = [
    { room_id: ROOM_ID, member_user_ids: ['@member:hs'] },
    { room_id: room, member_user_ids: [member] },
    ...Array.from({ length: 12 }, (_, index) => ({
      room_id: `!affected-${index}:hs`,
      member_user_ids: [`@affected-${index}:hs`],
    })),
  ]
  let enabled = false
  await page.route('**/v1/accounts', async (route) => {
    const response = await route.fetch()
    const body = await response.json()
    const account = body.data.find(
      (row: { account_id: string }) => row.account_id === ACCOUNT_ID,
    )
    account.exclude_insecure_devices = enabled
    account.backup = {
      exists_on_server: false,
      this_device_uploading: false,
      backup_state: 'unknown',
      recovery_state: 'disabled',
    }
    await route.fulfill({ response, json: body })
  })
  await page.route(
    `**/v1/accounts/${ACCOUNT_ID}/exclude_insecure_devices/impact`,
    (route) =>
      route.fulfill({
        json: {
          data: {
            acknowledgement_token: 'reviewed',
            rooms: affectedRooms,
          },
        },
      }),
  )
  await page.route(
    `**/v1/accounts/${ACCOUNT_ID}/exclude_insecure_devices`,
    (route) => {
      expect(route.request().postDataJSON()).toEqual({
        enabled: true,
        acknowledgement_token: 'reviewed',
      })
      enabled = true
      return route.fulfill({ json: { data: { enabled } } })
    },
  )

  await signIn(page)
  await page.goto('/settings/accounts')
  const card = page.locator('.card').filter({ hasText: '@me:hs' })
  await expect(card).toBeVisible()
  const security = card.getByRole('button', { name: 'Security & recovery' })
  const compact = await security.isVisible()
  const openSecurity = async () => {
    if (compact && (await security.getAttribute('aria-expanded')) === 'false') {
      await security.click()
    }
  }
  await openSecurity()
  const opener = card.getByRole('button', {
    name: compact ? 'Manage device policy' : 'Exclude insecure devices',
  })
  await expect(opener).toBeVisible()
  const defaultAccount = page.getByRole('combobox', { name: 'Default account' })
  await expect(defaultAccount).toBeVisible()
  expect(
    await defaultAccount.evaluate((picker) => picker.closest('.card') === null),
  ).toBe(true)
  await defaultAccount.selectOption(ACCOUNT_ID_2)
  await expect
    .poll(() =>
      page.evaluate(
        (key) => JSON.parse(localStorage.getItem(key) ?? '{}').activeAccountId,
        storageKey('axon.settings'),
      ),
    )
    .toBe(ACCOUNT_ID_2)
  const cardStatus = card.getByRole('status', {
    name: 'Exclude insecure devices status',
  })
  await expect(cardStatus).toHaveText('Off')
  if (compact) await cardStatus.scrollIntoViewIfNeeded()
  await expectWithinViewport(page, cardStatus)
  const secretStorage = card.getByRole('status', { name: '4S status' })
  await expect(secretStorage).toHaveText('Off')
  await expect(secretStorage).toHaveClass('badge')
  if (compact) await secretStorage.scrollIntoViewIfNeeded()
  await expectWithinViewport(page, secretStorage)
  if (!compact) {
    const actions = card.locator('.card-actions')
    const lastActions = await actions.getByRole('button').allTextContents()
    const index = lastActions.indexOf('Exclude insecure devices')
    expect(lastActions.slice(index - 1, index + 2)).toEqual([
      'Enable backup',
      'Exclude insecure devices',
      'Log out',
    ])
    const bounds = await actions.evaluate((row) => {
      const buttons = [...row.querySelectorAll('button')]
      return {
        width: row.clientWidth,
        overflow: row.scrollWidth - row.clientWidth,
        lines: new Set(buttons.map((button) => button.offsetTop)).size,
      }
    })
    expect(bounds.overflow).toBe(0)
    if (page.viewportSize()!.width >= 1024) expect(bounds.lines).toBe(1)
    const recovery = card.getByRole('group', { name: 'Encryption recovery' })
    await expect(
      recovery.getByRole('button', { name: 'Set up encryption recovery' }),
    ).toBeVisible()
    const actionBounds = (await actions.boundingBox())!
    const recoveryBounds = (await recovery.boundingBox())!
    expect(
      recoveryBounds.y - (actionBounds.y + actionBounds.height),
    ).toBeGreaterThanOrEqual(6)
    test.info().annotations.push({
      type: 'account action row',
      description: `${bounds.width}px wide, ${bounds.lines} lines for the account buttons`,
    })
  }
  await opener.click()
  const setting = page.getByRole('dialog', { name: 'Exclude insecure devices' })
  const close = setting.getByRole('button', { name: 'Close' })
  const title = setting.getByRole('heading', {
    name: 'Exclude insecure devices',
  })
  const status = setting.getByRole('status', {
    name: 'Exclude insecure devices status',
  })
  await expect(status).toHaveText('Off')
  const titleBox = (await title.boundingBox())!
  const statusBox = (await status.boundingBox())!
  const closeBox = (await close.boundingBox())!
  expect(statusBox.x).toBeGreaterThanOrEqual(titleBox.x + titleBox.width)
  expect(statusBox.x + statusBox.width).toBeLessThanOrEqual(closeBox.x)
  expect(statusBox.y + statusBox.height / 2).toBeGreaterThan(titleBox.y)
  expect(statusBox.y + statusBox.height / 2).toBeLessThan(
    titleBox.y + titleBox.height,
  )
  const explanation = setting.getByText(/^If enabled, Axon/)
  const msc = setting.getByRole('link', { name: 'MSC4153' })
  const review = setting.getByRole('button', { name: 'Review impact' })
  const count = setting.getByText(
    `${affectedRooms.length} rooms have members with affected devices.`,
    { exact: false },
  )
  const showRooms = setting.getByRole('button', { name: 'Show rooms' })
  await expect(explanation).toBeVisible()
  await expect(msc).toHaveAttribute(
    'href',
    'https://github.com/matrix-org/matrix-spec-proposals/blob/main/proposals/4153-invisible-crypto.md',
  )
  await expect(review).toBeVisible()
  await expect(count).toHaveCount(0)
  await expect(showRooms).toHaveCount(0)

  await expect(close).toBeFocused()
  await page.keyboard.press('Tab')
  await expect(msc).toBeFocused()
  await page.keyboard.press('Tab')
  await expect(review).toBeFocused()
  await page.keyboard.press('Tab')
  await expect(close).toBeFocused()
  await page.keyboard.press('Escape')
  await expect(setting).toHaveCount(0)
  await expect(opener).toBeFocused()
  await opener.click()
  await expectWithinViewport(page, setting.locator('.overlay-panel'))
  await review.click()
  await expect(count).toBeFocused()
  await expect(review).toHaveCount(0)
  await expect(explanation).toBeVisible()
  const confirm = setting.getByRole('button', { name: 'Enable', exact: true })
  await expectWithinViewport(page, confirm)
  await expectWithinViewport(
    page,
    setting.getByRole('button', { name: 'Cancel', exact: true }),
  )
  expect((await confirm.boundingBox())!.y).toBeLessThan(
    (await explanation.boundingBox())!.y,
  )
  await expect(showRooms).toHaveAttribute('aria-expanded', 'false')
  await expect(setting.getByText(room, { exact: true })).toHaveCount(0)
  await showRooms.click()
  await expect(
    setting.getByRole('link', { name: room, exact: true }),
  ).toBeVisible()
  await expect(setting.getByText(member, { exact: true })).toBeVisible()
  await expect(
    setting.getByText('@affected-11:hs', { exact: true }),
  ).toBeVisible()
  expect(
    await setting
      .locator('.overlay-panel')
      .evaluate((element) => element.scrollWidth <= element.clientWidth),
  ).toBe(true)
  await setting.getByRole('link', { name: 'E2E Room', exact: true }).click()
  await expect(page).toHaveURL(
    (url) => decodeURIComponent(url.pathname) === decodeURIComponent(ROOM_URL),
  )
  await expectRoomReady(page)
  expect(enabled).toBe(false)
  await page.evaluate(() => history.back())
  await expect(card).toBeVisible()
  await openSecurity()
  await opener.click()
  await review.click()
  await showRooms.click()
  await setting.getByRole('button', { name: 'Hide rooms' }).click()
  await expect(setting.getByText(room, { exact: true })).toHaveCount(0)
  await confirm.click()
  await expect(status).toHaveText('On')
  await close.click()
  await expect(opener).toBeFocused()
  await expect(cardStatus).toHaveText('On')
  await opener.click()
  await review.click()
  await showRooms.click()
  await expect(setting.getByText(member, { exact: true })).toBeVisible()
  await expect(confirm).toHaveCount(0)
})
