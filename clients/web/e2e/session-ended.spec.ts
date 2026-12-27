import { expect, test, type WebSocketRoute } from '@playwright/test'
import {
  ACCOUNT_ID,
  ACCOUNT_ID_2,
  LIVE_TIMEOUT_MS,
  appUrl,
  expectRoomListReady,
  ignoreLateRouteErrors,
  signIn,
} from './helpers'

ignoreLateRouteErrors()

/**
 * A homeserver ends an account's session while Axon is open (ADR 0154): the
 * account's rooms go, a notice says why, and it leads to signing in again.
 */
for (const viewport of [
  { width: 1280, height: 800 },
  { width: 375, height: 667 },
]) {
  test(`a session ended by the homeserver is announced at ${viewport.width}px`, async ({
    page,
  }) => {
    await page.setViewportSize(viewport)
    let ended = false
    let socket: WebSocketRoute | undefined
    await page.routeWebSocket('**/v1/ws', (connection) => {
      connection.connectToServer()
      socket = connection
    })
    await page.route('**/v1/accounts', async (route) => {
      const response = await route.fetch()
      const body = await response.json()
      for (const account of body.data) {
        const signedOut = ended && account.account_id === ACCOUNT_ID
        account.state = signedOut ? 'deactivated' : account.state
        account.session_rejected_at = signedOut
          ? '2026-12-26T18:00:00+00:00'
          : null
      }
      await route.fulfill({ response, json: body })
    })
    await page.route(/\/v1\/rooms(\?|$)/, async (route) => {
      const response = await route.fetch()
      const body = await response.json()
      if (ended && Array.isArray(body.data)) {
        body.data = body.data.filter(
          (room: { account_id: string }) => room.account_id === ACCOUNT_ID_2,
        )
      }
      await route.fulfill({ response, json: body })
    })

    await signIn(page)
    await page.goto(appUrl('/'))
    await expectRoomListReady(page)
    const rows = page.locator(`.room-list a.room-link[href*="${ACCOUNT_ID}"]`)
    await expect(rows).not.toHaveCount(0)
    const notice = page.locator('.session-ended-banner')
    await expect(notice).toHaveCount(0)

    ended = true
    socket!.send(
      JSON.stringify({
        type: 'account.state_changed',
        account_id: ACCOUNT_ID,
        payload: {
          state: 'deactivated',
          session_rejected_at: '2026-12-26T18:00:00+00:00',
        },
      }),
    )
    await expect(notice).toBeVisible({ timeout: LIVE_TIMEOUT_MS })
    await expect(rows).toHaveCount(0)

    // Every control stays on screen, however long the Matrix ID.
    for (const control of await notice.locator('a, button').all()) {
      await expect(control).toBeInViewport({ ratio: 1 })
    }

    await notice.getByRole('link', { name: 'Sign in again' }).click()
    await expect(
      page.getByRole('heading', { name: /^Reactivate @/ }),
    ).toBeVisible()
    // Without the query, so a reload does not open the form again.
    await expect(page).toHaveURL(
      (url) => url.pathname + url.search === appUrl('/settings/accounts'),
    )
    await expect(notice).toHaveCount(0)
    await expect(
      page.getByText(/The homeserver ended this account’s session/),
    ).toBeVisible()

    await page.reload()
    await expect(
      page.getByRole('heading', { name: 'Add account' }),
    ).toBeVisible()
    await expect(
      page.getByRole('heading', { name: /^Reactivate @/ }),
    ).toHaveCount(0)
  })
}
