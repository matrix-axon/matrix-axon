/** Creating a poll from the room's composer and a thread's (ADR 0155). */
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from '@testing-library/preact'
import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import { LocationProvider, Route, Router } from 'preact-iso'
import { afterAll, afterEach, beforeAll, expect, it } from 'vitest'
import { ServicesContext } from '../services'
import { POLL_ACCOUNT, POLL_ROOM, pollStart } from '../test/polls'
import { roomPageReadHandlers } from '../test/room-details'
import { TEST_BASE_URL, testServices } from '../test/services'
import { RoomPage } from './RoomPage'

const server = setupServer(...roomPageReadHandlers(TEST_BASE_URL))
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
let opened: ReturnType<typeof testServices> | null = null
afterEach(() => {
  cleanup()
  opened?.ephemeralSender.resetSession()
  server.resetHandlers()
  window.history.replaceState(null, '', '/')
})
afterAll(() => server.close())

const message = pollStart({
  event_id: '$hello',
  type: 'm.room.message',
  body: 'Hungry?',
  content: { msgtype: 'm.text', body: 'Hungry?' },
})

const mine = pollStart({
  ...message,
  event_id: '$mine',
  sender: '@me:hs',
  arrival_order: message.arrival_order + 1,
  origin_ts: message.origin_ts + 1,
  body: 'Always',
  content: { msgtype: 'm.text', body: 'Always' },
})

async function openRoom({ polls = true, thread = false } = {}) {
  const v1 = `${TEST_BASE_URL}/v1`
  const room = `${v1}/accounts/:accountId/rooms/:roomId`
  const sent: Record<string, unknown>[] = []
  const answer = { status: 200 }
  server.use(
    http.get(`${v1}/capabilities`, () =>
      HttpResponse.json({ data: { polls } }),
    ),
    http.post(`${room}/polls`, async ({ request }) => {
      sent.push((await request.json()) as Record<string, unknown>)
      return answer.status === 200
        ? HttpResponse.json({ data: { event_id: '$new' } })
        : HttpResponse.json(
            { error: { code: 'nope', message: 'no luck' } },
            { status: answer.status },
          )
    }),
    http.post(`${room}/read`, () => HttpResponse.json({ data: {} })),
    http.put(`${room}/typing`, () => HttpResponse.json({ data: {} })),
    http.get(`${v1}/invites`, () => HttpResponse.json({ data: [] })),
    http.get(`${v1}/rooms`, () =>
      HttpResponse.json({
        data: [
          {
            account_id: POLL_ACCOUNT,
            account_user_id: '@me:hs',
            room_id: POLL_ROOM,
            name: 'Ops',
            last_activity_ts: 1000,
            last_event_id: '$hello',
            notification_count: 0,
            highlight_count: 0,
          },
        ],
      }),
    ),
    http.get(`${room}/timeline`, () =>
      HttpResponse.json({
        data: { events: [mine, message], next_cursor: null },
      }),
    ),
    http.get(`${room}/threads`, () => HttpResponse.json({ data: [] })),
    http.get(`${room}/threads/:rootId/timeline`, () =>
      HttpResponse.json({ data: { events: [], next_cursor: null } }),
    ),
    http.get(`${v1}/accounts/:accountId/events/:eventId`, () =>
      HttpResponse.json({ data: message }),
    ),
    http.get(`${room}/pinned`, () => HttpResponse.json({ data: [] })),
    http.get(`${room}/members`, () => HttpResponse.json({ data: [] })),
    http.get(`${v1}/devices/:deviceId/state/:namespace`, () =>
      HttpResponse.json({ data: { namespace: 'read_markers', entries: {} } }),
    ),
    http.put(`${v1}/devices/:deviceId/state/:namespace`, () =>
      HttpResponse.json({ data: { updated_at: '2026-09-03T16:00:00Z' } }),
    ),
  )
  window.history.replaceState(
    null,
    '',
    `/${POLL_ACCOUNT}/rooms/${encodeURIComponent(POLL_ROOM)}` +
      (thread ? '?thread=%24hello' : ''),
  )
  const services = testServices({ now: () => 5000 })
  opened = services
  services.capabilities.refresh()
  await waitFor(() => expect(services.capabilities.polls.value).toBe(polls))
  render(
    <ServicesContext.Provider value={services}>
      <LocationProvider>
        <Router>
          <Route path="/:accountId/rooms/:roomId" component={RoomPage} />
          <Route default component={RoomPage} />
        </Router>
      </LocationProvider>
    </ServicesContext.Provider>,
  )
  const pane = await waitFor(() => {
    const found = document.querySelector<HTMLElement>(
      thread ? '.thread-panel' : '.room-stream',
    )
    expect(found?.textContent).toContain('Hungry?')
    return found!
  })
  const composer = within(pane).getByRole<HTMLTextAreaElement>('textbox')
  const command = (text: string) => {
    fireEvent.input(composer, { target: { value: text } })
    fireEvent.submit(composer.closest('form')!)
  }
  /** A button in the row of the message with this text. */
  const inRow = (text: string, name: string) =>
    fireEvent.click(
      within(
        within(pane).getByText(text).closest<HTMLElement>('.event-row')!,
      ).getByRole('button', { name }),
    )
  return { sent, answer, pane, composer, command, inRow, services }
}

const dialog = () => screen.findByRole('dialog', { name: 'New poll' })
const field = (label: string) => screen.getByLabelText<HTMLInputElement>(label)
const type = (label: string, value: string) =>
  fireEvent.input(field(label), { target: { value } })
const press = (name: string) =>
  fireEvent.click(screen.getByRole('button', { name }))

it('creates a poll from the button, once it has a question and answers', async () => {
  const { sent } = await openRoom()
  press('Emoji, sticker or poll')
  fireEvent.click(screen.getByRole('menuitem', { name: 'Poll' }))
  await dialog()
  expect(document.activeElement).toBe(field('Question'))
  press('Send poll')
  expect(screen.getByRole('alert').textContent).toBe('Enter a question.')
  type('Question', 'Lunch?')
  type('Answer 1', 'Pizza')
  press('Send poll')
  expect(screen.getByRole('alert').textContent).toBe(
    'Enter at least 2 answers.',
  )
  expect(document.activeElement).toBe(field('Answer 2'))
  type('Answer 2', 'Sushi')
  fireEvent.keyDown(field('Answer 2'), { key: 'Enter' })
  await waitFor(() => expect(document.activeElement).toBe(field('Answer 3')))
  type('Answer 3', 'Salad')
  // `fireEvent.change` would send an `input` event here.
  const choices = field('Answers each person can pick')
  choices.value = '2'
  fireEvent(choices, new Event('change', { bubbles: true }))
  const hide = field('Hide results until the poll ends')
  fireEvent.click(hide)
  // Prevented, or a browser would submit the form.
  expect(fireEvent.keyDown(hide, { key: 'Enter' })).toBe(false)
  expect(sent).toEqual([])
  press('Send poll')
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0]).toMatchObject({
    question: 'Lunch?',
    answers: ['Pizza', 'Sushi', 'Salad'],
    kind: 'undisclosed',
    max_selections: 2,
  })
  expect(screen.queryByRole('dialog')).toBeNull()
  await waitFor(() =>
    expect(document.querySelector('.new-poll-status')).toBeNull(),
  )
})

it('keeps the poll when the send fails, to retry or to edit', async () => {
  const { sent, answer, command, composer } = await openRoom()
  answer.status = 502
  command('/poll Lunch?')
  await dialog()
  expect(composer.value).toBe('')
  expect(field('Question').value).toBe('Lunch?')
  type('Answer 1', 'Pizza')
  type('Answer 2', 'Sushi')
  press('Send poll')
  expect(await screen.findByText(/may not have been sent/)).toBeTruthy()

  press('Edit poll')
  await dialog()
  expect(field('Answer 2').value).toBe('Sushi')
  press('Close')
  answer.status = 200
  press('Retry')
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1]).toEqual(sent[0])
  await waitFor(() => expect(screen.queryByText('Retry')).toBeNull())
})

it.each([false, true])(
  'says so when the last poll is still being sent (thread: %s)',
  async (thread) => {
    const { command, pane, services } = await openRoom({ thread })
    let respond = () => {}
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/:a/rooms/:r/polls`, async () => {
        await new Promise<void>((resolve) => (respond = resolve))
        return HttpResponse.json({ data: { event_id: '$new' } })
      }),
    )
    command('/poll Lunch?')
    await dialog()
    type('Answer 1', 'Pizza')
    type('Answer 2', 'Sushi')
    press('Send poll')
    await within(pane).findByText('Sending your poll…')
    fireEvent.click(
      within(pane).getByRole('button', { name: 'Emoji, sticker or poll' }),
    )
    fireEvent.click(within(pane).getByRole('menuitem', { name: 'Poll' }))
    expect(
      await within(thread ? pane : document.body).findByText(
        /last poll is still being sent/,
      ),
    ).toBeTruthy()
    expect(screen.queryByRole('dialog', { name: 'New poll' })).toBeNull()
    respond()
    await waitFor(() => expect(services.newPolls.drafts.value.size).toBe(0))
  },
)

it('puts the question of /poll on one line', async () => {
  const { command } = await openRoom()
  command('/poll Lunch\n  today?')
  await dialog()
  expect(field('Question').value).toBe('Lunch today?')
})

it('keeps the focus by the composer when the pressed button goes', async () => {
  const { sent, answer, command, pane } = await openRoom()
  answer.status = 502
  const pressFocused = (name: string) => {
    screen.getByRole('button', { name }).focus()
    press(name)
  }
  const area = () => pane.querySelector('.new-poll-area')
  const failed = (count: number) =>
    waitFor(() => {
      expect(sent).toHaveLength(count)
      expect(screen.getByText('Retry')).toBeTruthy()
    })
  command('/poll Lunch?')
  await dialog()
  type('Answer 1', 'Pizza')
  type('Answer 2', 'Sushi')
  press('Send poll')
  await failed(1)

  pressFocused('Retry')
  await failed(2)
  expect(document.activeElement).toBe(area())

  pressFocused('Edit poll')
  await dialog()
  pressFocused('Send poll')
  await failed(3)
  expect(document.activeElement).toBe(area())

  pressFocused('Discard')
  await waitFor(() => expect(screen.queryByText('Retry')).toBeNull())
  expect(document.activeElement).toBe(area())
})

it('opens the poll when a blocked send is retried after it was emptied', async () => {
  const { command } = await openRoom()
  const blocked = `${TEST_BASE_URL}/v1/accounts/:a`
  server.use(
    http.post(`${blocked}/rooms/:r/polls`, () =>
      HttpResponse.json(
        {
          error: {
            code: 'verified_user_changed_identity',
            message: 'blocked',
          },
          user_ids: ['@bob:hs'],
        },
        { status: 409 },
      ),
    ),
    http.get(`${blocked}/rooms/:r/info`, () =>
      HttpResponse.json({
        data: {
          identity_changes: [
            {
              user_id: '@bob:hs',
              kind: 'verification_violation',
              fingerprint: 'abc',
            },
          ],
        },
      }),
    ),
    http.post(
      `${blocked}/users/:u/identity/withdraw_verification`,
      () => new HttpResponse(null, { status: 204 }),
    ),
  )
  command('/poll Lunch?')
  await dialog()
  type('Answer 1', 'Pizza')
  type('Answer 2', 'Sushi')
  press('Send poll')
  await screen.findByText('Review blocked send')
  press('Edit poll')
  await dialog()
  type('Question', '')
  press('Close')
  press('Review blocked send')
  fireEvent.click(await screen.findByText('Withdraw verification and send'))
  await dialog()
  expect(field('Answer 1').value).toBe('Pizza')
})

it('creates a poll in the open thread', async () => {
  const { sent, command } = await openRoom({ thread: true })
  command('/poll Lunch?')
  await dialog()
  type('Answer 1', 'Pizza')
  type('Answer 2', 'Sushi')
  press('Send poll')
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0]).toMatchObject({ thread_root: '$hello' })
})

it('sends the poll as the reply in progress, and ends the reply', async () => {
  const { sent, command, pane, inRow } = await openRoom()
  inRow('Hungry?', 'Reply')
  await within(pane).findByText('Replying to')
  command('/poll Lunch?')
  await dialog()
  expect(screen.getByText(/sent as a reply/)).toBeTruthy()
  type('Answer 1', 'Pizza')
  type('Answer 2', 'Sushi')
  press('Send poll')
  await waitFor(() => expect(sent).toHaveLength(1))
  expect(sent[0]).toMatchObject({ reply_to: '$hello' })
  expect(within(pane).queryByText('Replying to')).toBeNull()
})

it('leaves a reply to another message alone', async () => {
  const { sent, answer, command, pane, inRow } = await openRoom()
  answer.status = 502
  inRow('Hungry?', 'Reply')
  await within(pane).findByText('Replying to')
  command('/poll Lunch?')
  await dialog()
  type('Answer 1', 'Pizza')
  type('Answer 2', 'Sushi')
  press('Send poll')
  await screen.findByText(/may not have been sent/)

  inRow('Always', 'Reply')
  await within(pane).findByText('Replying to')
  press('Edit poll')
  await dialog()
  answer.status = 200
  press('Send poll')
  await waitFor(() => expect(sent).toHaveLength(2))
  expect(sent[1]).toMatchObject({ reply_to: '$hello' })
  expect(within(pane).getByText('Replying to')).toBeTruthy()
})

it('refuses /poll while a message is being edited', async () => {
  const { pane, inRow, services } = await openRoom()
  // Which says that the message is ours.
  await services.rooms.refresh()
  await waitFor(() => inRow('Always', 'Edit'))
  const editing =
    await within(pane).findByDisplayValue<HTMLTextAreaElement>('Always')
  fireEvent.input(editing, { target: { value: '/poll Lunch?' } })
  fireEvent.submit(editing.closest('form')!)
  expect(await screen.findByText(/Finish or cancel your edit/)).toBeTruthy()
  expect(screen.queryByRole('dialog')).toBeNull()
  expect(editing.value).toBe('/poll Lunch?')
})

it('offers no polls on a server without them', async () => {
  const { command, composer, pane } = await openRoom({ polls: false })
  press('Emoji or sticker')
  expect(screen.getByRole('menuitem', { name: 'Emoji' })).toBeTruthy()
  expect(screen.queryByRole('menuitem', { name: 'Poll' })).toBeNull()
  fireEvent.input(composer, { target: { value: '/po' } })
  expect(within(pane).queryByText('/poll [question]')).toBeNull()
  command('/poll Lunch?')
  expect(await screen.findByText(/does not support polls/)).toBeTruthy()
  expect(composer.value).toBe('/poll Lunch?')
  expect(screen.queryByRole('dialog')).toBeNull()
})
