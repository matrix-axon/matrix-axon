import { expect, test } from '@playwright/test'
import { ACCOUNT_ID, expectLive, ROOM_URL, signIn } from './helpers'

const SIBLING = {
  device_id: 'ELEMENT',
  display_name: 'Element',
  algorithms: ['m.megolm.v1.aes-sha2'],
  is_verified: true,
  is_cross_signed_by_owner: true,
  local_trust_state: 'verified',
}
const OWN = {
  device_id: 'DEVICE',
  display_name: 'Axon',
  algorithms: ['m.megolm.v1.aes-sha2'],
  is_verified: true,
  is_cross_signed_by_owner: true,
  local_trust_state: 'verified',
}

test.describe.configure({ mode: 'serial' })

test.beforeEach(async ({ request }) => {
  expect((await request.post('/__e2e/verify-reset')).ok()).toBe(true)
})
test.afterEach(async ({ request }) => {
  await request.post('/__e2e/verify-reset')
})

test('outbound SAS from Accounts: pick a sibling, compare emoji, complete', async ({
  page,
  request,
}) => {
  await request.post('/__e2e/verify-devices', {
    data: {
      account_id: ACCOUNT_ID,
      user_id: '@me:hs',
      devices: [OWN, SIBLING],
    },
  })
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto('/settings/accounts')
  await expect(
    page.getByRole('button', { name: 'Verify device' }).first(),
  ).toBeVisible()
  await page.getByRole('button', { name: 'Verify device' }).first().click()
  await page.getByRole('button', { name: /Element/ }).click()
  const dialog = page.getByRole('dialog', { name: /Verifying/ })
  await expect(dialog).toBeVisible()
  const posted = await page.evaluate(() =>
    fetch('/v1/accounts/11111111-1111-4111-8111-111111111111/verify')
      .then((r) => r.json())
      .then((body) => body.data[0]?.flow_id as string),
  )
  await request.post('/__e2e/push-verification', {
    data: {
      account_id: ACCOUNT_ID,
      flow_id: posted,
      kind: 'sas',
      device_id: 'ELEMENT',
    },
  })
  await expect(dialog.getByText('Dog')).toBeVisible()
  await dialog.getByRole('button', { name: 'They match' }).click()
  await request.post('/__e2e/push-verification', {
    data: {
      account_id: ACCOUNT_ID,
      flow_id: posted,
      kind: 'done',
      device_id: 'ELEMENT',
    },
  })
  await expect(dialog.getByText('Verification complete.')).toBeVisible()
  await dialog.getByRole('button', { name: 'OK' }).click()
  await expect(dialog).toHaveCount(0)
})

for (const width of [1400, 390]) {
  test(`verifying another user from User information at ${width}px`, async ({
    page,
    request,
  }) => {
    await signIn(page)
    await page.setViewportSize({ width, height: 844 })
    await page.goto(ROOM_URL)
    await page.getByRole('button', { name: '@bob:hs' }).first().click()
    const panel = page.getByRole('complementary', { name: 'User information' })
    const started = page.waitForResponse(
      (response) =>
        response.request().method() === 'POST' &&
        response.url().endsWith('/verify'),
    )
    await panel.getByRole('button', { name: 'Verify' }).press('Enter')
    const response = await started
    expect(response.request().postDataJSON()).toEqual({ user_id: '@bob:hs' })
    const flowId = ((await response.json()) as { data: { flow_id: string } })
      .data.flow_id

    const dialog = page.getByRole('dialog', { name: 'Verify @bob:hs' })
    await expect(
      dialog.getByText(/Waiting for @bob:hs to accept/),
    ).toBeVisible()
    await expect(dialog.getByRole('button', { name: 'Close' })).toBeFocused()
    await page.keyboard.press('Escape')
    await expect(dialog).toHaveCount(0)
    const resume = panel.getByRole('button', { name: 'Continue verification' })
    await expect(resume).toBeFocused()
    await resume.click()

    const push = (kind: 'sas' | 'done') =>
      request.post('/__e2e/push-verification', {
        data: {
          account_id: ACCOUNT_ID,
          flow_id: flowId,
          kind,
          user_id: '@bob:hs',
          device_id: null,
        },
      })
    await push('sas')
    await expect(
      dialog.getByText(/Compare these emoji with @bob:hs/),
    ).toBeVisible()
    await dialog.getByRole('button', { name: 'They match' }).click()
    await expect(
      dialog.getByText(/Waiting for @bob:hs to confirm/),
    ).toBeVisible()
    await push('done')
    await expect(dialog.getByText('Verification complete.')).toBeVisible()
    await dialog.getByRole('button', { name: 'OK' }).click()
    await expect(panel.getByRole('button', { name: 'Verify' })).toBeVisible()
  })
}

test('Escape parks a live flow on Settings → Accounts and the chip restores it', async ({
  page,
  request,
}) => {
  await request.post('/__e2e/verify-devices', {
    data: {
      account_id: ACCOUNT_ID,
      user_id: '@me:hs',
      devices: [OWN, SIBLING],
    },
  })
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto('/settings/accounts')
  await page.getByRole('button', { name: 'Verify device' }).first().click()
  await page.getByRole('button', { name: /Element/ }).click()
  const dialog = page.getByRole('dialog', { name: /Verifying/ })
  await expect(dialog).toBeVisible()
  // The Escape binding registers in the same effect flush that pulls focus
  // into the dialog, and Preact runs effects after paint. Waiting on the
  // dialog alone leaves a frame where a keypress lands on nothing and is gone
  // — keys, unlike clicks, are not retried.
  await expect(dialog.getByRole('button', { name: 'Close' })).toBeFocused()
  await page.keyboard.press('Escape')
  await expect(dialog).toHaveCount(0)
  await expect(
    page.getByRole('button', { name: /Device verification/ }),
  ).toBeVisible()
  await page.getByRole('button', { name: /Device verification/ }).click()
  await expect(page.getByRole('dialog', { name: /Verifying/ })).toBeVisible()
})

test('inbound request appears as a chip and waits for Accept', async ({
  page,
  request,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto('/')
  await expectLive(page)
  await request.post('/__e2e/push-verification', {
    data: {
      account_id: ACCOUNT_ID,
      flow_id: 'flow-inbound',
      kind: 'requested',
      device_id: 'PHONE',
    },
  })
  await expect(
    page.getByRole('button', { name: /Device verification/ }),
  ).toBeVisible()
  await page.getByRole('button', { name: 'Verify PHONE' }).click()
  const dialog = page.getByRole('dialog')
  await expect(
    dialog.getByText(/Your other device asks to be verified/),
  ).toBeVisible()

  const accepted = page.waitForResponse((response) =>
    response.url().endsWith('/verify/flow-inbound/accept'),
  )
  await dialog.getByRole('button', { name: 'Accept', exact: true }).click()
  expect((await accepted).status()).toBe(204)
  await expect(dialog.getByText('Waiting for the other device…')).toBeVisible()
  await expect(
    dialog.getByRole('button', { name: 'Accept', exact: true }),
  ).toHaveCount(0)

  await request.post('/__e2e/push-verification', {
    data: {
      account_id: ACCOUNT_ID,
      flow_id: 'flow-inbound',
      kind: 'sas',
      device_id: 'PHONE',
    },
  })
  await expect(dialog.getByText('Dog')).toBeVisible()
})

test('Decline on an inbound row removes it without opening the modal', async ({
  page,
  request,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto('/')
  await expectLive(page)
  await request.post('/__e2e/push-verification', {
    data: {
      account_id: ACCOUNT_ID,
      flow_id: 'flow-decline',
      kind: 'requested',
      device_id: 'PHONE',
    },
  })
  await expect(page.getByRole('button', { name: 'Decline' })).toBeVisible()
  await page.getByRole('button', { name: 'Decline' }).click()
  await expect(page.getByRole('button', { name: 'Verify PHONE' })).toHaveCount(
    0,
  )
  await expect(page.getByRole('dialog')).toHaveCount(0)
})

test('the top bar button shows an icon where it hides its label', async ({
  page,
  request,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 390, height: 844 })
  await page.goto('/')
  await expectLive(page)
  await request.post('/__e2e/push-verification', {
    data: {
      account_id: ACCOUNT_ID,
      flow_id: 'flow-icon',
      kind: 'requested',
      device_id: 'PHONE',
    },
  })
  const button = page.getByRole('button', { name: /Device verification/ })
  const icon = button.locator('.topbar-icon')
  await expect(icon).toBeVisible()
  await expect(button.locator('.topbar-count-badge')).toHaveText('1')

  await page.setViewportSize({ width: 1400, height: 900 })
  await expect(icon).toBeHidden()
  await expect(button.getByText('Verification')).toBeVisible()
})

test('a double-click on Accept does not cancel the verification', async ({
  page,
  request,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto('/')
  await expectLive(page)
  let cancels = 0
  page.on('request', (sent) => {
    if (sent.method() === 'POST' && sent.url().endsWith('/cancel')) {
      cancels += 1
    }
  })
  await request.post('/__e2e/push-verification', {
    data: {
      account_id: ACCOUNT_ID,
      flow_id: 'flow-double',
      kind: 'requested',
      device_id: 'PHONE',
    },
  })
  await page.getByRole('button', { name: /^Verify PHONE/ }).click()
  const dialog = page.getByRole('dialog')
  await dialog.getByRole('button', { name: 'Accept' }).dblclick({ delay: 60 })

  await expect(
    dialog.getByRole('button', { name: 'Accepted' }),
  ).toHaveAttribute('aria-disabled', 'true')
  await expect(dialog.getByRole('button', { name: 'Cancel' })).toBeVisible()
  expect(cancels).toBe(0)
})

test('a verification card keeps a Matrix ID in one piece', async ({
  page,
  request,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1400, height: 900 })
  await page.goto('/')
  await expectLive(page)
  await request.post('/__e2e/push-verification', {
    data: {
      account_id: ACCOUNT_ID,
      flow_id: 'flow-card',
      kind: 'requested',
      user_id: '@someone.else:matrix.example',
      device_id: null,
    },
  })
  const card = page.locator('.verification-row')
  const name = card.getByText('Verify @someone.else:matrix.example')
  await expect(name).toBeVisible()
  const account = card.locator('.verification-account')
  const decline = card.getByRole('button', { name: 'Decline' })

  /** The vertical middle of each part, and how many lines the name takes. */
  const layout = async (width: number) => {
    await card.evaluate((element, px) => {
      element.style.width = `${px}px`
    }, width)
    const middle = async (part: typeof name) => {
      const box = (await part.boundingBox())!
      return box.y + box.height / 2
    }
    return {
      lines: await name.evaluate((element) => {
        const range = document.createRange()
        range.selectNodeContents(element)
        return new Set([...range.getClientRects()].map((r) => Math.round(r.y)))
          .size
      }),
      name: await middle(name),
      account: await middle(account),
      decline: await middle(decline),
      overflow: await card.evaluate((e) => e.scrollWidth - e.clientWidth),
    }
  }

  // The room list on an iPad at its default width: a line for each part.
  const narrow = await layout(320)
  expect(narrow.lines).toBe(1)
  expect(narrow.account).toBeGreaterThan(narrow.name + 10)
  expect(narrow.decline).toBeGreaterThan(narrow.account + 10)

  // Everything on one line where it fits.
  const wide = await layout(700)
  expect(wide.lines).toBe(1)
  expect(Math.abs(wide.account - wide.name)).toBeLessThan(5)
  expect(Math.abs(wide.decline - wide.name)).toBeLessThan(5)

  // The narrowest room list: the name may wrap, but nothing sticks out.
  expect((await layout(170)).overflow).toBeLessThanOrEqual(0)

  // The whole card opens the flow, except its button.
  await layout(320)
  const box = (await card.boundingBox())!
  const border = () =>
    card.evaluate((element) => getComputedStyle(element).borderTopColor)
  await decline.hover()
  const plain = await border()
  await card.hover({ position: { x: box.width / 2, y: box.height - 12 } })
  await expect.poll(border).not.toBe(plain)
  await card.click({ position: { x: box.width / 2, y: box.height - 12 } })
  await expect(page.getByRole('dialog')).toBeVisible()
})
