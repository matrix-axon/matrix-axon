import { expect, test } from '@playwright/test'
import { signIn } from './helpers'

test('the DM form fits its pane and offers both encryption choices', async ({
  page,
}) => {
  await signIn(page)
  await page.goto('/rooms/dm')

  const encryption = page.getByRole('combobox', { name: 'Encryption' })
  await expect(encryption).toHaveValue('encrypted')
  await encryption.selectOption({ label: 'Unencrypted' })
  await expect(encryption).toHaveValue('unencrypted')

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
})
