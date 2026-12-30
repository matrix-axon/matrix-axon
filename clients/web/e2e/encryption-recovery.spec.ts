import { expect, test } from '@playwright/test'
import type { EncryptionRecoveryRequest } from '../src/api/encryption-recovery'
import {
  ACCOUNT_ID,
  ROOM_URL,
  appUrl,
  expectRoomReady,
  signIn,
} from './helpers'

const key = 'EsT1 t3bE JPZs Bz9H xApv jfQh PY9X gmGM bhbN Kz2L 2t9n aeKB'

test('keeps the one-time key on screen until the saved key matches', async ({
  page,
}) => {
  const actions: EncryptionRecoveryRequest[] = []
  const accountPath = '/settings/accounts'
  let recoveryState = 'disabled'
  await page.route('**/v1/accounts', async (route) => {
    const response = await route.fetch()
    const body = await response.json()
    for (const account of body.data) {
      if (account.account_id === ACCOUNT_ID) {
        account.backup = {
          recovery_state: recoveryState,
          backup_state: 'enabled',
          exists_on_server: true,
          this_device_uploading: true,
        }
      }
    }
    await route.fulfill({ response, json: body })
  })
  await page.route(
    `**/v1/accounts/${ACCOUNT_ID}/encryption/recovery`,
    (route) => {
      actions.push(route.request().postDataJSON() as EncryptionRecoveryRequest)
      return route.fulfill({
        json: { data: { status: 'complete', recovery_key: key } },
      })
    },
  )
  await signIn(page)
  await page.goto(appUrl(`${accountPath}?setupRecovery=${ACCOUNT_ID}`))

  const card = page.locator('li.card').filter({ hasText: '@me:hs' })
  const setup = card.getByRole('button', { name: 'Set up encryption recovery' })
  await expect(setup).toBeVisible()
  await expect(setup).toBeFocused()
  const security = card.getByRole('button', { name: 'Security & recovery' })
  if (await security.isVisible()) {
    await security.press('Enter')
    await expect(setup).toBeHidden()
    await security.press('Enter')
    await expect(setup).toBeVisible()
    await expect(security).toBeFocused()
  }
  await setup.click()

  const dialog = page.getByRole('dialog', {
    name: 'Set up encryption recovery',
  })
  await Promise.all([
    page.waitForResponse((response) => response.url().endsWith('/v1/accounts')),
    dialog.getByRole('button', { name: 'Set up', exact: true }).click(),
  ])
  const keyDialog = page.getByRole('dialog', { name: 'Save your recovery key' })
  await expect(keyDialog.getByText(key)).toBeVisible()
  await page.keyboard.press('Escape')
  await expect(keyDialog).toBeVisible()
  await keyDialog.getByRole('button', { name: 'Verify saved key' }).click()

  const saved = keyDialog.getByLabel('Saved recovery key')
  await expect(saved).toBeFocused()
  await expect(keyDialog.getByText(key)).toHaveCount(0)
  const done = keyDialog.getByRole('button', { name: 'Done' })
  await expect(done).toBeDisabled()
  await expect(done).toHaveAccessibleDescription(/enter.*to enable Done/i)
  await saved.fill(key.toLowerCase())
  await expect(keyDialog.getByRole('status')).toContainText('does not match')
  await expect(saved).toHaveAttribute('aria-invalid', 'true')
  await expect(done).toHaveAccessibleDescription(/does not match/)
  const splitAt = key.indexOf(' gmGM')
  await saved.fill(key.slice(0, splitAt))
  await expect(done).toHaveAccessibleDescription(/enter.*to enable Done/i)
  await expect(saved).toHaveAttribute('aria-invalid', 'false')
  await expect(done).toBeDisabled()
  // A synthetic paste cannot insert into the native field. Check that the
  // dialog allows the default action, then insert the suffix at the caret.
  expect(
    await saved.evaluate((input) =>
      input.dispatchEvent(
        new Event('paste', { bubbles: true, cancelable: true }),
      ),
    ),
  ).toBe(true)
  await page.keyboard.insertText(key.slice(splitAt))
  await expect(keyDialog.getByRole('status')).toContainText('keys match')
  await expect(saved).toHaveAttribute('aria-invalid', 'false')
  recoveryState = 'enabled'
  await done.click()
  await expect(keyDialog).toBeHidden()
  await expect(
    card.getByRole('button', { name: 'Reset encryption recovery' }),
  ).toBeFocused()
  expect(actions).toEqual([{ action: 'setup' }])
})

test('keeps a submitted result across navigation within Axon', async ({
  page,
}) => {
  let deliver = () => {}
  const pending = new Promise<void>((resolve) => {
    deliver = resolve
  })
  await page.route(
    `**/v1/accounts/${ACCOUNT_ID}/encryption/recovery`,
    async (route) => {
      await pending
      await route.fulfill({
        json: { data: { status: 'complete', recovery_key: key } },
      })
    },
  )
  await signIn(page)
  await page.goto(ROOM_URL)
  await page.getByRole('link', { name: 'Settings', exact: true }).click()
  await page.getByRole('link', { name: 'Accounts', exact: true }).click()
  const card = page.locator('li.card').filter({ hasText: '@me:hs' })
  const security = card.getByRole('button', { name: 'Security & recovery' })
  if (await security.isVisible()) await security.click()
  await card.getByRole('button', { name: 'Set up encryption recovery' }).click()

  const dialog = page.getByRole('dialog', {
    name: 'Set up encryption recovery',
  })
  await dialog.getByRole('button', { name: 'Set up', exact: true }).click()
  await expect(dialog.getByRole('status')).toContainText(
    'Keep this window open',
  )
  await page.evaluate(() => history.back())
  await expect(page).toHaveURL(/\/settings(?:\/general)?$/)
  deliver()
  await expect(
    page.getByRole('dialog', { name: 'Save your recovery key' }).getByText(key),
  ).toBeVisible()
})

test('a refused send opens setup for its account and remains available to retry', async ({
  page,
}) => {
  const message = 'Keep this message while setting up recovery'
  const sends: unknown[] = []
  await page.route('**/v1/accounts/*/rooms/*/send', (route) => {
    sends.push(route.request().postDataJSON())
    return route.fulfill({
      status: 409,
      json: {
        error: { code: 'cross_signing_not_set_up', message: 'Trust refused' },
      },
    })
  })
  await signIn(page)
  await page.goto(ROOM_URL)
  await expectRoomReady(page)
  await page.getByRole('textbox', { name: /^Message/ }).fill(message)
  await page.getByRole('button', { name: 'Send', exact: true }).click()
  await page.getByRole('link', { name: 'Set up encryption recovery' }).click()
  await expect(page).toHaveURL(
    new RegExp(`/settings/accounts\\?setupRecovery=${ACCOUNT_ID}$`),
  )
  const account = page.locator('li.card').filter({ hasText: '@me:hs' })
  await expect(
    account.getByRole('button', { name: 'Set up encryption recovery' }),
  ).toBeFocused()
  expect(sends).toHaveLength(1)

  await page.evaluate(() => history.back())
  const row = page.locator('.event-row', { hasText: message })
  await row.getByRole('button', { name: 'Retry', exact: true }).click()
  await expect.poll(() => sends.length).toBe(2)
  expect(sends[1]).toEqual(sends[0])
})

test('checks and imports room-key backups before a reset', async ({ page }) => {
  const actions: EncryptionRecoveryRequest[] = []
  const version = {
    version: '1',
    total: 3,
    comparison: 'decrypted',
    covered: 1,
    missing: 2,
    narrower: 0,
    unverified: 0,
    importable: true,
    rooms: [{ room_id: '!other:hs', missing: 2, narrower: 0 }],
  }
  const report = {
    revision: 'fixture',
    outcome: 'keys_at_risk',
    complete: true,
    versions_complete: true,
    can_import: true,
    versions: [version],
  }
  await page.route('**/v1/accounts', async (route) => {
    const response = await route.fetch()
    const body = await response.json()
    for (const account of body.data) {
      if (account.account_id === ACCOUNT_ID) {
        account.backup = {
          recovery_state: 'enabled',
          backup_state: 'enabled',
          exists_on_server: true,
          this_device_uploading: true,
        }
      }
    }
    await route.fulfill({ response, json: body })
  })
  const backup = `**/v1/accounts/${ACCOUNT_ID}/backup`
  await page.route(`${backup}/coverage`, (route) =>
    route.fulfill({ json: { data: report } }),
  )
  await page.route(`${backup}/import`, (route) =>
    route.fulfill({
      json: {
        data: {
          imported: 2,
          failed: 0,
          coverage: {
            ...report,
            outcome: 'covered',
            can_import: false,
            versions: [
              {
                ...version,
                covered: 3,
                missing: 0,
                importable: false,
                rooms: [],
              },
            ],
          },
        },
      },
    }),
  )
  await page.route(
    `**/v1/accounts/${ACCOUNT_ID}/encryption/recovery`,
    (route) => {
      actions.push(route.request().postDataJSON() as EncryptionRecoveryRequest)
      return route.fulfill({
        json: { data: { status: 'confirm_reset', flow_id: ACCOUNT_ID } },
      })
    },
  )
  await signIn(page)
  await page.goto(appUrl(`/settings/accounts?resetRecovery=${ACCOUNT_ID}`))

  const dialog = page.getByRole('dialog', { name: 'Reset encryption recovery' })
  await page
    .locator('li.card')
    .filter({ hasText: '@me:hs' })
    .getByRole('button', { name: 'Reset encryption recovery' })
    .click()
  await dialog.getByRole('button', { name: 'Review reset' }).click()
  await expect(dialog.getByText('1 of 3 keys, 2 missing')).toBeVisible()
  const panel = dialog.locator('.encryption-recovery-dialog')
  expect(
    await panel.evaluate((node) => node.scrollWidth <= node.clientWidth),
  ).toBe(true)
  await dialog.getByRole('button', { name: 'Import keys to Axon' }).click()
  await expect(dialog.getByText('Imported 2 keys.')).toBeVisible()
  expect(actions).toEqual([])
  await dialog.getByRole('button', { name: 'Continue to reset' }).click()
  await expect(
    dialog.getByRole('button', { name: 'Reset encryption recovery' }),
  ).toBeVisible()
  expect(actions).toEqual([
    { action: 'prepare_reset', backup_revision: 'fixture' },
  ])
})
