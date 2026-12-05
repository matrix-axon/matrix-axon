import { expect, test } from '@playwright/test'
import { appUrl, storageKey } from './helpers'

test('OAuth callback exchanges the code and enters the signed-in shell', async ({
  page,
}) => {
  await page.addInitScript(
    ({ key, callback }) => {
      sessionStorage.setItem(
        key,
        JSON.stringify({
          state: 'state-123',
          codeVerifier: 'verifier-123',
          provider: 'google',
          redirectUri: `${window.location.origin}${callback}`,
          createdAt: Date.now(),
        }),
      )
    },
    {
      key: storageKey('axon.oauth.pending'),
      callback: appUrl('/oauth/callback'),
    },
  )
  await page.goto(appUrl('/oauth/callback?code=code-1&state=state-123'))

  await expect(page.getByRole('navigation', { name: 'Rooms' })).toBeVisible()
  await expect(page.getByRole('link', { name: 'Settings' })).toBeVisible()
  // The callback leaves the address at the instance's home, base included.
  await expect(page).toHaveURL(new RegExp(`^[^/]+//[^/]+${appUrl('/')}$`))
  const session = await page.evaluate(
    (key) => localStorage.getItem(key),
    storageKey('axon.oauth.session'),
  )
  expect(session).toContain('e2e-oauth-access')
})
