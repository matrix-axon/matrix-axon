import { expect, test } from '@playwright/test'
import {
  ACCOUNT_ID,
  ROOM_ID,
  ROOM_URL,
  expectRoomReady,
  shortcutForProject,
  signIn,
} from './helpers'

test('quotes selected lines, supports undo, and renders the sent quote', async ({
  page,
}, info) => {
  const draft = 'Intro\nFirst line\nSecond line\nAfter'
  const markdown = 'Intro\n> First line\n> Second line\n\nAfter'
  const eventId = '$sent-quote'
  let sent: Record<string, unknown>
  await page.route(/\/rooms\/[^/]+\/send$/, (route) => {
    sent = route.request().postDataJSON()
    return route.fulfill({ json: { data: { event_id: eventId } } })
  })
  await page.route(/\/events\/(?:%24|\$)sent-quote$/, (route) =>
    route.fulfill({
      json: {
        data: {
          account_id: ACCOUNT_ID,
          event_id: eventId,
          room_id: ROOM_ID,
          sender: '@me:hs',
          origin_ts: Date.now(),
          type: 'm.room.message',
          body: sent.body,
          content: { msgtype: 'm.text', ...sent },
          redacted: false,
          edited: false,
        },
      },
    }),
  )
  await signIn(page)
  await page.goto(ROOM_URL)
  await expectRoomReady(page)

  const field = page.getByRole('textbox', { name: /^Message/ })
  const mod = shortcutForProject(info.project.name, 'Control', 'Meta')
  await field.fill(draft)
  await field.evaluate((el: HTMLTextAreaElement) => {
    el.setSelectionRange(el.value.indexOf('irst'), el.value.indexOf('After'))
  })
  await field.press(`${mod}+Shift+Enter`)
  await expect(field).toHaveValue(markdown)
  await expect(field).toBeFocused()

  // Native undo follows the runner OS even under an emulated Apple profile.
  const nativeMod = process.platform === 'darwin' ? 'Meta' : 'Control'
  await field.press(`${nativeMod}+z`)
  await expect(field).toHaveValue(draft)
  await field.press(`${nativeMod}+Shift+z`)
  await expect(field).toHaveValue(markdown)

  await page.getByRole('button', { name: 'Send', exact: true }).click()
  const message = page.locator('[data-event-id="$sent-quote"] .body-html')
  const quote = message.locator('blockquote')
  await expect(quote).toBeVisible()
  expect(await quote.innerText()).toBe('First line\nSecond line')
  await expect(message.locator(':scope > p')).toHaveText(['Intro', 'After'])
  expect(sent).toMatchObject({
    body: markdown,
    format: 'org.matrix.custom.html',
  })
})
