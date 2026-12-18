import { expect, test, type Page } from '@playwright/test'
import {
  ACCOUNT_ID,
  ROOM_ID,
  ROOM_URL,
  signIn,
  ignoreLateRouteErrors,
} from './helpers'

ignoreLateRouteErrors()

/**
 * A silent, 0.1 s, 8 kHz mono WAV: the smallest thing every engine will accept
 * as audio. The test is about layout, not playback, so the bytes only have to
 * keep the element from being swapped for an error note.
 */
function silentWav(): Buffer {
  const samples = 800
  const header = Buffer.alloc(44)
  header.write('RIFF', 0)
  header.writeUInt32LE(36 + samples, 4)
  header.write('WAVEfmt ', 8)
  header.writeUInt32LE(16, 16)
  header.writeUInt16LE(1, 20) // PCM
  header.writeUInt16LE(1, 22) // mono
  header.writeUInt32LE(8000, 24)
  header.writeUInt32LE(8000, 28)
  header.writeUInt16LE(1, 32)
  header.writeUInt16LE(8, 34)
  header.write('data', 36)
  header.writeUInt32LE(samples, 40)
  return Buffer.concat([header, Buffer.alloc(samples, 0x80)])
}

/**
 * Regression: the audio player in the lightbox collapsed to zero width in
 * Chromium (Edge and Chrome), leaving an empty dialog. Its `width` was a
 * percentage (`min(360px, 100%)`) of a shrink-to-fit flex wrapper whose own
 * width came from the player, and Chromium resolves that cycle to nothing.
 * jsdom has no layout, so only a real engine can see it.
 */
async function openAudio(page: Page) {
  await page.route(/\/rooms\/[^/]+\/timeline(\?|$)/, (route) =>
    route.fulfill({
      json: {
        data: {
          events: [
            {
              account_id: ACCOUNT_ID,
              room_id: ROOM_ID,
              event_id: '$audio-preview',
              sender: '@alice:hs',
              origin_ts: Date.now(),
              arrival_order: 1,
              type: 'm.room.message',
              state_key: null,
              body: 'voice.wav',
              content: {
                msgtype: 'm.audio',
                body: 'voice.wav',
                filename: 'voice.wav',
                url: 'mxc://hs/audio-preview',
                info: { mimetype: 'audio/wav', size: 844 },
              },
              redacted: false,
              edited: false,
              edit_count: 0,
              relates_to: null,
              reactions: null,
            },
          ],
          next_cursor: null,
        },
      },
    }),
  )
  // The player streams from a ticket URL (ADR 0139 § 6), so issue one and
  // serve the bytes at the path it names.
  await page.route(
    /\/v1\/media\/[^/]+\/hs\/audio-preview\/stream-ticket$/,
    (route) =>
      route.fulfill({
        json: { data: { path: '/v1/media-stream/e2e-ticket' } },
      }),
  )
  await page.route(/\/v1\/media-stream\/e2e-ticket$/, (route) =>
    route.fulfill({ contentType: 'audio/wav', body: silentWav() }),
  )
  await signIn(page)
  await page.goto(ROOM_URL)
  await page
    .locator('[data-event-id="$audio-preview"]')
    .getByRole('button', { name: 'voice.wav', exact: true })
    .click()

  const audio = page.getByRole('dialog').locator('audio')
  // Attached, not visible: a zero-width element is not "visible", and that
  // is the very failure these guard, which should read as a width.
  await expect(audio).toHaveCount(1)
  return audio
}

test('the lightbox audio player has a usable width', async ({ page }) => {
  const audio = await openAudio(page)
  const box = await audio.boundingBox()
  expect(box?.width ?? 0).toBeGreaterThanOrEqual(280)
})

/**
 * The width is a fixed 360px, so the player must still give way on a screen
 * narrower than that. 280px rather than a phone's 320px: down to about 300px,
 * flex shrinking fits the player by itself, and only below that does Firefox
 * need `.media-player`'s `max-width: 100%` to keep it on screen.
 */
test('the lightbox audio player shrinks to fit a narrow screen', async ({
  page,
}) => {
  await page.setViewportSize({ width: 280, height: 640 })
  const audio = await openAudio(page)
  const box = (await audio.boundingBox())!
  expect(box.width).toBeGreaterThanOrEqual(240)
  expect(box.x).toBeGreaterThanOrEqual(0)
  expect(box.x + box.width).toBeLessThanOrEqual(280)
})
