import { expect, test, type Page, type WebSocketRoute } from '@playwright/test'
import { ACCOUNT_ID, expectLive, ROOM_ID, ROOM_URL, signIn } from './helpers'

type Answer = { id: string; text: string; count: number; voters?: string[] }

const LIE = 'Pizza was cancelled'

function row(id: string, minute: number, overrides: Record<string, unknown>) {
  return {
    account_id: ACCOUNT_ID,
    room_id: ROOM_ID,
    event_id: id,
    sender: '@bob:hs',
    arrival_order: minute + 1,
    origin_ts: 1_800_000_000_000 + minute * 60_000,
    type: 'm.room.message',
    body: '',
    content: {},
    relates_to: null,
    redacted: false,
    edited: false,
    edit_count: 0,
    ...overrides,
  }
}

/** The composer button that opens the menu of things to insert. */
const MENU = 'Emoji, sticker or poll'

/** A room holding one poll, whose votes the fake server counts. */
async function openPollRoom(page: Page, poll: Record<string, unknown> = {}) {
  let socket: WebSocketRoute | undefined
  const state = {
    event_id: '$poll:hs',
    question: 'What should we have for lunch on Friday?',
    kind: 'disclosed',
    max_selections: 1,
    answers: [
      { id: 'a', text: 'Pizza', count: 2 },
      { id: 'b', text: 'Sushi', count: 1 },
      { id: 'c', text: 'Sandwiches from the place on the corner', count: 0 },
    ] as Answer[],
    voter_count: 3,
    my_answers: [] as string[],
    undecryptable_count: 0,
    closed_at: null as number | null,
    end_event_id: null as string | null,
    thread_root: null,
    ...poll,
  }
  const frame = (type: string, payload: unknown) =>
    socket!.send(JSON.stringify({ type, account_id: ACCOUNT_ID, payload }))
  const changed = () =>
    frame('poll.changed', { room_id: ROOM_ID, event_id: state.event_id })

  await page.routeWebSocket('**/v1/ws', (connection) => {
    socket = connection
    connection.connectToServer()
  })
  await page.route('**/v1/capabilities', (route) =>
    route.fulfill({ json: { data: { polls: true } } }),
  )
  await page.route('**/timeline?*', (route) =>
    route.fulfill({
      json: {
        data: {
          events: [
            row('$poll:hs', 1, {
              type: 'org.matrix.msc3381.poll.start',
              body: state.question,
              poll: state,
            }),
            row('$hello:hs', 0, { body: 'Lunch?' }),
          ],
          next_cursor: null,
        },
      },
    }),
  )
  await page.route('**/events/*/poll', (route) =>
    route.fulfill({
      json: {
        data: {
          ...state,
          answers: state.answers.map((answer) => ({
            ...answer,
            voters: answer.id === 'a' ? ['@bob:hs', '@carol:hs'] : [],
          })),
        },
      },
    }),
  )
  await page.route('**/polls/*/votes', async (route) => {
    const { answer_ids } = route.request().postDataJSON() as {
      answer_ids: string[]
    }
    const had = state.my_answers.length > 0 ? 1 : 0
    state.answers = state.answers.map((answer) => ({
      ...answer,
      count:
        answer.count +
        Number(answer_ids.includes(answer.id)) -
        Number(state.my_answers.includes(answer.id)),
    }))
    state.voter_count += Number(answer_ids.length > 0) - had
    state.my_answers = answer_ids
    await route.fulfill({ json: { data: { event_id: '$vote:hs' } } })
    changed()
  })
  await signIn(page)
  await page.goto(ROOM_URL)
  await expectLive(page)
  const card = page.locator('.room-stream .poll')
  await expect(card).toBeVisible()
  return { state, frame, changed, card }
}

test('votes, changes the vote and withdraws it', async ({ page }) => {
  const { card } = await openPollRoom(page)
  const pizza = card.getByRole('button', { name: /Pizza/ })
  const sushi = card.getByRole('button', { name: /Sushi/ })
  await expect(pizza).toContainText('2 votes')

  await pizza.click()
  await expect(pizza).toContainText('3 votes')
  await expect(pizza).toHaveAttribute('aria-pressed', 'true')
  await expect(card).toContainText('4 people voted')

  await sushi.click()
  await expect(sushi).toContainText('2 votes')
  await expect(pizza).toContainText('2 votes')
  await expect(pizza).toHaveAttribute('aria-pressed', 'false')

  await card.getByRole('button', { name: 'Remove vote' }).click()
  await expect(sushi).toContainText('1 vote')
  await expect(card).toContainText('3 people voted')
  await expect(card.getByRole('button', { name: 'Remove vote' })).toHaveCount(0)

  await card.getByRole('button', { name: 'Show who voted' }).click()
  await expect(card.locator('dd').first()).toContainText(/bob/i)
})

test('several answers are collected first, and nothing overflows', async ({
  page,
}) => {
  const { card, state } = await openPollRoom(page, {
    kind: 'undisclosed',
    max_selections: 2,
    answers: [
      { id: 'a', text: 'Pizza' },
      { id: 'b', text: 'Sushi' },
      { id: 'c', text: 'S'.repeat(120) },
    ],
  })
  await expect(card).toContainText('not anonymous')
  await expect(card).not.toContainText(/\d votes?/)
  await card.getByRole('button', { name: /Pizza/ }).click()
  await card.getByRole('button', { name: /Sushi/ }).click()
  await expect(card.getByRole('button', { name: /SSS/ })).toHaveAttribute(
    'aria-disabled',
    'true',
  )
  expect(state.my_answers).toEqual([])
  await card.getByRole('button', { name: 'Vote', exact: true }).click()
  await expect(card.getByRole('button', { name: 'Remove vote' })).toBeVisible()
  expect(state.my_answers).toEqual(['a', 'b'])
  expect(
    await card.evaluate((element) => element.scrollWidth - element.clientWidth),
  ).toBeLessThanOrEqual(1)
})

test('only the end that closed the poll gets a row, in our words', async ({
  page,
}) => {
  const { card, state, frame, changed } = await openPollRoom(page)
  const end = (id: string, minute: number) =>
    row(id, minute, {
      type: 'org.matrix.msc3381.poll.end',
      body: null,
      content: { msgtype: 'm.text', body: LIE },
      relates_to: { rel_type: 'm.reference', event_id: '$poll:hs' },
    })
  // Someone who may not end the poll says that they did.
  frame('timeline.event', end('$fake:hs', 2))
  frame('timeline.event', row('$after:hs', 3, { body: 'Nice try' }))
  await expect(page.locator('.room-stream').getByText('Nice try')).toBeVisible()
  await expect(card.getByRole('button', { name: /Pizza/ })).toBeVisible()

  state.closed_at = 1_800_000_240_000
  state.end_event_id = '$end:hs'
  frame('timeline.event', end('$end:hs', 4))
  changed()
  const closing = page.locator('.room-stream .poll-end')
  await expect(closing).toHaveCount(1)
  await expect(closing).toContainText(`Poll ended: ${state.question}`)
  await expect(closing).toContainText('Most votes: Pizza (2 votes)')
  await expect(card.getByRole('button', { name: /Pizza/ })).toHaveCount(0)
  await expect(page.locator('[data-event-id="$fake:hs"]')).toHaveCount(0)
  await expect(page.getByText(LIE)).toHaveCount(0)
})

test('creates a poll, and keeps it when the send fails', async ({ page }) => {
  await openPollRoom(page)
  const sent: Record<string, unknown>[] = []
  let up = false
  await page.route('**/rooms/*/polls', async (route) => {
    sent.push(route.request().postDataJSON() as Record<string, unknown>)
    await (up
      ? route.fulfill({ json: { data: { event_id: '$new:hs' } } })
      : route.fulfill({
          status: 502,
          json: { error: { code: 'upstream', message: 'no answer' } },
        }))
  })
  const stream = page.locator('.room-stream')
  await stream.getByRole('button', { name: MENU }).click()
  await stream.getByRole('menuitem', { name: 'Poll' }).click()
  const dialog = page.getByRole('dialog', { name: 'New poll' })
  await expect(dialog.getByLabel('Question')).toBeFocused()
  // Enter goes from field to field, and adds one after the last.
  await page.keyboard.type('Where to?')
  for (const answer of ['The usual', 'Somewhere new', 'S'.repeat(150)]) {
    await page.keyboard.press('Enter')
    await page.keyboard.type(answer)
  }
  await expect(dialog.getByLabel('Answer 3', { exact: true })).toBeFocused()
  await dialog.getByLabel('Answers each person can pick').selectOption('2')
  const hide = dialog.getByLabel('Hide results until the poll ends')
  await hide.check()
  // Nor does Enter here send it.
  await hide.press('Enter')
  await expect(dialog).toBeVisible()
  await expect(hide).toBeChecked()
  const panel = dialog.locator('.overlay-panel')
  expect(
    await panel.evaluate(
      (element) => element.scrollWidth - element.clientWidth,
    ),
  ).toBeLessThanOrEqual(1)
  expect(sent).toEqual([])
  await dialog.getByRole('button', { name: 'Send poll' }).click()

  await expect(dialog).toHaveCount(0)
  await expect(stream.getByText(/may not have been sent/)).toBeVisible()
  await stream.getByRole('button', { name: 'Edit poll' }).click()
  await expect(dialog.getByLabel('Answer 2', { exact: true })).toHaveValue(
    'Somewhere new',
  )
  // The dialog takes the focus and starts to listen for Escape after it shows.
  await expect(dialog.getByLabel('Question')).toBeFocused()
  await page.keyboard.press('Escape')
  await expect(dialog).toHaveCount(0)
  up = true
  await stream.getByRole('button', { name: 'Retry' }).press('Enter')
  await expect(stream.locator('.new-poll-status')).toHaveCount(0)
  // The button went, and the focus stayed next to the composer.
  await expect(stream.locator('.new-poll-area')).toBeFocused()
  expect(sent).toHaveLength(2)
  expect(sent[1]).toEqual(sent[0])
  expect(sent[0]).toMatchObject({
    question: 'Where to?',
    answers: ['The usual', 'Somewhere new', 'S'.repeat(150)],
    kind: 'undisclosed',
    max_selections: 2,
  })
})

test('ends a poll that the account may end', async ({ page }) => {
  await page.route('**/power_levels', (route) =>
    route.fulfill({ json: { data: { own_level: 50, redact: 50 } } }),
  )
  const { card, state, changed } = await openPollRoom(page)
  let ends = 0
  await page.route('**/polls/*/end', async (route) => {
    ends += 1
    state.closed_at = 1_800_000_240_000
    state.end_event_id = '$end:hs'
    await route.fulfill({ json: { data: { event_id: '$end:hs' } } })
    changed()
  })
  // Enter held down asks, and does not answer too.
  await card.getByRole('button', { name: 'End poll' }).focus()
  for (let press = 0; press < 5; press += 1) await page.keyboard.down('Enter')
  await page.keyboard.up('Enter')
  await expect(
    card.getByRole('button', { name: 'End for everyone' }),
  ).toBeVisible()
  expect(ends).toBe(0)
  await card.getByRole('button', { name: 'End for everyone' }).press('Enter')
  await expect(card).toContainText('Poll ended')
  await expect(card).toBeFocused()
  await expect(card.getByRole('button', { name: /Pizza/ })).toHaveCount(0)
  await expect(card.getByRole('button', { name: 'End poll' })).toHaveCount(0)
  expect(ends).toBe(1)
})

test('offers polls in the composer menu on a phone', async ({ page }) => {
  await page.setViewportSize({ width: 320, height: 568 })
  await openPollRoom(page)
  const stream = page.locator('.room-stream')
  const menu = stream.getByRole('button', { name: MENU })
  const offCenter = await stream
    .locator('.composer-attach')
    .evaluateAll((buttons) =>
      buttons.map((button) => {
        const box = button.getBoundingClientRect()
        const icon = button.querySelector('svg')!.getBoundingClientRect()
        return Math.abs(icon.x + icon.width / 2 - (box.x + box.width / 2))
      }),
    )
  expect(offCenter).toHaveLength(2)
  expect(Math.max(...offCenter)).toBeLessThan(0.5)
  await menu.click()
  const item = stream.getByRole('menuitem', { name: 'Poll' })
  await expect(item).toBeInViewport({ ratio: 1 })
  await item.click()
  const dialog = page.getByRole('dialog', { name: 'New poll' })
  await expect(dialog.getByLabel('Question')).toBeFocused()
  await page.keyboard.press('Escape')
  await expect(dialog).toHaveCount(0)
  await expect(menu).toBeFocused()
})

test('a tall composer has a button each, without re-wrapping the draft', async ({
  page,
}) => {
  await page.setViewportSize({ width: 1280, height: 720 })
  await openPollRoom(page)
  const composer = page.locator('.room-stream .composer')
  const field = composer.locator('textarea')
  const menu = composer.getByRole('button', { name: MENU })
  const separate = ['Emoji', 'Send sticker', 'Create a poll'].map((name) =>
    composer.getByRole('button', { name, exact: true }),
  )
  const width = async () => (await field.boundingBox())!.width
  await field.fill('one\ntwo')
  await expect(menu).toBeVisible()
  const before = await width()
  await field.press('Shift+Enter')
  await expect(menu).toHaveCount(0)
  for (const button of separate) await expect(button).toBeVisible()
  expect(Math.abs((await width()) - before)).toBeLessThan(1)
  // The buttons fit beside the field, and do not raise the row above it.
  const [form, box] = [
    (await composer.locator('form').boundingBox())!,
    (await field.boundingBox())!,
  ]
  expect(Math.abs(form.height - box.height)).toBeLessThanOrEqual(1)

  await separate[2].click()
  const dialog = page.getByRole('dialog', { name: 'New poll' })
  await expect(dialog.getByLabel('Question')).toBeFocused()
  await page.keyboard.press('Escape')
  await expect(separate[2]).toBeFocused()
  await field.fill('one')
  await expect(menu).toBeVisible()
  await expect(separate[0]).toHaveCount(0)
})
