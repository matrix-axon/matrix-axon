import { createHash } from 'node:crypto'
import { expect, test, type Locator } from '@playwright/test'
import { ACCOUNT_ID, ACCOUNT_ID_2, appUrl, signIn } from './helpers'

const AVATAR = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==',
  'base64',
)

test('edits, retries, and clears the global Matrix profile', async ({
  page,
}) => {
  await signIn(page)
  const account = `**/v1/accounts/${ACCOUNT_ID}`
  const profile = {
    user_id: '@me:hs',
    display_name: 'Original name',
    avatar_url: null as string | null,
  }
  const names: string[] = []
  const appliedUploads: string[] = []
  let removals = 0
  let avatarReads = 0
  const staged = async () =>
    (await (await page.request.get('/__e2e/uploads')).json()).data
  const before = (await staged()).length

  await page.route(`${account}/users/*/profile`, (route) =>
    route.fulfill({ json: { data: profile } }),
  )
  await page.route(`${account}/profile/display_name`, async (route) => {
    expect(route.request().method()).toBe('PUT')
    profile.display_name = route.request().postDataJSON().display_name
    names.push(profile.display_name)
    await route.fulfill({ json: { data: {} } })
  })
  await page.route(`${account}/media/uploads/*`, (route) =>
    route.fulfill({ status: 204 }),
  )
  await page.route(`${account}/profile/avatar`, async (route) => {
    if (route.request().method() === 'DELETE') {
      removals += 1
      profile.avatar_url = null
    } else {
      expect(route.request().method()).toBe('PUT')
      appliedUploads.push(route.request().postDataJSON().upload_id)
      if (appliedUploads.length === 1) {
        await route.fulfill({
          status: 502,
          json: { error: { code: 'upstream_error', message: 'Try again' } },
        })
        return
      }
      profile.avatar_url = 'mxc://hs/account-avatar'
    }
    await route.fulfill({ json: { data: {} } })
  })
  await page.route(`**/v1/media/${ACCOUNT_ID}/hs/account-avatar**`, (route) => {
    avatarReads += 1
    // The profile write returns before Axon has synced a room membership
    // referencing the avatar. The first fetch can fail even with the new MXC.
    if (avatarReads === 1) return route.fulfill({ status: 404 })
    return route.fulfill({ contentType: 'image/png', body: AVATAR })
  })
  await page.route(`**/v1/accounts/${ACCOUNT_ID_2}/users/*/profile`, (route) =>
    route.fulfill({
      json: {
        data: {
          user_id: '@other:hs',
          display_name: 'Second account',
          avatar_url: 'mxc://hs/other-avatar',
        },
      },
    }),
  )
  await page.route(`**/v1/media/${ACCOUNT_ID_2}/hs/other-avatar**`, (route) =>
    route.fulfill({ contentType: 'image/png', body: AVATAR }),
  )
  await page.goto(appUrl('/settings/accounts'))

  const card = page.locator('li.card').filter({ hasText: profile.user_id })
  const edit = card.getByRole('button', { name: 'Edit profile' })
  await edit.click()
  const editor = card.getByRole('form', { name: /Edit profile/ })
  const name = editor.getByRole('textbox', { name: 'Display name' })
  const save = editor.getByRole('button', { name: 'Save profile' })
  const saveWithUpload = async () => {
    const [response] = await Promise.all([
      page.waitForResponse(
        (response) =>
          response.request().method() === 'POST' &&
          new URL(response.url()).pathname.endsWith(
            `/accounts/${ACCOUNT_ID}/media/uploads`,
          ),
      ),
      save.click(),
    ])
    return (await response.json()).data.upload_id
  }
  await expect(name).toHaveValue('Original name')
  await expect(save).toBeDisabled()
  await name.fill('New global name')

  await editor.getByLabel('Change avatar…').setInputFiles({
    name: 'wrong.png',
    mimeType: 'image/png',
    buffer: Buffer.from('this is text'),
  })
  await expect(editor.getByRole('alert')).toContainText('could not be read')
  await editor.getByLabel('Change avatar…').setInputFiles({
    name: 'avatar.png',
    mimeType: 'image/png',
    buffer: AVATAR,
  })
  const preview = editor.locator('img')
  await expect(preview).toHaveAttribute('src', /^blob:/)
  expect(await staged()).toHaveLength(before)

  const touch = await page.evaluate(
    () => matchMedia('(pointer: coarse)').matches,
  )
  const openAvatar = (avatar: Locator) =>
    touch ? avatar.tap() : avatar.click()
  const previewButton = editor.getByRole('button', {
    name: 'View the New global name avatar at full size',
  })
  await openAvatar(previewButton)
  const viewer = page.getByRole('dialog', { name: 'New global name avatar' })
  await expect(viewer.getByRole('img')).toHaveAttribute(
    'src',
    (await preview.getAttribute('src'))!,
  )
  await viewer.getByRole('button', { name: 'Close' }).click()
  await expect(viewer).toHaveCount(0)
  await expect(previewButton).toBeFocused()
  expect(await staged()).toHaveLength(before)

  const firstUpload = await saveWithUpload()
  await expect(editor.getByRole('alert')).toContainText(
    'Display name saved. Could not save avatar.',
  )
  await expect(name).toHaveValue('New global name')
  await expect(preview).toHaveAttribute('src', /^blob:/)

  const secondUpload = await saveWithUpload()
  await expect(editor).toHaveCount(0)
  await expect(edit).toBeFocused()
  await expect(card.locator('.account-display-name')).toHaveText(
    'New global name',
  )
  await expect(card.locator('.card-head img')).toBeVisible()
  expect(avatarReads).toBeGreaterThanOrEqual(2)
  expect(names).toEqual(['New global name'])

  const avatarButton = card.getByRole('button', {
    name: 'View the New global name avatar at full size',
  })
  await openAvatar(avatarButton)
  const savedAvatar = viewer.getByRole('img')
  await expect(savedAvatar).toBeVisible()
  const savedSrc = await savedAvatar.getAttribute('src')
  await expect(viewer.getByRole('button', { name: 'Close' })).toBeFocused()
  await page.keyboard.press('Escape')
  await expect(viewer).toHaveCount(0)
  await expect(avatarButton).toBeFocused()

  const otherAvatar = page.getByRole('button', {
    name: 'View the Second account avatar at full size',
  })
  await openAvatar(otherAvatar)
  const otherViewer = page.getByRole('dialog', {
    name: 'Second account avatar',
  })
  await expect(otherViewer.getByRole('img')).toBeVisible()
  expect(await otherViewer.getByRole('img').getAttribute('src')).not.toBe(
    savedSrc,
  )
  await otherViewer.getByRole('button', { name: 'Close' }).click()
  await expect(otherAvatar).toBeFocused()

  const uploads = (await staged()).slice(before)
  expect(uploads).toHaveLength(2)
  for (const upload of uploads) {
    expect(upload).toMatchObject({
      filename: 'avatar.png',
      kind: 'image',
      content_type: 'image/png',
      size_bytes: AVATAR.length,
      sha1: createHash('sha1').update(AVATAR).digest('hex'),
    })
  }
  expect(appliedUploads).toEqual([firstUpload, secondUpload])

  await edit.click()
  await expect(name).toHaveValue('New global name')
  await name.fill('')
  await editor.getByRole('button', { name: 'Remove avatar' }).click()
  await save.click()
  await expect(editor).toHaveCount(0)
  await expect(card.locator('.account-display-name')).toHaveCount(0)
  await expect(card.locator('.card-head img')).toHaveCount(0)
  await expect(avatarButton).toHaveCount(0)
  expect(names).toEqual(['New global name', ''])
  expect(removals).toBe(1)
})

test('shows an avatar that took effect despite a save timeout', async ({
  page,
}) => {
  await signIn(page)
  const account = `**/v1/accounts/${ACCOUNT_ID}`
  const profile = {
    user_id: '@me:hs',
    display_name: 'Original name',
    avatar_url: null as string | null,
  }
  const firstMediaRead = Promise.withResolvers<void>()
  let mediaReads = 0

  await page.route(`${account}/users/*/profile`, (route) =>
    route.fulfill({ json: { data: profile } }),
  )
  await page.route(`${account}/media/uploads/*`, (route) =>
    route.fulfill({ status: 204 }),
  )
  await page.route(`${account}/profile/avatar`, (route) => {
    expect(route.request().method()).toBe('PUT')
    profile.avatar_url = 'mxc://hs/timed-out-avatar'
    return route.fulfill({
      status: 504,
      json: {
        error: { code: 'gateway_timeout', message: 'Homeserver timed out' },
      },
    })
  })
  await page.route(
    `**/v1/media/${ACCOUNT_ID}/hs/timed-out-avatar**`,
    async (route) => {
      mediaReads += 1
      if (mediaReads === 1) {
        // Let both the card and viewer ask for the image before sync catches up.
        await firstMediaRead.promise
        return route.fulfill({ status: 404 })
      }
      return route.fulfill({ contentType: 'image/png', body: AVATAR })
    },
  )
  try {
    await page.goto(appUrl('/settings/accounts'))
    const card = page.locator('li.card').filter({ hasText: profile.user_id })
    await card.getByRole('button', { name: 'Edit profile' }).click()
    const editor = card.getByRole('form', { name: /Edit profile/ })
    await editor.getByLabel('Change avatar…').setInputFiles({
      name: 'timed-out-avatar.png',
      mimeType: 'image/png',
      buffer: AVATAR,
    })
    await editor.getByRole('button', { name: 'Save profile' }).click()
    await expect(editor.getByRole('alert')).toContainText(
      'Homeserver timed out',
    )
    await expect(editor.locator('img')).toBeVisible()
    await editor.getByRole('button', { name: 'Cancel' }).click()

    const avatar = card.getByRole('button', {
      name: 'View the Original name avatar at full size',
    })
    await avatar.click()
    const viewer = page.getByRole('dialog', { name: 'Original name avatar' })
    const close = viewer.getByRole('button', { name: 'Close' })
    await expect(close).toBeFocused()
    firstMediaRead.resolve()

    await expect(viewer.getByRole('img')).toBeVisible()
    await close.click()
    await expect(avatar.locator('img')).toBeVisible()
    expect(mediaReads).toBeGreaterThanOrEqual(2)
  } finally {
    firstMediaRead.resolve()
  }
})

test('phone account card groups controls and keeps long names contained', async ({
  page,
}) => {
  const userId = `@${'longname'.repeat(12)}:hs`
  const displayName = 'LongDisplayName'.repeat(9)
  await signIn(page)
  await page.setViewportSize({ width: 320, height: 740 })
  await page.route('**/v1/accounts', async (route) => {
    const response = await route.fetch()
    const { data } = await response.json()
    await route.fulfill({
      json: {
        data: [
          {
            ...data[0],
            user_id: userId,
            verified: true,
            device_id: 'DEVICE',
            own_identity_changed: true,
            exclude_insecure_devices: false,
            backup: {
              exists_on_server: true,
              this_device_uploading: true,
              backup_state: 'enabled',
              recovery_state: 'enabled',
            },
          },
        ],
      },
    })
  })
  await page.route(`**/v1/accounts/${ACCOUNT_ID}/users/*/profile`, (route) =>
    route.fulfill({
      json: {
        data: { user_id: userId, display_name: displayName, avatar_url: null },
      },
    }),
  )
  await page.goto(appUrl('/settings/accounts'))

  const card = page.locator('li.card').filter({ hasText: userId })
  const security = card.getByRole('button', { name: 'Security & recovery' })
  const details = card.getByRole('button', { name: 'Account details' })
  const actions = card.getByRole('button', { name: 'Account actions' })
  for (const toggle of [security, details, actions]) {
    await expect(toggle).toHaveAttribute('aria-expanded', 'false')
  }
  await expect(card.locator('.trust-warning')).toBeVisible()
  await expect(card.locator('.account-display-name')).toHaveText(displayName)
  await expect(card.getByRole('button', { name: 'Verify device' })).toHaveCount(
    0,
  )
  await expect(card.getByRole('button', { name: 'Log out' })).toHaveCount(0)

  const edit = card.getByRole('button', { name: 'Edit profile' })
  await edit.click()
  const editor = card.getByRole('form', { name: /Edit profile/ })
  await expect(
    editor.getByRole('textbox', { name: 'Display name' }),
  ).toBeFocused()
  await expect(card.locator('.room-avatar')).toHaveCount(1)
  const pickerActions = editor.locator('.avatar-picker-actions')
  const heights = await pickerActions.evaluate((actions) =>
    [...actions.children].map((el) => el.getBoundingClientRect().height),
  )
  expect(heights[0]).toBeGreaterThanOrEqual(44)
  expect(heights[0]).toBe(heights[1])
  await editor.getByRole('button', { name: 'Cancel' }).click()
  await expect(edit).toBeFocused()

  await security.click()
  await expect(
    card.getByRole('button', { name: 'Verify device' }),
  ).toBeVisible()
  await expect(
    card.getByRole('button', { name: 'Enable backup' }),
  ).toBeVisible()
  await expect(card.getByRole('status', { name: '4S status' })).toHaveText('On')
  await expect(
    card.getByRole('status', { name: 'Exclude insecure devices status' }),
  ).toHaveText('Off')
  await card.getByRole('button', { name: 'Recover keys' }).click()
  await expect(card.getByLabel('Recovery key')).toBeFocused()
  await card.getByRole('button', { name: 'Recover keys' }).click()
  await expect(card.getByLabel('Recovery key')).toHaveCount(0)

  await details.click()
  await expect(
    card.getByRole('button', { name: 'Copy account ID' }),
  ).toBeVisible()
  await expect(
    card.getByRole('button', { name: 'Copy homeserver URL' }),
  ).toBeVisible()
  await expect(
    card.getByRole('button', { name: 'Copy device ID' }),
  ).toBeVisible()

  await actions.click()
  await expect(card.getByRole('button', { name: 'Log out' })).toBeVisible()
  await card.getByRole('button', { name: 'Delete', exact: true }).click()
  await expect(
    card.getByRole('button', { name: 'Confirm delete' }),
  ).toBeVisible()
  await expect(
    card.getByText(`Delete ${userId} from axon permanently?`),
  ).toBeVisible()
  expect(await card.evaluate((el) => el.scrollWidth - el.clientWidth)).toBe(0)
  await card.getByRole('button', { name: 'Cancel' }).click()
  await expect(
    card.getByRole('button', { name: 'Confirm delete' }),
  ).toHaveCount(0)

  if (await page.evaluate(() => matchMedia('(pointer: coarse)').matches)) {
    await page.setViewportSize({ width: 932, height: 430 })
    await expect(security).toBeVisible()
    expect(await card.evaluate((el) => el.scrollWidth - el.clientWidth)).toBe(0)
  }

  await page.goto(appUrl(`/settings/accounts?recover=${ACCOUNT_ID}`))
  await expect(security).toHaveAttribute('aria-expanded', 'true')
  await expect(card.getByLabel('Recovery key')).toBeFocused()
})
