import { createHash } from 'node:crypto'
import { expect, test } from '@playwright/test'
import { ACCOUNT_ID, appUrl, signIn } from './helpers'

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

  const firstUpload = await saveWithUpload()
  await expect(editor.getByRole('alert')).toContainText(
    'Display name saved. Could not save avatar.',
  )
  await expect(name).toHaveValue('New global name')
  await expect(preview).toHaveAttribute('src', /^blob:/)
  await expect(card.locator('.account-display-name')).toHaveText(
    'New global name',
  )

  const secondUpload = await saveWithUpload()
  await expect(editor).toHaveCount(0)
  await expect(edit).toBeFocused()
  await expect(card.locator('.card-head img')).toBeVisible()
  expect(avatarReads).toBeGreaterThanOrEqual(2)
  expect(names).toEqual(['New global name'])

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
  expect(names).toEqual(['New global name', ''])
  expect(removals).toBe(1)
})
