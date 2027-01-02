import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/preact'
import { HttpResponse, http } from 'msw'
import type { JSX } from 'preact'
import { setupServer } from 'msw/node'
import { LocationProvider, Route, Router } from 'preact-iso'
import {
  afterAll,
  afterEach,
  beforeAll,
  describe,
  expect,
  it,
  vi,
} from 'vitest'
import { ServicesContext } from '../services'
import { roomKey } from '../stores/room-list'
import { LEAVE_PENDING_MESSAGE } from '../stores/rooms'
import { SINGLE_PANE_QUERY } from '../layout'
import type { EventDto } from '../stores/timeline'
import { roomPageReadHandlers } from '../test/room-details'
import { TEST_BASE_URL, testServices } from '../test/services'
import { RoomPage } from './RoomPage'

// The real picker ships a heavy IndexedDB-backed data layer jsdom can't run, so
// the *module* is stubbed — the component keeps its one real mount path
// (dynamic import → `new Picker({ dataSource })` → `emoji-click`), which is the
// part these tests are here to exercise.
const pickerProps = vi.hoisted(() => [] as unknown[])
vi.mock('emoji-picker-element', () => {
  class Picker extends HTMLElement {
    constructor(props?: unknown) {
      super()
      pickerProps.push(props)
      const root = this.attachShadow({ mode: 'open' })
      const search = document.createElement('input')
      search.type = 'search'
      search.setAttribute('aria-label', 'Search emojis')
      root.append(search)

      const nav = document.createElement('div')
      root.append(nav)
      for (const label of ['Smileys', 'People']) {
        const button = document.createElement('button')
        button.className = 'nav-button'
        button.type = 'button'
        button.textContent = label
        nav.append(button)
      }

      const menu = document.createElement('div')
      menu.className = 'emoji-menu'
      menu.style.gridTemplateColumns = '1fr 1fr'
      root.append(menu)
      for (const emoji of ['😀', '😁', '😂', '🤣']) {
        const button = document.createElement('button')
        button.type = 'button'
        button.setAttribute('role', 'menuitem')
        button.textContent = emoji
        menu.append(button)
      }
    }
  }
  customElements.define('emoji-picker', Picker)
  return { Picker }
})

const ACCOUNT = '6b53f7f0-0000-4000-8000-000000000001'
const ROOM = '!room:hs'
const OTHER_ROOM = '!axontest:bostoncoop.net'
const TIMELINE_PATH = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/timeline`
const EVENTS_PATH = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`
const OWN_USER = '@me:hs'

function RoomsIndexStub() {
  return <div data-testid="rooms-index">Select a room</div>
}

function event(id: string, ts: number, overrides: object = {}): EventDto {
  return {
    account_id: ACCOUNT,
    event_id: id,
    room_id: ROOM,
    sender: '@alice:hs',
    origin_ts: ts,
    arrival_order: ts,
    type: 'm.room.message',
    body: `body of ${id}`,
    content: { msgtype: 'm.text', body: `body of ${id}` },
    redacted: false,
    edited: false,
    edit_count: 0,
    ...overrides,
  } as unknown as EventDto
}

const server = setupServer(
  ...roomPageReadHandlers(TEST_BASE_URL),
  http.get(
    `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/emoji-packs`,
    () =>
      HttpResponse.json(
        { error: { code: 'not_found', message: 'Older server' } },
        { status: 404 },
      ),
  ),
  http.get(`${TEST_BASE_URL}/v1/invites`, () =>
    HttpResponse.json({ data: [] }),
  ),
  http.get(`${TEST_BASE_URL}/v1/accounts/:accountId/verify`, () =>
    HttpResponse.json({ data: [] }),
  ),
  http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
    HttpResponse.json({
      data: [
        {
          account_id: ACCOUNT,
          account_user_id: OWN_USER,
          room_id: ROOM,
          name: 'Ops',
          last_activity_ts: 0,
        },
      ],
    }),
  ),
  http.get(
    `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/timeline`,
    () => HttpResponse.json({ data: { events: [], next_cursor: null } }),
  ),
  http.get(
    `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/threads`,
    () => HttpResponse.json({ data: [] }),
  ),
  http.get(
    `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`,
    () => HttpResponse.json({ data: [] }),
  ),
  http.get(
    `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/threads/:rootId/timeline`,
    () =>
      HttpResponse.json({
        data: { events: [], next_cursor: null },
      }),
  ),
  http.get(EVENTS_PATH, ({ params }) =>
    HttpResponse.json({ data: event(params.eventId as string, 0) }),
  ),
  // Drafts + read markers are hydrated on every room mount (M-W6 steps 5b/5c);
  // empty by default, and debounced writes are accepted.
  http.get(`${TEST_BASE_URL}/v1/devices/:deviceId/state/:namespace`, () =>
    HttpResponse.json({ data: { namespace: 'drafts', entries: {} } }),
  ),
  http.put(`${TEST_BASE_URL}/v1/devices/:deviceId/state/:namespace`, () =>
    HttpResponse.json({ data: { updated_at: '2026-06-01T12:00:00Z' } }),
  ),
  // Outbound read receipts + typing notices (ADR 0067/0068); no-op by default.
  http.post(`${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/read`, () =>
    HttpResponse.json({ data: {} }),
  ),
  http.put(`${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/typing`, () =>
    HttpResponse.json({ data: {} }),
  ),
  http.put(
    `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/tags/:tag`,
    () => HttpResponse.json({ data: {} }),
  ),
  http.delete(
    `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/tags/:tag`,
    () => HttpResponse.json({ data: {} }),
  ),
)
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  cleanup()
  server.resetHandlers()
  window.history.replaceState(null, '', '/')
})
afterAll(() => server.close())

function renderRoom(
  events: EventDto[],
  url?: string,
  DefaultRoute: () => JSX.Element = RoomPage,
) {
  server.use(
    http.get(TIMELINE_PATH, () =>
      HttpResponse.json({ data: { events, next_cursor: null } }),
    ),
  )
  window.history.replaceState(
    null,
    '',
    url ?? `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
  )
  // Fixtures here stamp events a few hundred ms past the epoch; put "now" just
  // after them so `reconcileSummary`'s recency window is not the thing under
  // test (it is exercised directly in `stores/thread-unread.test.ts`).
  const services = testServices({ now: () => 60_000 })
  const utils = render(
    <ServicesContext.Provider value={services}>
      <LocationProvider>
        <Router>
          <Route path="/:accountId/rooms/:roomId" component={RoomPage} />
          <Route default component={DefaultRoute} />
        </Router>
      </LocationProvider>
    </ServicesContext.Provider>,
  )
  return { services, ...utils }
}

function panelEventRow(panel: HTMLElement, eventId: string): HTMLElement {
  const row = [...panel.querySelectorAll('li.event-row')].find(
    (element) => element.getAttribute('data-event-id') === eventId,
  )
  if (!(row instanceof HTMLElement)) {
    throw new Error(`missing thread row ${eventId}`)
  }
  return row
}

function mockSinglePane() {
  return vi.spyOn(window, 'matchMedia').mockImplementation(
    (query: string) =>
      ({
        media: query,
        matches: query === SINGLE_PANE_QUERY,
        onchange: null,
        addListener: () => {},
        removeListener: () => {},
        addEventListener: () => {},
        removeEventListener: () => {},
        dispatchEvent: () => false,
      }) as MediaQueryList,
  )
}

// The defaults start clear of the left edge band that the browser's own
// swipe-back owns (`NATIVE_BACK_EDGE_PX`), which the handler declines.
function swipeRight(target: Element, startX = 90, endX = 140) {
  fireEvent.touchStart(target, {
    touches: [{ clientX: startX, clientY: 220 }],
  })
  fireEvent.touchMove(target, {
    touches: [{ clientX: (startX + endX) / 2, clientY: 223 }],
  })
  fireEvent.touchEnd(target, {
    changedTouches: [{ clientX: endX, clientY: 226 }],
  })
}

describe('sending', () => {
  it('sends the composed message on Enter and clears the draft', async () => {
    let sendBody: Record<string, unknown> = {}
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/send`,
        async ({ request }) => {
          sendBody = (await request.json()) as Record<string, unknown>
          return HttpResponse.json({ data: { event_id: '$new' } })
        },
      ),
      http.get(EVENTS_PATH, () =>
        HttpResponse.json({
          data: event('$new', 200, { sender: OWN_USER, body: 'hello there' }),
        }),
      ),
    )
    const { services, findByLabelText, queryByText } = renderRoom([
      event('$1', 100),
    ])
    const clearSearch = vi.spyOn(services.search, 'clear')

    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    fireEvent.input(textarea, { target: { value: 'hello there' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    // The draft clears immediately (optimistic UI, doesn't wait on the
    // network); wait for reconciliation to fully settle too, so this test
    // doesn't leave an in-flight request for the next test's handlers.
    expect(textarea.value).toBe('')
    await waitFor(() => expect(sendBody.body).toBe('hello there'))
    expect(sendBody.thread_root).toBeNull()
    await waitFor(() => expect(clearSearch).toHaveBeenCalledOnce())
    await waitFor(() => expect(queryByText('Sending…')).toBeNull())
  })

  it('expands emoji shortcodes before sending a composed message', async () => {
    let sendBody: Record<string, unknown> = {}
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/emoji-packs`,
        () => HttpResponse.json({ data: { packs: [], partial: false } }),
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/send`,
        async ({ request }) => {
          sendBody = (await request.json()) as Record<string, unknown>
          return HttpResponse.json({ data: { event_id: '$new' } })
        },
      ),
      http.get(EVENTS_PATH, () =>
        HttpResponse.json({
          data: event('$new', 200, { sender: OWN_USER, body: '👍' }),
        }),
      ),
    )
    const { findByLabelText, queryByText } = renderRoom([event('$1', 100)])

    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    fireEvent.input(textarea, { target: { value: ':+1:' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(sendBody.body).toBe('👍'))
    expect(sendBody.formatted_body).toBeUndefined()
    await waitFor(() => expect(queryByText('Sending…')).toBeNull())
  })

  it('sends /literal without Markdown formatted_body', async () => {
    let sendBody: Record<string, unknown> = {}
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/send`,
        async ({ request }) => {
          sendBody = (await request.json()) as Record<string, unknown>
          return HttpResponse.json({ data: { event_id: '$new' } })
        },
      ),
      http.get(EVENTS_PATH, () =>
        HttpResponse.json({
          data: event('$new', 200, {
            sender: OWN_USER,
            body: '**not bold**',
          }),
        }),
      ),
    )
    const { findByLabelText, queryByText } = renderRoom([event('$1', 100)])

    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    fireEvent.input(textarea, { target: { value: '/literal **not bold**' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(sendBody.body).toBe('**not bold**'))
    expect(sendBody.formatted_body).toBeUndefined()
    expect(sendBody.format).toBeUndefined()
    await waitFor(() => expect(queryByText('Sending…')).toBeNull())
  })

  it.each([
    ['/html <b>bold</b><script>drop()</script>', 'bold', '<b>bold</b>'],
    [
      '/rainbow hi',
      'hi',
      '<font color="#ff0000">h</font><font color="#00ffff">i</font>',
    ],
    [
      '/spoiler CW | secret',
      'CW: secret (Spoiler)',
      '<span data-mx-spoiler="CW">secret</span>',
    ],
  ])(
    'sends %s as an explicit formatted message',
    async (command, plain, html) => {
      let sendBody: Record<string, unknown> = {}
      server.use(
        http.post(
          `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/send`,
          async ({ request }) => {
            sendBody = (await request.json()) as Record<string, unknown>
            return HttpResponse.json({ data: { event_id: '$new' } })
          },
        ),
        http.get(EVENTS_PATH, () =>
          HttpResponse.json({
            data: event('$new', 200, { sender: OWN_USER, body: plain }),
          }),
        ),
      )
      const { findByLabelText, queryByText } = renderRoom([event('$1', 100)])

      const textarea = (await findByLabelText(
        'Message Ops',
      )) as HTMLTextAreaElement
      fireEvent.input(textarea, { target: { value: command } })
      fireEvent.keyDown(textarea, { key: 'Enter' })

      await waitFor(() => expect(sendBody.body).toBe(plain))
      expect(sendBody.format).toBe('org.matrix.custom.html')
      expect(sendBody.formatted_body).toBe(html)
      await waitFor(() => expect(queryByText('Sending…')).toBeNull())
    },
  )

  it('answers a bare /spoiler with usage and keeps the composer text', async () => {
    const { findByLabelText, findByText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/spoiler' } })
    fireEvent.keyDown(textarea, { key: 'Escape' })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(await findByText('usage: /spoiler [reason |] <text>')).toBeTruthy()
    expect(textarea.value).toBe('/spoiler')
  })

  it('reply mode sets reply_to and shows a cancellable banner', async () => {
    let sendBody: Record<string, unknown> = {}
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/send`,
        async ({ request }) => {
          sendBody = (await request.json()) as Record<string, unknown>
          return HttpResponse.json({ data: { event_id: '$new' } })
        },
      ),
      http.get(EVENTS_PATH, () =>
        HttpResponse.json({
          data: event('$new', 200, { sender: OWN_USER, body: 'a reply' }),
        }),
      ),
    )
    const { findAllByRole, findByText, findByLabelText, queryByText } =
      renderRoom([event('$target', 100)])

    fireEvent.click((await findAllByRole('button', { name: 'Reply' }))[0])
    expect(await findByText('Replying to')).toBeTruthy()

    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    fireEvent.input(textarea, { target: { value: 'a reply' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(queryByText('Replying to')).toBeNull()
    await waitFor(() => expect(sendBody.reply_to).toBe('$target'))
    // Wait for reconciliation to settle so this test doesn't leave an
    // in-flight request for the next test's (reset) handlers.
    await waitFor(() => expect(queryByText('Sending…')).toBeNull())
  })

  it('escape cancels reply mode', async () => {
    const { findAllByRole, findByText, findByLabelText, queryByText } =
      renderRoom([event('$target', 100)])

    fireEvent.click((await findAllByRole('button', { name: 'Reply' }))[0])
    await findByText('Replying to')
    fireEvent.keyDown(await findByLabelText('Message Ops'), { key: 'Escape' })
    expect(queryByText('Replying to')).toBeNull()
  })

  it('/reply starts a reply to the latest visible message', async () => {
    let sendBody: Record<string, unknown> = {}
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/send`,
        async ({ request }) => {
          sendBody = (await request.json()) as Record<string, unknown>
          return HttpResponse.json({ data: { event_id: '$reply' } })
        },
      ),
      http.get(EVENTS_PATH, () =>
        HttpResponse.json({
          data: event('$reply', 300, { sender: OWN_USER, body: 'from banner' }),
        }),
      ),
    )
    const { container, findByLabelText, findByText, queryByText } = renderRoom([
      event('$latest', 200),
      event('$old', 100),
    ])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/reply' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(textarea.value).toBe('')
    expect(await findByText('Replying to')).toBeTruthy()
    expect(container.querySelector('.composer-banner')?.textContent).toContain(
      '$latest',
    )

    fireEvent.input(textarea, { target: { value: 'from banner' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(sendBody.reply_to).toBe('$latest'))
    expect(sendBody.body).toBe('from banner')
    await waitFor(() => expect(queryByText('Sending…')).toBeNull())
  })

  it('/reply with text sends an immediate reply to the latest visible message', async () => {
    let sendBody: Record<string, unknown> = {}
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/send`,
        async ({ request }) => {
          sendBody = (await request.json()) as Record<string, unknown>
          return HttpResponse.json({ data: { event_id: '$reply' } })
        },
      ),
      http.get(EVENTS_PATH, () =>
        HttpResponse.json({
          data: event('$reply', 300, {
            sender: OWN_USER,
            body: 'inline reply',
          }),
        }),
      ),
    )
    const { findByLabelText, queryByText } = renderRoom([
      event('$latest', 200),
      event('$old', 100),
    ])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/reply inline reply' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(sendBody.reply_to).toBe('$latest'))
    expect(sendBody.body).toBe('inline reply')
    expect(textarea.value).toBe('')
    expect(queryByText('Replying to')).toBeNull()
    await waitFor(() => expect(queryByText('Sending…')).toBeNull())
  })

  it('shows "Sending…" on the composed message immediately, before the POST resolves', async () => {
    // `resolveSend` only exists once the handler has run, and the echo renders
    // *before* the POST is issued — `send()` pushes it, then awaits. So
    // "Sending…" being on screen says nothing about the request being in
    // flight, and resolving too early resolves the placeholder instead of the
    // real promise, leaving the echo pending forever. `sendIssued` is what
    // makes the wait explicit rather than a bet on how many microtasks the
    // request path happens to take.
    let resolveSend: (value: Response) => void = () => {}
    let sendIssued: () => void = () => {}
    const issued = new Promise<void>((resolve) => (sendIssued = resolve))
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/send`,
        () =>
          new Promise<Response>((resolve) => {
            resolveSend = resolve
            sendIssued()
          }),
      ),
      http.get(EVENTS_PATH, () =>
        HttpResponse.json({
          data: event('$new', 200, { sender: OWN_USER, body: 'hello there' }),
        }),
      ),
    )
    const { findByLabelText, findByText, queryByText } = renderRoom([
      event('$1', 100),
    ])

    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    fireEvent.input(textarea, { target: { value: 'hello there' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(textarea.value).toBe('')
    expect(await findByText('hello there')).toBeTruthy()
    expect(await findByText('Sending…')).toBeTruthy()

    await issued
    resolveSend(HttpResponse.json({ data: { event_id: '$new' } }))
    await waitFor(() => expect(queryByText('Sending…')).toBeNull())
  })

  it('shows "Failed to send" with Retry/Discard, and Retry recovers', async () => {
    let attempts = 0
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/send`,
        () => {
          attempts += 1
          return attempts === 1
            ? HttpResponse.json(
                { error: { code: 'forbidden', message: 'nope' } },
                { status: 403 },
              )
            : HttpResponse.json({ data: { event_id: '$new' } })
        },
      ),
      http.get(EVENTS_PATH, () =>
        HttpResponse.json({
          data: event('$new', 200, { sender: OWN_USER, body: 'retry me' }),
        }),
      ),
    )
    const { findByLabelText, findByText, findByRole } = renderRoom([
      event('$1', 100),
    ])

    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    fireEvent.input(textarea, { target: { value: 'retry me' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(await findByText('Failed to send')).toBeTruthy()
    fireEvent.click(await findByRole('button', { name: 'Retry' }))

    await waitFor(() => expect(attempts).toBe(2))
    expect(await findByText('retry me')).toBeTruthy()
  })

  it('Discard removes the failed row', async () => {
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/send`,
        () =>
          HttpResponse.json(
            { error: { code: 'forbidden', message: 'nope' } },
            { status: 403 },
          ),
      ),
    )
    const { findByLabelText, findByText, findByRole, queryByText } = renderRoom(
      [event('$1', 100)],
    )

    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    fireEvent.input(textarea, { target: { value: 'doomed' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(await findByText('Failed to send')).toBeTruthy()
    fireEvent.click(await findByRole('button', { name: 'Discard' }))

    await waitFor(() => expect(queryByText('doomed')).toBeNull())
  })
})

describe('editing and redacting', () => {
  it('edit is offered only on own messages, prefills, and PUTs', async () => {
    let editBody: Record<string, unknown> = {}
    server.use(
      http.put(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId`,
        async ({ request, params }) => {
          editBody = (await request.json()) as Record<string, unknown>
          expect(params.eventId).toBe('$mine')
          return HttpResponse.json({ data: { event_id: '$edit' } })
        },
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({
          data: event('$mine', 200, { sender: OWN_USER, body: 'fixed' }),
        }),
      ),
    )
    const { findAllByRole, getByLabelText, findByText } = renderRoom([
      event('$theirs', 100),
      event('$mine', 200, { sender: OWN_USER, body: 'typo here' }),
    ])

    await findByText('typo here')
    // Own-message detection needs the rooms fetch (account_user_id), so wait
    // for the button rather than querying synchronously. Only one exists —
    // the other message is not ours.
    const editButtons = await findAllByRole('button', { name: 'Edit' })
    expect(editButtons).toHaveLength(1)

    fireEvent.click(editButtons[0])
    const textarea = getByLabelText('Message Ops') as HTMLTextAreaElement
    expect(textarea.value).toBe('typo here')

    fireEvent.input(textarea, { target: { value: 'fixed' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(editBody.body).toBe('fixed'))
    expect(await findByText('fixed')).toBeTruthy()
  })

  it('a failed edit re-opens edit mode with the typed text (WCR-10)', async () => {
    server.use(
      http.put(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId`,
        () =>
          HttpResponse.json(
            { error: { code: 'internal', message: 'db unavailable' } },
            { status: 500 },
          ),
      ),
    )
    const { findAllByRole, getByLabelText, findByText } = renderRoom([
      event('$mine', 200, { sender: OWN_USER, body: 'typo here' }),
    ])

    const editButtons = await findAllByRole('button', { name: 'Edit' })
    fireEvent.click(editButtons[0])
    const textarea = getByLabelText('Message Ops') as HTMLTextAreaElement
    expect(textarea.value).toBe('typo here')

    fireEvent.input(textarea, { target: { value: 'my careful rewrite' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    // The PUT failed: the error surfaces AND edit mode returns with the text
    // the user typed — not the original body, and not an empty composer.
    expect(await findByText('db unavailable')).toBeTruthy()
    expect(await findByText('Editing')).toBeTruthy()
    await waitFor(() =>
      expect((getByLabelText('Message Ops') as HTMLTextAreaElement).value).toBe(
        'my careful rewrite',
      ),
    )
  })

  it('does not resurrect removed image bindings after a failed edit', async () => {
    const edits: Record<string, unknown>[] = []
    server.use(
      http.put(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId`,
        async ({ request }) => {
          edits.push((await request.json()) as Record<string, unknown>)
          return HttpResponse.json(
            { error: { code: 'internal', message: 'edit unavailable' } },
            { status: 500 },
          )
        },
      ),
    )
    const { services, findAllByRole, getByLabelText, findByText } = renderRoom([
      event('$custom-edit', 200, {
        sender: OWN_USER,
        body: 'hi :custom:',
        content: {
          msgtype: 'm.text',
          body: 'hi :custom:',
          format: 'org.matrix.custom.html',
          formatted_body:
            'hi <img data-mx-emoticon src="mxc://hs/custom" alt=":custom:">',
        } as unknown as EventDto['content'],
      }),
    ])
    vi.spyOn(services.media, 'acquire').mockResolvedValue({
      release: vi.fn(),
      result: { ok: false, reason: 'not_found' },
    } as never)
    fireEvent.click((await findAllByRole('button', { name: 'Edit' }))[0])
    let input = getByLabelText('Message Ops') as HTMLTextAreaElement
    fireEvent.input(input, { target: { value: 'hi :customX:' } })
    fireEvent.input(input, { target: { value: 'hi :custom:' } })
    fireEvent.keyDown(input, { key: 'Enter' })
    await findByText('edit unavailable')
    await findByText('Editing')
    input = getByLabelText('Message Ops') as HTMLTextAreaElement
    await waitFor(() => expect(input.value).toBe('hi :custom:'))
    fireEvent.keyDown(input, { key: 'Enter' })
    await waitFor(() => expect(edits).toHaveLength(2))
    expect(edits[0].formatted_body ?? '').not.toContain('mxc://hs/custom')
    expect(edits[1].formatted_body ?? '').not.toContain('mxc://hs/custom')
  })

  it('redact requires confirmation and masks the row', async () => {
    let deleted: string | null = null
    server.use(
      http.delete(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId`,
        ({ params }) => {
          deleted = params.eventId as string
          return new HttpResponse(null, { status: 204 })
        },
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({
          data: event('$mine', 100, {
            sender: OWN_USER,
            redacted: true,
            body: null,
            content: null,
          }),
        }),
      ),
    )
    const { services, findAllByRole, findByRole, findByText } = renderRoom([
      event('$mine', 100, { sender: OWN_USER }),
    ])
    const clearSearch = vi.spyOn(services.search, 'clear')

    fireEvent.click((await findAllByRole('button', { name: 'Delete' }))[0])
    expect(deleted).toBeNull()
    fireEvent.click(await findByRole('button', { name: 'Confirm delete' }))

    expect(await findByText('message deleted')).toBeTruthy()
    expect(deleted).toBe('$mine')
    expect(clearSearch).toHaveBeenCalledOnce()
  })
})

describe('editing link previews (ADR 0132 § 8)', () => {
  const LINK = 'https://a.example.org/article'
  const LINK2 = 'https://b.example.org/other'
  const EDIT_PATH = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId`
  const withCard = (body: string) =>
    event('$mine', 200, {
      sender: OWN_USER,
      body,
      content: {
        msgtype: 'm.text',
        body,
        'm.url_previews': [
          { 'matrix:matched_url': LINK, 'og:title': 'The article' },
        ],
      } as unknown as EventDto['content'],
    })

  /** A message with a card for each of two links. */
  const withTwoCards = (body = `see ${LINK} and ${LINK2}`) =>
    event('$mine', 200, {
      sender: OWN_USER,
      body,
      content: {
        msgtype: 'm.text',
        body,
        'm.url_previews': [
          { 'matrix:matched_url': LINK, 'og:title': 'The article' },
          { 'matrix:matched_url': LINK2, 'og:title': 'The other' },
        ],
      } as unknown as EventDto['content'],
    })

  /** Serve the capabilities answer, the edit, and the refetched message. */
  function serveEdit(
    capability: Response,
    answer: () => Response = () =>
      HttpResponse.json({ data: { event_id: '$edit' } }),
    refetched: EventDto = withCard(`see ${LINK}`),
  ) {
    const edits: Record<string, unknown>[] = []
    server.use(
      http.get(`${TEST_BASE_URL}/v1/capabilities`, () => capability),
      http.put(EDIT_PATH, async ({ request }) => {
        edits.push((await request.json()) as Record<string, unknown>)
        return answer()
      }),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: refetched }),
      ),
    )
    return edits
  }

  const supported = () =>
    HttpResponse.json({ data: { edit_url_previews: true } })

  async function openEdit(
    body = `see ${LINK}`,
    capabilities = true,
    message = withCard(body),
  ) {
    const utils = renderRoom([message])
    if (capabilities) {
      utils.services.capabilities.refresh()
      await waitFor(() =>
        expect(utils.services.capabilities.editUrlPreviews.value).toBe(true),
      )
    }
    fireEvent.click((await utils.findAllByRole('button', { name: 'Edit' }))[0])
    const textarea = utils.getByLabelText('Message Ops') as HTMLTextAreaElement
    return { ...utils, textarea }
  }

  it("shows the message's card and lets the server carry it through an unrelated edit", async () => {
    const edits = serveEdit(supported())
    const { textarea, findByRole } = await openEdit()
    const cards = await findByRole('list', { name: 'Link previews to send' })
    expect(within(cards).getByText('The article')).toBeTruthy()

    fireEvent.input(textarea, { target: { value: `now see ${LINK}` } })
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() => expect(edits).toHaveLength(1))
    // Every card kept and none new: the field is left out, so another
    // device's change to the previews cannot make this a 409.
    expect(edits[0]).not.toHaveProperty('url_previews')
  })

  it('keeps the other cards explicitly once one is removed', async () => {
    const edits = serveEdit(supported())
    const { textarea, findByRole } = await openEdit(
      undefined,
      true,
      withTwoCards(),
    )
    const cards = await findByRole('list', { name: 'Link previews to send' })
    fireEvent.click(
      within(cards).getByRole('button', {
        name: 'Remove the preview of b.example.org',
      }),
    )
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() => expect(edits).toHaveLength(1))
    expect(edits[0].url_previews).toEqual([{ matched_url: LINK, keep: true }])
  })

  it('removes a card with its X, sending the "no previews" marker', async () => {
    const edits = serveEdit(supported())
    const { textarea, findByRole } = await openEdit()
    const cards = await findByRole('list', { name: 'Link previews to send' })
    fireEvent.click(
      within(cards).getByRole('button', {
        name: 'Remove the preview of a.example.org',
      }),
    )
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() => expect(edits).toHaveLength(1))
    expect(edits[0].url_previews).toEqual([])
  })

  it('on an older server, shows no cards, warns, and leaves the field out', async () => {
    const edits = serveEdit(
      HttpResponse.json({ error: { code: 'not_found' } }, { status: 404 }),
    )
    const { textarea, findByText, queryByRole } = await openEdit(
      `see ${LINK}`,
      false,
    )
    expect(
      await findByText('Saving this edit may remove its link previews.'),
    ).toBeTruthy()
    expect(queryByRole('list', { name: 'Link previews to send' })).toBeNull()
    fireEvent.input(textarea, { target: { value: `now see ${LINK}` } })
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() => expect(edits).toHaveLength(1))
    expect(edits[0]).not.toHaveProperty('url_previews')
  })

  it('after 409 previews_changed, reopens with the message as it now is', async () => {
    const plain = event('$mine', 200, {
      sender: OWN_USER,
      body: `see ${LINK}`,
      content: { msgtype: 'm.text', body: `see ${LINK}`, 'm.url_previews': [] },
    })
    const edits = serveEdit(
      supported(),
      () =>
        HttpResponse.json(
          { error: { code: 'previews_changed', message: 'changed' } },
          { status: 409 },
        ),
      plain,
    )
    const { textarea, findByText, queryByRole, getByLabelText } =
      await openEdit(undefined, true, withTwoCards())
    // Dropping the second link removes its card, so the first is kept
    // explicitly, and another device has removed it meanwhile.
    fireEvent.input(textarea, { target: { value: `now see ${LINK}` } })
    fireEvent.keyDown(textarea, { key: 'Enter' })
    expect(
      await findByText(
        'This message’s link previews changed on another device. Check them and save again.',
      ),
    ).toBeTruthy()
    await waitFor(() =>
      expect((getByLabelText('Message Ops') as HTMLTextAreaElement).value).toBe(
        `now see ${LINK}`,
      ),
    )
    // The card another device removed is gone from edit mode too.
    expect(queryByRole('list', { name: 'Link previews to send' })).toBeNull()
    expect(edits).toHaveLength(1)
  })

  it('after 409 with the text unchanged, reopens on the new cards and saves without the stale one', async () => {
    const body = `see ${LINK} and ${LINK2}`
    const plain = event('$mine', 200, {
      sender: OWN_USER,
      body,
      content: { msgtype: 'm.text', body, 'm.url_previews': [] },
    })
    let conflict = true
    const edits = serveEdit(
      supported(),
      () => {
        if (!conflict) return HttpResponse.json({ data: { event_id: '$edit' } })
        conflict = false
        return HttpResponse.json(
          { error: { code: 'previews_changed', message: 'changed' } },
          { status: 409 },
        )
      },
      plain,
    )
    const { textarea, findByRole, findByText, queryByRole, getByLabelText } =
      await openEdit(body, true, withTwoCards(body))
    const cards = await findByRole('list', { name: 'Link previews to send' })
    fireEvent.click(
      within(cards).getByRole('button', {
        name: 'Remove the preview of b.example.org',
      }),
    )
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() => expect(edits).toHaveLength(1))
    expect(edits[0].url_previews).toEqual([{ matched_url: LINK, keep: true }])
    expect(
      await findByText(
        'This message’s link previews changed on another device. Check them and save again.',
      ),
    ).toBeTruthy()
    await waitFor(() =>
      expect(queryByRole('list', { name: 'Link previews to send' })).toBeNull(),
    )
    fireEvent.keyDown(getByLabelText('Message Ops'), { key: 'Enter' })
    await waitFor(() => expect(edits).toHaveLength(2))
    expect(edits[1]).not.toHaveProperty('url_previews')
  })

  it('in a browser, a failed save remembers a link the user asked the homeserver about', async () => {
    // A browser on "Your homeserver, when you ask": no device, and every
    // card waits for a tap (ADR 0132 § 6, as amended).
    const plain = event('$mine', 200, {
      sender: OWN_USER,
      body: 'x',
      content: { msgtype: 'm.text', body: 'x' },
    })
    let fail = true
    const edits = serveEdit(
      supported(),
      () => {
        if (!fail) return HttpResponse.json({ data: { event_id: '$edit' } })
        fail = false
        return HttpResponse.json(
          { error: { code: 'internal', message: 'boom' } },
          { status: 500 },
        )
      },
      plain,
    )
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/link-previews/generate`,
        () => HttpResponse.json({ data: { status: 'unsupported' } }),
      ),
    )
    const utils = renderRoom([plain])
    utils.services.settings.linkPreviews.value = 'device+homeserver'
    utils.services.capabilities.refresh()
    await waitFor(() =>
      expect(utils.services.capabilities.editUrlPreviews.value).toBe(true),
    )
    fireEvent.click((await utils.findAllByRole('button', { name: 'Edit' }))[0])
    const textarea = utils.getByLabelText('Message Ops') as HTMLTextAreaElement
    fireEvent.input(textarea, {
      target: { value: `x ${LINK2} ` },
      inputType: 'insertFromPaste',
    })
    fireEvent.click(
      await utils.findByRole('button', { name: 'Try homeserver' }),
    )
    await utils.findByRole('button', { name: 'Try again' })
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() => expect(edits).toHaveLength(1))
    // The user asked, so the added link carries the marker.
    expect(edits[0].url_previews).toEqual([])
    await waitFor(() =>
      expect(
        (utils.getByLabelText('Message Ops') as HTMLTextAreaElement).value,
      ).toBe(`x ${LINK2}`),
    )
    // Reopened in a new composer, with the failed card gone. Its focus runs
    // after its previews are configured, so the save below sees them.
    const reopened = utils.getByLabelText('Message Ops')
    await waitFor(() => expect(document.activeElement).toBe(reopened))
    // The tap is not forgotten.
    fireEvent.keyDown(reopened, { key: 'Enter' })
    await waitFor(() => expect(edits).toHaveLength(2))
    expect(edits[1].url_previews).toEqual([])
  })

  it('upgrades an edit opened before the server answered', async () => {
    let answer!: () => void
    const answered = new Promise<void>((resolve) => (answer = resolve))
    const edits = serveEdit(supported())
    server.use(
      http.get(`${TEST_BASE_URL}/v1/capabilities`, async () => {
        await answered
        return supported()
      }),
    )
    const { textarea, findByRole, findByText, queryByText } = await openEdit(
      `see ${LINK}`,
      false,
    )
    expect(
      await findByText('Saving this edit may remove its link previews.'),
    ).toBeTruthy()
    fireEvent.input(textarea, { target: { value: `now see ${LINK}` } })
    answer()
    const cards = await findByRole('list', { name: 'Link previews to send' })
    expect(within(cards).getByText('The article')).toBeTruthy()
    expect(
      queryByText('Saving this edit may remove its link previews.'),
    ).toBeNull()
    expect(textarea.value).toBe(`now see ${LINK}`)
    // The card's X now works: removing it sends the "no previews" marker,
    // which an edit without cards would never send.
    fireEvent.click(
      within(cards).getByRole('button', {
        name: 'Remove the preview of a.example.org',
      }),
    )
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() => expect(edits).toHaveLength(1))
    expect(edits[0].url_previews).toEqual([])
  })

  it('keeps a card whose link the user typed with an uppercase scheme', async () => {
    const edits = serveEdit(supported())
    const { textarea, findByRole } = await openEdit(
      undefined,
      true,
      withTwoCards(),
    )
    await findByRole('list', { name: 'Link previews to send' })
    // Dropping the second link makes the first an explicit `keep`.
    const upper = LINK.replace('https://', 'HTTPS://')
    fireEvent.input(textarea, { target: { value: `now see ${upper}` } })
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() => expect(edits).toHaveLength(1))
    expect(edits[0].body).toBe(`now see ${LINK}`)
    expect(edits[0].url_previews).toEqual([{ matched_url: LINK, keep: true }])
  })
})

describe('reactions', () => {
  it('quick-picker reacts and chip click toggles off', async () => {
    let posted: unknown
    let deleted: string | null = null
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId/reactions`,
        async ({ request }) => {
          posted = await request.json()
          return HttpResponse.json({ data: { event_id: '$rx' } })
        },
      ),
      http.delete(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId`,
        ({ params }) => {
          deleted = params.eventId as string
          return new HttpResponse(null, { status: 204 })
        },
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({
          data: event('$msg', 100, {
            reactions: {
              '👍': {
                count: 1,
                me: true,
                senders: [OWN_USER],
                my_event_ids: ['$rx'],
              },
            },
          }),
        }),
      ),
    )
    const { services, findAllByRole, findByRole, findByText } = renderRoom([
      event('$msg', 100),
    ])
    const clearSearch = vi.spyOn(services.search, 'clear')

    fireEvent.click((await findAllByRole('button', { name: 'React' }))[0])
    fireEvent.click(await findByRole('button', { name: '👍' }))
    await waitFor(() => expect(clearSearch).toHaveBeenCalledOnce())
    expect(posted).toEqual({ key: '👍' })

    // The refreshed row now shows my chip; clicking it redacts my reaction.
    fireEvent.click(await findByText('👍 1'))
    await waitFor(() => expect(deleted).toBe('$rx'))
  })

  it('Escape dismisses the reaction picker', async () => {
    const { findAllByRole, queryByRole } = renderRoom([event('$msg', 100)])

    fireEvent.click((await findAllByRole('button', { name: 'React' }))[0])
    expect(await findAllByRole('group', { name: 'React with' })).toHaveLength(1)

    fireEvent.keyDown(document.body, { key: 'Escape' })

    expect(queryByRole('group', { name: 'React with' })).toBeNull()
  })

  it('/react opens the reaction picker on the latest visible message', async () => {
    const { findByLabelText, container } = renderRoom([
      event('$latest', 200),
      event('$old', 100),
    ])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/react' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(textarea.value).toBe('')
    await waitFor(() => expect(document.activeElement?.textContent).toBe('👍'))
    expect(
      container
        .querySelector('li.event-row[data-event-id="$latest"]')
        ?.querySelector('.reaction-picker'),
    ).not.toBeNull()
    expect(
      container
        .querySelector('li.event-row[data-event-id="$old"]')
        ?.querySelector('.reaction-picker'),
    ).toBeNull()
  })

  it('/react resolves a mixed-case pack shortcode and sends its original name', async () => {
    let posted: unknown
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/emoji-packs`,
        () =>
          HttpResponse.json({
            data: {
              packs: [
                {
                  room_id: null,
                  state_key: null,
                  event_type: 'im.ponies.user_emotes',
                  images: [
                    {
                      shortcode: 'Adam',
                      url: 'mxc://hs/adam',
                      emoticon: true,
                      sticker: true,
                    },
                  ],
                },
              ],
              partial: false,
            },
          }),
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId/reactions`,
        async ({ request }) => {
          posted = await request.json()
          return HttpResponse.json({ data: { event_id: '$custom-reaction' } })
        },
      ),
      http.get(EVENTS_PATH, () =>
        HttpResponse.json({ data: event('$msg', 100) }),
      ),
    )
    const { services, findByLabelText } = renderRoom([event('$msg', 100)])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    fireEvent.input(textarea, { target: { value: '/react :aDaM:' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() =>
      expect(posted).toEqual({ key: 'mxc://hs/adam', shortcode: 'Adam' }),
    )
    await waitFor(() => expect(textarea.value).toBe(''))
    expect(services.settings.recentReactions.value).not.toContain(
      'mxc://hs/adam',
    )
  })

  it('does not send a pending custom reaction after leaving the room', async () => {
    let finish!: () => void
    const pending = new Promise<void>((resolve) => {
      finish = resolve
    })
    let reading = false
    let discoverySignal: AbortSignal | undefined
    const posted = vi.fn()
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/emoji-packs`,
        async ({ request }) => {
          discoverySignal = request.signal
          reading = true
          await pending
          return HttpResponse.json({
            data: {
              packs: [
                {
                  room_id: null,
                  state_key: null,
                  event_type: 'im.ponies.user_emotes',
                  images: [
                    { shortcode: 'adam', url: 'mxc://hs/adam', emoticon: true },
                  ],
                },
              ],
              partial: false,
            },
          })
        },
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId/reactions`,
        () => {
          posted()
          return HttpResponse.json({ data: { event_id: '$reaction' } })
        },
      ),
    )
    const { findByLabelText, unmount } = renderRoom([event('$msg', 100)])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    fireEvent.input(textarea, { target: { value: '/react :adam:' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() => expect(reading).toBe(true))
    unmount()
    expect(discoverySignal?.aborted).toBe(true)
    finish()
    await pending
    expect(posted).not.toHaveBeenCalled()
  })

  it('keeps a failed custom reaction lookup in the draft', async () => {
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/emoji-packs`,
        () =>
          HttpResponse.json(
            { error: { code: 'unavailable', message: 'Retry' } },
            { status: 503 },
          ),
      ),
    )
    const { findByLabelText, findByText } = renderRoom([event('$msg', 100)])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    fireEvent.input(textarea, { target: { value: '/react :adam:' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await findByText(
      'Could not check custom emoji packs. Try the reaction again.',
    )
    expect(textarea.value).toBe('/react :adam:')
  })

  it.each(['http', 'network', 'deadline'])(
    'keeps Unicode shortcode reactions usable after a pack %s failure',
    async (failure) => {
      let posted: unknown
      const originalSetTimeout = globalThis.setTimeout
      const timer = vi
        .spyOn(globalThis, 'setTimeout')
        .mockImplementation(((
          callback: TimerHandler,
          delay?: number,
          ...args: unknown[]
        ) =>
          originalSetTimeout(
            callback,
            delay === 10_000 ? 20 : delay,
            ...args,
          )) as typeof setTimeout)
      server.use(
        http.get(
          `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/emoji-packs`,
          async ({ request }) => {
            if (failure === 'network') return HttpResponse.error()
            if (failure === 'deadline') {
              await new Promise<void>((resolve) => {
                if (request.signal.aborted) resolve()
                else
                  request.signal.addEventListener('abort', () => resolve(), {
                    once: true,
                  })
              })
            }
            return HttpResponse.json({}, { status: 503 })
          },
        ),
        http.post(
          `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId/reactions`,
          async ({ request }) => {
            posted = await request.json()
            return HttpResponse.json({
              data: { event_id: '$fallback-reaction' },
            })
          },
        ),
        http.get(EVENTS_PATH, () =>
          HttpResponse.json({ data: event('$msg', 100) }),
        ),
      )
      try {
        const { services, findByLabelText } = renderRoom([event('$msg', 100)])
        const textarea = (await findByLabelText(
          'Message Ops',
        )) as HTMLTextAreaElement
        fireEvent.input(textarea, { target: { value: '/react :thumbsup:' } })
        fireEvent.keyDown(textarea, { key: 'Enter' })
        await waitFor(() => expect(posted).toEqual({ key: '👍' }))
        await waitFor(() => expect(textarea.value).toBe(''))
        expect(services.settings.recentReactions.value).toContain('👍')
      } finally {
        timer.mockRestore()
      }
    },
  )

  it('/react with an emoji reacts to the latest visible message', async () => {
    let posted: unknown
    let reactedEventId: string | null = null
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId/reactions`,
        async ({ params, request }) => {
          reactedEventId = params.eventId as string
          posted = await request.json()
          return HttpResponse.json({ data: { event_id: '$rx' } })
        },
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$latest', 200) }),
      ),
    )
    const { findByLabelText } = renderRoom([
      event('$latest', 200),
      event('$old', 100),
    ])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/react 🔥' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(reactedEventId).toBe('$latest'))
    await waitFor(() => expect(posted).toEqual({ key: '🔥' }))
    expect(textarea.value).toBe('')
  })

  it('/react with an emoji reacts to the latest visible thread-pane message from the thread composer', async () => {
    let posted: unknown
    let reactedEventId: string | null = null
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: {
              events: [
                event('$thread-latest', 250, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'newer reply',
                }),
                event('$thread-old', 150, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'older reply',
                }),
              ],
              next_cursor: null,
            },
          }),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$thread-latest', 250) }),
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId/reactions`,
        async ({ params, request }) => {
          reactedEventId = params.eventId as string
          posted = await request.json()
          return HttpResponse.json({ data: { event_id: '$rx' } })
        },
      ),
    )
    const { findByLabelText } = renderRoom(
      [event('$room-latest', 300), event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    const panel = await findByLabelText('Thread')
    await within(panel).findByText('newer reply')
    const textarea = within(panel).getByLabelText(
      'Reply in thread',
    ) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/react 🔥' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(reactedEventId).toBe('$thread-latest'))
    await waitFor(() => expect(posted).toEqual({ key: '🔥' }))
    expect(textarea.value).toBe('')
  })

  it('/+ aliases /react for the latest visible message', async () => {
    let posted: unknown
    let reactedEventId: string | null = null
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId/reactions`,
        async ({ params, request }) => {
          reactedEventId = params.eventId as string
          posted = await request.json()
          return HttpResponse.json({ data: { event_id: '$rx' } })
        },
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$latest', 200) }),
      ),
    )
    const { findByLabelText } = renderRoom([
      event('$latest', 200),
      event('$old', 100),
    ])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/+ 🔥' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(reactedEventId).toBe('$latest'))
    await waitFor(() => expect(posted).toEqual({ key: '🔥' }))
    expect(textarea.value).toBe('')
  })

  it('/react resolves common shortcode aliases', async () => {
    let posted: unknown
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId/reactions`,
        async ({ request }) => {
          posted = await request.json()
          return HttpResponse.json({ data: { event_id: '$rx' } })
        },
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$msg', 100) }),
      ),
    )
    const { findByLabelText } = renderRoom([event('$msg', 100)])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/react :thumbs_up:' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(posted).toEqual({ key: '👍' }))
  })

  it('/react resolves emoji data shortcodes', async () => {
    let posted: unknown
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId/reactions`,
        async ({ request }) => {
          posted = await request.json()
          return HttpResponse.json({ data: { event_id: '$rx' } })
        },
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$msg', 100) }),
      ),
    )
    const { findByLabelText } = renderRoom([event('$msg', 100)])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/react partying' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(posted).toEqual({ key: '🥳' }))
  })

  it('opens the full emoji picker as a detached floating dialog', async () => {
    const { findAllByRole, findByRole, container } = renderRoom([
      event('$msg', 100),
    ])

    fireEvent.click((await findAllByRole('button', { name: 'React' }))[0])
    fireEvent.click(await findByRole('button', { name: 'More reactions' }))

    const shell = container.querySelector('.reaction-picker-shell')
    const compactPicker = container.querySelector('.reaction-picker')
    const fullPicker = await findByRole('dialog', { name: 'Emoji picker' })
    expect(fullPicker).toBeTruthy()
    // BodyPortal may add a host, but the fixed popup must leave the message
    // row's layout/containment and remain attached beneath document.body.
    expect(document.body.contains(fullPicker)).toBe(true)
    expect(fullPicker.closest('.event-row')).toBeNull()
    expect(shell?.contains(fullPicker)).toBe(false)
    expect(fullPicker.parentElement).not.toBe(compactPicker)
    expect(compactPicker?.contains(fullPicker)).toBe(false)
    await waitFor(() =>
      expect(fullPicker.querySelector('emoji-picker')).not.toBeNull(),
    )
    expect(pickerProps.at(-1)).toEqual({
      dataSource: '/emoji-picker-data-en.json',
    })
  })

  it('opens the full emoji picker with + and focuses emoji search', async () => {
    const { findAllByRole, findByRole } = renderRoom([event('$msg', 100)])

    fireEvent.click((await findAllByRole('button', { name: 'React' }))[0])
    fireEvent.keyDown(document, { key: '+' })

    const fullPicker = await findByRole('dialog', { name: 'Emoji picker' })
    await waitFor(() =>
      expect(fullPicker.querySelector('emoji-picker')).not.toBeNull(),
    )
    const picker = fullPicker.querySelector('emoji-picker') as HTMLElement
    await waitFor(() =>
      expect(picker.shadowRoot?.activeElement).toBe(
        picker.shadowRoot?.querySelector('input[type="search"]'),
      ),
    )
  })

  it('tabs through reaction controls inside the picker instead of leaving the overlay', async () => {
    const { findAllByRole, findByRole } = renderRoom([event('$msg', 100)])

    fireEvent.click((await findAllByRole('button', { name: 'React' }))[0])
    fireEvent.click(await findByRole('button', { name: 'More reactions' }))

    const fullPicker = await findByRole('dialog', { name: 'Emoji picker' })
    const picker = await waitFor(() => {
      const element = fullPicker.querySelector('emoji-picker')
      expect(element).toBeTruthy()
      return element as HTMLElement
    })
    const shadow = picker.shadowRoot!
    const search = shadow.querySelector('input[type="search"]') as HTMLElement
    const firstNav = shadow.querySelector('.nav-button') as HTMLElement

    await waitFor(() => expect(shadow.activeElement).toBe(search))
    fireEvent.keyDown(document, { key: 'Tab' })
    expect(shadow.activeElement).toBe(firstNav)
    await waitFor(() =>
      expect(firstNav.getAttribute('data-focus-visible-added')).toBe(''),
    )
  })

  it('moves through full-picker emoji buttons with arrow keys', async () => {
    const { findAllByRole, findByRole } = renderRoom([event('$msg', 100)])

    fireEvent.click((await findAllByRole('button', { name: 'React' }))[0])
    fireEvent.click(await findByRole('button', { name: 'More reactions' }))

    const fullPicker = await findByRole('dialog', { name: 'Emoji picker' })
    const picker = await waitFor(() => {
      const element = fullPicker.querySelector('emoji-picker')
      expect(element).toBeTruthy()
      return element as HTMLElement
    })
    const shadow = picker.shadowRoot!
    const buttons = [
      ...shadow.querySelectorAll<HTMLButtonElement>('button[role="menuitem"]'),
    ]

    buttons[0].focus()
    expect(shadow.activeElement).toBe(buttons[0])

    fireEvent.keyDown(picker, { key: 'ArrowRight' })
    expect(shadow.activeElement).toBe(buttons[1])
    await waitFor(() =>
      expect(buttons[1].getAttribute('data-focus-visible-added')).toBe(''),
    )

    fireEvent.keyDown(picker, { key: 'ArrowDown' })
    expect(shadow.activeElement).toBe(buttons[3])
    await waitFor(() =>
      expect(buttons[3].getAttribute('data-focus-visible-added')).toBe(''),
    )
  })

  it('dismisses the full emoji picker with an explicit close button', async () => {
    const { findAllByRole, findByRole, queryByRole } = renderRoom([
      event('$msg', 100),
    ])

    fireEvent.click((await findAllByRole('button', { name: 'React' }))[0])
    fireEvent.click(await findByRole('button', { name: 'More reactions' }))
    expect(await findByRole('dialog', { name: 'Emoji picker' })).toBeTruthy()

    fireEvent.click(await findByRole('button', { name: 'Close' }))

    expect(queryByRole('dialog', { name: 'Emoji picker' })).toBeNull()
    expect(queryByRole('group', { name: 'React with' })).toBeNull()
  })

  it('adds the selected full-picker emoji to recent compact reactions', async () => {
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId/reactions`,
        () => HttpResponse.json({ data: { event_id: '$rx' } }),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$msg', 100) }),
      ),
    )
    const { services, findAllByRole, findByRole } = renderRoom([
      event('$msg', 100),
    ])

    fireEvent.click((await findAllByRole('button', { name: 'React' }))[0])
    fireEvent.click(await findByRole('button', { name: 'More reactions' }))
    const dialog = await findByRole('dialog', { name: 'Emoji picker' })
    await waitFor(() =>
      expect(dialog.querySelector('emoji-picker')).not.toBeNull(),
    )
    dialog.querySelector('emoji-picker')?.dispatchEvent(
      new CustomEvent('emoji-click', {
        bubbles: true,
        detail: { unicode: '🔥' },
      }),
    )

    expect(services.settings.recentReactions.value).toEqual(['🔥'])

    fireEvent.click((await findAllByRole('button', { name: 'React' }))[0])
    expect(await findByRole('button', { name: '🔥' })).toBeTruthy()
  })

  it('canonicalizes selected full-picker emoji variants', async () => {
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId/reactions`,
        () => HttpResponse.json({ data: { event_id: '$rx' } }),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$msg', 100) }),
      ),
    )
    const { services, findAllByRole, findByRole } = renderRoom([
      event('$msg', 100),
    ])

    fireEvent.click((await findAllByRole('button', { name: 'React' }))[0])
    fireEvent.click(await findByRole('button', { name: 'More reactions' }))
    const dialog = await findByRole('dialog', { name: 'Emoji picker' })
    await waitFor(() =>
      expect(dialog.querySelector('emoji-picker')).not.toBeNull(),
    )
    dialog.querySelector('emoji-picker')?.dispatchEvent(
      new CustomEvent('emoji-click', {
        bubbles: true,
        detail: { unicode: '👍️' },
      }),
    )

    expect(services.settings.recentReactions.value).toEqual(['👍'])
  })

  it('shows defaults plus the three most recent non-default reactions', async () => {
    const { services, findAllByRole, findByRole, queryByRole } = renderRoom([
      event('$msg', 100),
    ])
    services.settings.recordRecentReaction('🔥')
    services.settings.recordRecentReaction('🦝')
    services.settings.recordRecentReaction('👍')
    services.settings.recordRecentReaction('🚀')

    fireEvent.click((await findAllByRole('button', { name: 'React' }))[0])

    expect(await findByRole('button', { name: '👍' })).toBeTruthy()
    expect(await findByRole('button', { name: '🚀' })).toBeTruthy()
    expect(await findByRole('button', { name: '🦝' })).toBeTruthy()
    expect(queryByRole('button', { name: '🔥' })).toBeNull()
  })
})

describe('threads', () => {
  it('opens a new thread from the message action row', async () => {
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: { events: [], next_cursor: null },
          }),
      ),
    )
    const { findAllByRole, findAllByText, findByLabelText, getByLabelText } =
      renderRoom([event('$root', 100)])

    fireEvent.click((await findAllByRole('button', { name: 'Thread' }))[0])

    expect(await findByLabelText('Thread')).toBeTruthy()
    expect(await findAllByText('body of $root')).toHaveLength(2)
    const threadComposer = getByLabelText(
      'Reply in thread',
    ) as HTMLTextAreaElement
    await waitFor(() => expect(document.activeElement).toBe(threadComposer))
  })

  it('inserts day separators when a thread spans multiple days', async () => {
    const day = 86_400_000
    const monday = Date.UTC(2026, 5, 1, 12, 0, 0)
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: {
              // Newest-first, matching the read API; the store reverses to
              // oldest-at-top the same way the room timeline does.
              events: [
                event('$m2', monday + day, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'next day',
                }),
                event('$m1', monday, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'same day as root',
                }),
              ],
              next_cursor: null,
            },
          }),
      ),
    )
    const { findByLabelText } = renderRoom(
      [event('$root', monday)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    const panel = await findByLabelText('Thread')
    await within(panel).findByText('next day')
    await waitFor(() => panelEventRow(panel, '$root'))

    const labels = [...panel.querySelectorAll('.day-separator')].map(
      (el) => el.textContent,
    )
    expect(labels).toHaveLength(2)
    expect(labels[0]).not.toBe(labels[1])
  })

  it('does not insert a second day heading when thread replies stay on the root day', async () => {
    const monday = Date.UTC(2026, 5, 1, 12, 0, 0)
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: {
              events: [
                event('$m1', monday + 60_000, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'later that day',
                }),
              ],
              next_cursor: null,
            },
          }),
      ),
    )
    const { findByLabelText } = renderRoom(
      [event('$root', monday)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    const panel = await findByLabelText('Thread')
    await within(panel).findByText('later that day')
    await waitFor(() => panelEventRow(panel, '$root'))

    expect(panel.querySelectorAll('.day-separator')).toHaveLength(1)
  })

  it('mobile swipe-right from a thread closes the thread panel', async () => {
    const media = mockSinglePane()
    try {
      const { findByLabelText, queryByLabelText } = renderRoom(
        [event('$root', 100)],
        `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
      )
      const panel = await findByLabelText('Thread')
      const timeline = panel.parentElement?.querySelector(
        '.room-stream',
      ) as HTMLElement

      fireEvent.touchStart(panel, {
        touches: [{ clientX: 90, clientY: 220 }],
      })
      fireEvent.touchMove(panel, {
        touches: [{ clientX: 150, clientY: 223 }],
      })
      expect(panel.classList.contains('mobile-back-dragging')).toBe(true)
      expect(panel.style.getPropertyValue('--mobile-back-offset')).toBe('60px')
      expect(
        timeline.classList.contains('mobile-back-destination-active'),
      ).toBe(true)
      expect(timeline.inert).toBe(true)
      fireEvent.touchEnd(panel, {
        changedTouches: [{ clientX: 198, clientY: 226 }],
      })

      await waitFor(() => expect(queryByLabelText('Thread')).toBeNull())
      expect(window.location.search).toBe('')
      expect(
        timeline.classList.contains('mobile-back-destination-active'),
      ).toBe(false)
      expect(timeline.inert).toBe(false)
    } finally {
      media.mockRestore()
    }
  })

  it('closing the thread panel via its Close button does not add a history entry, so a subsequent back goes to the room list', async () => {
    const media = mockSinglePane()
    function RoomListStub() {
      return <p>Rooms list</p>
    }
    const roomUrl = `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`
    try {
      // Mirror the real flow: RoomList's navigateToRoom pushes the room URL
      // on top of the room-list entry, rather than replacing it.
      window.history.replaceState(null, '', '/')
      window.history.pushState(null, '', roomUrl)

      const { findAllByRole, findByLabelText, findByRole, findByText } =
        renderRoom([event('$root', 100)], roomUrl, RoomListStub)
      await findByLabelText('Message Ops')
      const historyLengthBeforeThread = window.history.length

      fireEvent.click((await findAllByRole('button', { name: 'Thread' }))[0])
      await findByLabelText('Thread')

      fireEvent.click(await findByRole('button', { name: 'Close' }))
      await waitFor(() => expect(window.location.search).toBe(''))

      // Opening and closing the thread pane must not have pushed any new
      // history entries — it's pane state, not a page.
      expect(window.history.length).toBe(historyLengthBeforeThread)

      window.history.back()

      expect(await findByText('Rooms list')).toBeTruthy()
    } finally {
      media.mockRestore()
    }
  })

  it('opening room information closes the thread panel', async () => {
    const { findByLabelText, findByRole, queryByLabelText } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    expect(await findByLabelText('Thread')).toBeTruthy()

    fireEvent.click(
      await findByRole('button', { name: 'Open room information' }),
    )

    expect(await findByLabelText('Room information')).toBeTruthy()
    await waitFor(() => expect(queryByLabelText('Thread')).toBeNull())
  })

  it('opening a thread closes room information', async () => {
    const { findAllByRole, findByLabelText, findByRole, queryByLabelText } =
      renderRoom([event('$root', 100)])

    fireEvent.click(
      await findByRole('button', { name: 'Open room information' }),
    )
    expect(await findByLabelText('Room information')).toBeTruthy()

    fireEvent.click((await findAllByRole('button', { name: 'Thread' }))[0])

    expect(await findByLabelText('Thread')).toBeTruthy()
    await waitFor(() => expect(queryByLabelText('Room information')).toBeNull())
  })

  it('mobile swipe-right from the main timeline returns to the room list', async () => {
    const media = mockSinglePane()
    function RoomListStub() {
      return <p>Rooms list</p>
    }
    try {
      const { container, findByLabelText, findByText } = renderRoom(
        [event('$root', 100)],
        `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
        RoomListStub,
      )
      await findByLabelText('Message Ops')

      swipeRight(container.querySelector('.room-body')!)

      expect(await findByText('Rooms list')).toBeTruthy()
      expect(window.location.pathname).toBe('/')
    } finally {
      media.mockRestore()
    }
  })

  it('mobile swipe-right starting in the composer does not navigate', async () => {
    const media = mockSinglePane()
    try {
      const { findByLabelText } = renderRoom(
        [event('$root', 100)],
        `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
      )
      const composer = await findByLabelText('Message Ops')

      swipeRight(composer)

      expect(window.location.pathname).toContain('/rooms/')
    } finally {
      media.mockRestore()
    }
  })

  it('mobile swipe-right starting inside a horizontally scrollable element (e.g. a wide code block) does not navigate', async () => {
    const media = mockSinglePane()
    try {
      const { container, findByLabelText } = renderRoom(
        [event('$root', 100)],
        `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
      )
      await findByLabelText('Message Ops')

      const scrollable = container.querySelector('.room-stream') as HTMLElement
      scrollable.style.overflowX = 'auto'
      Object.defineProperty(scrollable, 'scrollWidth', {
        value: 400,
        configurable: true,
      })
      Object.defineProperty(scrollable, 'clientWidth', {
        value: 200,
        configurable: true,
      })

      swipeRight(scrollable)

      expect(window.location.pathname).toContain('/rooms/')
    } finally {
      media.mockRestore()
    }
  })

  it('mobile swipe-right claims the touchmove once a rightward drag is detected, so scrolling and selection do not fight the pan', async () => {
    const media = mockSinglePane()
    try {
      const { container, findByLabelText } = renderRoom(
        [event('$root', 100)],
        `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
      )
      await findByLabelText('Message Ops')
      const body = container.querySelector('.room-body')!

      fireEvent.touchStart(body, { touches: [{ clientX: 90, clientY: 220 }] })
      const notPrevented = fireEvent.touchMove(body, {
        touches: [{ clientX: 126, clientY: 222 }],
      })

      expect(notPrevented).toBe(false)
      const pane = container.querySelector('.room-stream') as HTMLElement
      expect(pane.classList.contains('mobile-back-dragging')).toBe(true)
      expect(pane.style.getPropertyValue('--mobile-back-offset')).toBe('36px')

      fireEvent.touchEnd(body, {
        changedTouches: [{ clientX: 126, clientY: 222 }],
      })
      expect(window.location.pathname).toContain('/rooms/')
      expect(pane.classList.contains('mobile-back-settling')).toBe(true)
      expect(pane.style.getPropertyValue('--mobile-back-offset')).toBe('0px')
    } finally {
      media.mockRestore()
    }
  })

  // A swipe from the left edge races the browser's own back gesture, which
  // ignores `preventDefault`: both fire, and the page then stalls ~500ms
  // without painting while the browser animates a stale snapshot. Declining
  // the band is what keeps that to a single navigation (ADR 0075).
  it('mobile swipe-right starting in the browser back-gesture edge band does not navigate', async () => {
    const media = mockSinglePane()
    try {
      const { container, findByLabelText } = renderRoom(
        [event('$root', 100)],
        `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
      )
      await findByLabelText('Message Ops')
      const body = container.querySelector('.room-body')!

      // Same travel as an accepted swipe — only the origin differs.
      swipeRight(body, 12, 120)

      expect(window.location.pathname).toContain('/rooms/')
    } finally {
      media.mockRestore()
    }
  })

  it('mobile swipe-right in the edge band leaves the touchmove unclaimed for the browser', async () => {
    const media = mockSinglePane()
    try {
      const { container, findByLabelText } = renderRoom(
        [event('$root', 100)],
        `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
      )
      await findByLabelText('Message Ops')
      const body = container.querySelector('.room-body')!

      fireEvent.touchStart(body, { touches: [{ clientX: 12, clientY: 220 }] })
      const notPrevented = fireEvent.touchMove(body, {
        touches: [{ clientX: 48, clientY: 222 }],
      })

      expect(notPrevented).toBe(true)
    } finally {
      media.mockRestore()
    }
  })

  // The shell's WKWebView has no browser swipe-back, so declining the band
  // there left it with no owner: an edge swipe did nothing (ADR 0075).
  it('mobile swipe-right from the edge band navigates in the native shell', async () => {
    const media = mockSinglePane()
    const shell = window as unknown as Record<string, unknown>
    shell.__TAURI_INTERNALS__ = {}
    try {
      const { container, findByLabelText } = renderRoom(
        [event('$root', 100)],
        `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
      )
      await findByLabelText('Message Ops')
      const body = container.querySelector('.room-body')!

      swipeRight(body, 2, 120)

      await waitFor(() =>
        expect(window.location.pathname).not.toContain('/rooms/'),
      )
    } finally {
      delete shell.__TAURI_INTERNALS__
      media.mockRestore()
    }
  })

  // A thumb crossing a phone from its edge arcs; the fixed 64px cap refused
  // this measured swipe (dx=390 dy=82) although it was plainly sideways.
  it('mobile swipe-right accepts a long swipe with a thumb-arc drift', async () => {
    const media = mockSinglePane()
    try {
      const { container, findByLabelText } = renderRoom(
        [event('$root', 100)],
        `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
      )
      await findByLabelText('Message Ops')
      const body = container.querySelector('.room-body')!

      fireEvent.touchStart(body, { touches: [{ clientX: 33, clientY: 300 }] })
      fireEvent.touchMove(body, { touches: [{ clientX: 200, clientY: 330 }] })
      fireEvent.touchEnd(body, {
        changedTouches: [{ clientX: 423, clientY: 382 }],
      })

      await waitFor(() =>
        expect(window.location.pathname).not.toContain('/rooms/'),
      )
    } finally {
      media.mockRestore()
    }
  })

  it('mobile swipe-right still refuses a short swipe that drifts past the cap', async () => {
    const media = mockSinglePane()
    try {
      const { container, findByLabelText } = renderRoom(
        [event('$root', 100)],
        `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
      )
      await findByLabelText('Message Ops')
      const body = container.querySelector('.room-body')!

      fireEvent.touchStart(body, { touches: [{ clientX: 90, clientY: 300 }] })
      fireEvent.touchMove(body, { touches: [{ clientX: 150, clientY: 310 }] })
      fireEvent.touchEnd(body, {
        changedTouches: [{ clientX: 200, clientY: 370 }],
      })
      await new Promise((resolve) => setTimeout(resolve, 250))

      expect(window.location.pathname).toContain('/rooms/')
    } finally {
      media.mockRestore()
    }
  })

  // A tap target needs a tap, and a drag that locked as a swipe is not one.
  // The on-device trace had back swipes refused for starting on an avatar
  // and a timestamp, which read as "swipe-back is broken".
  for (const [label, selector] of [
    ['the timestamp', '.event-time-copy time'],
    ['a message action button', '.event-action-button'],
  ] as const) {
    it(`mobile swipe-right starting on ${label} returns to the room list`, async () => {
      const media = mockSinglePane()
      try {
        const { container, findByLabelText } = renderRoom(
          [event('$root', 100)],
          `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
        )
        await findByLabelText('Message Ops')
        const control = container.querySelector(`.room-body ${selector}`)!
        expect(control).not.toBeNull()

        swipeRight(control)

        await waitFor(() =>
          expect(window.location.pathname).not.toContain('/rooms/'),
        )
      } finally {
        media.mockRestore()
      }
    })
  }

  // In-message links are tap targets like the avatar and timestamp above: a
  // drag that locks as a back swipe is not a tap, so it goes back rather than
  // being left to the link. Raised in review (#490) as untested.
  it('mobile swipe-right starting on an in-message link returns to the room list', async () => {
    const media = mockSinglePane()
    try {
      const body = 'see https://example.org/page for details'
      const { container, findByLabelText } = renderRoom(
        [event('$link', 100, { body, content: { msgtype: 'm.text', body } })],
        `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
      )
      await findByLabelText('Message Ops')
      const link = container.querySelector<HTMLAnchorElement>(
        '.room-body a[href^="https://example.org"]',
      )
      expect(link).not.toBeNull()
      const followed = vi.fn((click: Event) => click.preventDefault())
      link!.addEventListener('click', followed)

      swipeRight(link!)

      await waitFor(() =>
        expect(window.location.pathname).not.toContain('/rooms/'),
      )
      expect(followed).not.toHaveBeenCalled()
    } finally {
      media.mockRestore()
    }
  })

  it('/thread opens a thread on the latest visible message', async () => {
    let openedRoot: string | null = null
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        ({ params }) => {
          openedRoot = params.rootId as string
          return HttpResponse.json({
            data: { events: [], next_cursor: null },
          })
        },
      ),
    )
    const { findAllByText, findByLabelText } = renderRoom([
      event('$latest', 200),
      event('$old', 100),
    ])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/thread' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(openedRoot).toBe('$latest'))
    expect(await findByLabelText('Thread')).toBeTruthy()
    expect(await findAllByText('body of $latest')).toHaveLength(2)
    expect(textarea.value).toBe('')
    const threadComposer = (await findByLabelText(
      'Reply in thread',
    )) as HTMLTextAreaElement
    await waitFor(() => expect(document.activeElement).toBe(threadComposer))
  })

  it('hides thread members from the main timeline and badges the root', async () => {
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads`,
        () =>
          HttpResponse.json({
            data: [
              {
                root_event_id: '$root',
                reply_count: 2,
                latest_reply_event_id: '$m2',
                latest_reply_ts: 300,
              },
            ],
          }),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$root', 100) }),
      ),
    )
    const { findByText, queryByText } = renderRoom([
      event('$root', 100),
      event('$m1', 200, {
        relates_to: { rel_type: 'm.thread', event_id: '$root' },
        body: 'thread reply one',
      }),
    ])

    expect(await findByText('body of $root')).toBeTruthy()
    expect(await findByText('💬 2 replies')).toBeTruthy()
    expect(queryByText('thread reply one')).toBeNull()
  })

  it('keeps hidden thread replies unread until the thread panel loads', async () => {
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/devices/:deviceId/state/:namespace`,
        ({ params }) => {
          if (params.namespace === 'read_markers') {
            return HttpResponse.json({
              data: {
                namespace: 'read_markers',
                entries: {
                  [ROOM]: {
                    value: { event_id: '$before', origin_ts: 150 },
                    device_id: 'this-device',
                    updated_at: '2026-01-01T00:00:00Z',
                  },
                },
              },
            })
          }
          return HttpResponse.json({
            data: { namespace: params.namespace, entries: {} },
          })
        },
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads`,
        () =>
          HttpResponse.json({
            data: [
              {
                root_event_id: '$root',
                reply_count: 1,
                latest_reply_event_id: '$m1',
                latest_reply_ts: 200,
              },
            ],
          }),
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: {
              events: [
                event('$m1', 200, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'thread reply one',
                }),
              ],
              next_cursor: null,
            },
          }),
      ),
    )
    const { findByRole, findByText, queryByText } = renderRoom([
      event('$root', 100),
      event('$m1', 200, {
        relates_to: { rel_type: 'm.thread', event_id: '$root' },
        body: 'thread reply one',
      }),
    ])

    expect(await findByText('New')).toBeTruthy()
    expect(queryByText('thread reply one')).toBeNull()

    fireEvent.click(await findByRole('button', { name: /1 reply/ }))
    expect(await findByText('thread reply one')).toBeTruthy()
    await waitFor(() => expect(queryByText('New')).toBeNull())
  })

  it('opens a thread from the replies badge on touch pointer down', async () => {
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads`,
        () =>
          HttpResponse.json({
            data: [
              {
                root_event_id: '$root',
                reply_count: 2,
                latest_reply_event_id: '$m2',
                latest_reply_ts: 300,
              },
            ],
          }),
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () => HttpResponse.json({ data: { events: [], next_cursor: null } }),
      ),
    )
    const { findByText, findByLabelText } = renderRoom([event('$root', 100)])

    const badge = await findByText('💬 2 replies')
    fireEvent.pointerDown(badge, { pointerType: 'touch' })

    expect(await findByLabelText('Thread')).toBeTruthy()
  })

  it('?thread= opens the panel with the thread timeline and sends into it', async () => {
    let sendBody: Record<string, unknown> = {}
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: {
              events: [
                event('$m1', 200, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'inside the thread',
                  content: { msgtype: 'm.text', body: 'inside the thread' },
                }),
              ],
              next_cursor: null,
            },
          }),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$root', 100) }),
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/send`,
        async ({ request }) => {
          sendBody = (await request.json()) as Record<string, unknown>
          return HttpResponse.json({ data: { event_id: '$new' } })
        },
      ),
    )
    const { findByText, findAllByText, getByLabelText } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )

    expect(await findByText('inside the thread')).toBeTruthy()
    // The root body renders in the main timeline, the desktop room stream, and
    // the panel head. A thread deep link must not leave the room stream empty.
    expect(await findAllByText('body of $root')).toHaveLength(3)

    const textarea = getByLabelText('Reply in thread') as HTMLTextAreaElement
    fireEvent.input(textarea, { target: { value: 'thread send' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(sendBody.thread_root).toBe('$root'))
    expect(sendBody.reply_to).toBeNull()
    expect(sendBody.body).toBe('thread send')
  })

  it('/thread from the thread composer does not retarget the open thread', async () => {
    const threadRequests: string[] = []
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        ({ params }) => {
          threadRequests.push(params.rootId as string)
          return HttpResponse.json({
            data: {
              events: [
                event('$m1', 200, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'inside the thread',
                  content: { msgtype: 'm.text', body: 'inside the thread' },
                }),
              ],
              next_cursor: null,
            },
          })
        },
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$root', 100) }),
      ),
    )
    const { findByLabelText, findByText } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )

    expect(await findByText('inside the thread')).toBeTruthy()
    threadRequests.length = 0

    const textarea = (await findByLabelText(
      'Reply in thread',
    )) as HTMLTextAreaElement
    fireEvent.input(textarea, { target: { value: '/thread' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(textarea.value).toBe(''))
    expect(window.location.search).toBe('?thread=%24root')
    expect(threadRequests).toEqual([])
  })

  it('hides redacted thread replies when the setting is on', async () => {
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: {
              events: [
                event('$m1', 200, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'inside the thread',
                  content: { msgtype: 'm.text', body: 'inside the thread' },
                }),
                event('$m2', 300, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  redacted: true,
                  content: null,
                  body: null,
                  redaction_event_id: '$redaction',
                }),
              ],
              next_cursor: null,
            },
          }),
      ),
    )
    const { services, findByText, queryByText } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )

    expect(await findByText('inside the thread')).toBeTruthy()
    expect(await findByText('message deleted')).toBeTruthy()

    services.settings.hideRedactedEvents.value = true

    await waitFor(() => expect(queryByText('message deleted')).toBeNull())
    expect(await findByText('inside the thread')).toBeTruthy()
  })

  it('switches an already-open thread panel to the clicked thread root', async () => {
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads`,
        () =>
          HttpResponse.json({
            data: [
              {
                root_event_id: '$root1',
                reply_count: 1,
                latest_reply_event_id: '$root1-reply',
                latest_reply_ts: 300,
              },
              {
                root_event_id: '$root2',
                reply_count: 1,
                latest_reply_event_id: '$root2-reply',
                latest_reply_ts: 400,
              },
            ],
          }),
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        ({ params }) => {
          const rootId = params.rootId as string
          return HttpResponse.json({
            data: {
              events: [
                event(`${rootId}-reply`, 500, {
                  relates_to: {
                    rel_type: 'm.thread',
                    event_id: rootId,
                  },
                  body: `reply for ${rootId}`,
                }),
              ],
              next_cursor: null,
            },
          })
        },
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`,
        ({ params }) =>
          HttpResponse.json({ data: event(params.eventId as string, 200) }),
      ),
    )
    const { findAllByRole, findByLabelText } = renderRoom([
      event('$root2', 200),
      event('$root1', 100),
    ])

    const badges = await findAllByRole('button', { name: /1 reply/ })
    fireEvent.click(badges[0])
    const panel = await findByLabelText('Thread')
    expect(await within(panel).findByText('reply for $root1')).toBeTruthy()

    fireEvent.click(badges[1])
    const switchedPanel = await findByLabelText('Thread')

    expect(
      await within(switchedPanel).findByText('reply for $root2'),
    ).toBeTruthy()
    expect(within(switchedPanel).queryByText('reply for $root1')).toBeNull()
    expect(within(switchedPanel).queryByText('body of $root1')).toBeNull()
    expect(within(switchedPanel).getByText('body of $root2')).toBeTruthy()
  })

  it('replying from the thread pane keeps the thread root and sets reply_to', async () => {
    let sendBody: Record<string, unknown> = {}
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: {
              events: [
                event('$m1', 200, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'inside the thread',
                  content: { msgtype: 'm.text', body: 'inside the thread' },
                }),
              ],
              next_cursor: null,
            },
          }),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$root', 100) }),
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/send`,
        async ({ request }) => {
          sendBody = (await request.json()) as Record<string, unknown>
          return HttpResponse.json({ data: { event_id: '$new' } })
        },
      ),
    )
    const { findByLabelText, getByLabelText } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    const panel = await findByLabelText('Thread')
    await within(panel).findByText('inside the thread')

    fireEvent.click(
      within(panelEventRow(panel, '$m1')).getByRole('button', {
        name: 'Reply',
      }),
    )
    const textarea = getByLabelText('Reply in thread') as HTMLTextAreaElement
    fireEvent.input(textarea, { target: { value: 'specific reply' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(sendBody.body).toBe('specific reply'))
    expect(sendBody.thread_root).toBe('$root')
    expect(sendBody.reply_to).toBe('$m1')
  })

  it('reacts to a thread-pane message', async () => {
    let reactionBody: Record<string, unknown> = {}
    let reactionTarget: string | null = null
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: {
              events: [
                event('$m1', 200, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'inside the thread',
                }),
              ],
              next_cursor: null,
            },
          }),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$m1', 200) }),
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId/reactions`,
        async ({ params, request }) => {
          reactionTarget = params.eventId as string
          reactionBody = (await request.json()) as Record<string, unknown>
          return HttpResponse.json({ data: { event_id: '$reaction' } })
        },
      ),
    )
    const { findByLabelText } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    const panel = await findByLabelText('Thread')
    await within(panel).findByText('inside the thread')

    fireEvent.click(
      within(panelEventRow(panel, '$m1')).getByRole('button', {
        name: 'React',
      }),
    )
    fireEvent.click(
      within(panelEventRow(panel, '$m1')).getByRole('button', { name: '👍' }),
    )

    await waitFor(() => expect(reactionBody.key).toBe('👍'))
    expect(reactionTarget).toBe('$m1')
  })

  it('lets the thread root use message actions except opening a nested thread', async () => {
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: {
              events: [
                event('$m1', 200, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'inside the thread',
                }),
              ],
              next_cursor: null,
            },
          }),
      ),
    )
    const { findByLabelText } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    const panel = await findByLabelText('Thread')
    await within(panel).findByText('inside the thread')
    const rootRow = await waitFor(() => panelEventRow(panel, '$root'))

    expect(within(rootRow).getByRole('button', { name: 'Reply' })).toBeTruthy()
    expect(within(rootRow).getByRole('button', { name: 'React' })).toBeTruthy()
    expect(within(rootRow).queryByRole('button', { name: 'Thread' })).toBeNull()
    expect(within(panel).queryByRole('button', { name: 'Thread' })).toBeNull()
  })

  it('reacts to the thread root from the thread pane', async () => {
    let reactionBody: Record<string, unknown> = {}
    let reactionTarget: string | null = null
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: { events: [], next_cursor: null },
          }),
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId/reactions`,
        async ({ params, request }) => {
          reactionTarget = params.eventId as string
          reactionBody = (await request.json()) as Record<string, unknown>
          return HttpResponse.json({ data: { event_id: '$reaction' } })
        },
      ),
    )
    const { findByLabelText } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    const panel = await findByLabelText('Thread')
    const rootRow = await waitFor(() => panelEventRow(panel, '$root'))

    fireEvent.click(
      within(rootRow).getByRole('button', {
        name: 'React',
      }),
    )
    fireEvent.click(within(panel).getByRole('button', { name: '👍' }))

    await waitFor(() => expect(reactionBody.key).toBe('👍'))
    expect(reactionTarget).toBe('$root')
  })

  it('edits an own message from the thread pane', async () => {
    let editBody: Record<string, unknown> = {}
    let editTarget: string | null = null
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: {
              events: [
                event('$mine', 200, {
                  sender: OWN_USER,
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'thread typo',
                }),
              ],
              next_cursor: null,
            },
          }),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$mine', 200, { sender: OWN_USER }) }),
      ),
      http.put(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId`,
        async ({ params, request }) => {
          editTarget = params.eventId as string
          editBody = (await request.json()) as Record<string, unknown>
          return HttpResponse.json({ data: { event_id: '$edit' } })
        },
      ),
    )
    const { findByLabelText, getByLabelText } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    const panel = await findByLabelText('Thread')
    await within(panel).findByText('thread typo')

    fireEvent.click(await within(panel).findByRole('button', { name: 'Edit' }))
    const textarea = getByLabelText('Reply in thread') as HTMLTextAreaElement
    expect(textarea.value).toBe('thread typo')
    fireEvent.input(textarea, { target: { value: 'thread fix' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(editBody.body).toBe('thread fix'))
    expect(editTarget).toBe('$mine')
  })

  it('deletes an own message from the thread pane after confirmation', async () => {
    let deletedTarget: string | null = null
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: {
              events: [
                event('$mine', 200, {
                  sender: OWN_USER,
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'remove me',
                }),
              ],
              next_cursor: null,
            },
          }),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({
          data: event('$mine', 200, { sender: OWN_USER, redacted: true }),
        }),
      ),
      http.delete(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/events/:eventId`,
        ({ params }) => {
          deletedTarget = params.eventId as string
          return HttpResponse.json({ data: { event_id: '$redaction' } })
        },
      ),
    )
    const { findByLabelText } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    const panel = await findByLabelText('Thread')
    await within(panel).findByText('remove me')

    fireEvent.click(
      await within(panel).findByRole('button', { name: 'Delete' }),
    )
    fireEvent.click(
      within(panel).getByRole('button', { name: 'Confirm delete' }),
    )

    await waitFor(() => expect(deletedTarget).toBe('$mine'))
  })

  it('sends media into the thread, not the room (ADR 0065)', async () => {
    let mediaBody: Record<string, unknown> = {}
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () => HttpResponse.json({ data: { events: [], next_cursor: null } }),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$root', 100) }),
      ),
      http.post(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/media/uploads`, () =>
        HttpResponse.json({
          data: { upload_id: '22222222-2222-4222-8222-222222222222' },
        }),
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/send-media`,
        async ({ request }) => {
          mediaBody = (await request.json()) as Record<string, unknown>
          return HttpResponse.json({ data: { event_id: '$img' } })
        },
      ),
    )
    const { getByLabelText, findByLabelText, findByText } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    const panel = await findByLabelText('Thread')

    fireEvent.drop(panel, {
      dataTransfer: {
        files: [new File(['bytes'], 'cat.png', { type: 'image/png' })],
        types: ['Files'],
      },
    })
    await findByText('cat.png')

    const textarea = getByLabelText('Reply in thread') as HTMLTextAreaElement
    fireEvent.keyDown(textarea, { key: 'Enter' })

    // The thread-scoped store supplies thread_root, so a file dropped in the
    // panel cannot leak into the room timeline.
    await waitFor(() => expect(mediaBody.thread_root).toBe('$root'))
    expect(mediaBody.caption).toBeNull()
  })

  it('an open thread panel appends a live reply frame (WCR-06)', async () => {
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: {
              events: [
                event('$m1', 200, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'first reply',
                  content: { msgtype: 'm.text', body: 'first reply' },
                }),
              ],
              next_cursor: null,
            },
          }),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$root', 100) }),
      ),
    )
    const { services, findByText } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    expect(await findByText('first reply')).toBeTruthy()

    // A reply broadcast while the panel is open must appear without a
    // reload — the main timeline hides thread members, so the panel is the
    // only surface that can show it.
    services.live.start()
    services.sockets[0].emitOpen()
    services.sockets[0].emitMessage(
      JSON.stringify({
        type: 'timeline.event',
        account_id: ACCOUNT,
        payload: event('$m2', 300, {
          relates_to: { rel_type: 'm.thread', event_id: '$root' },
          body: 'live reply',
          content: { msgtype: 'm.text', body: 'live reply' },
        }),
      }),
    )
    expect(await findByText('live reply')).toBeTruthy()
  })
})

describe('keyboard shortcuts (ADR 0078)', () => {
  it('ArrowUp on an empty composer edits your last message', async () => {
    const { findByLabelText, findByText } = renderRoom([
      event('$theirs', 100),
      event('$mine', 200, { sender: OWN_USER, body: 'my last words' }),
      // Newer, but not ours — so it is not the one Up should pick.
      event('$later', 300),
    ])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.keyDown(textarea, { key: 'ArrowUp' })

    expect(await findByText('Editing')).toBeTruthy()
    const editing = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    expect(editing.value).toBe('my last words')
  })

  it('ArrowUp in the thread composer edits your last message in that thread', async () => {
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: {
              events: [
                // Older, and ours: Up must pass over it for the newer one.
                event('$t-older', 150, {
                  sender: OWN_USER,
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'older thread words',
                  content: { msgtype: 'm.text', body: 'older thread words' },
                }),
                event('$t-mine', 200, {
                  sender: OWN_USER,
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'thread words',
                  content: { msgtype: 'm.text', body: 'thread words' },
                }),
                // Newer, but not ours.
                event('$t-theirs', 250, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                  body: 'their thread reply',
                  content: { msgtype: 'm.text', body: 'their thread reply' },
                }),
              ],
              next_cursor: null,
            },
          }),
      ),
      http.get(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`, () =>
        HttpResponse.json({ data: event('$root', 100) }),
      ),
    )
    const { findByText, findByLabelText, getByLabelText } = renderRoom(
      [
        event('$root', 100),
        // Ours and newer than anything in the thread, but in the room: the
        // thread composer must not reach out of its thread for it.
        event('$main-mine', 300, { sender: OWN_USER, body: 'room words' }),
      ],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    await findByText('their thread reply')
    // Who "you" are comes with the room entry, which names the room composer.
    await findByLabelText('Message Ops')

    fireEvent.keyDown(getByLabelText('Reply in thread'), { key: 'ArrowUp' })

    expect(await findByText('Editing')).toBeTruthy()
    const editing = (await findByLabelText(
      'Reply in thread',
    )) as HTMLTextAreaElement
    expect(editing.value).toBe('thread words')
    expect((getByLabelText('Message Ops') as HTMLTextAreaElement).value).toBe(
      '',
    )
  })

  it('ArrowUp does nothing when the composer has text or a banner is up', async () => {
    const { findByLabelText, queryByText, findAllByRole } = renderRoom([
      event('$mine', 200, { sender: OWN_USER, body: 'my last words' }),
    ])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: 'half a thought' } })
    fireEvent.keyDown(textarea, { key: 'ArrowUp' })
    expect(queryByText('Editing')).toBeNull()
    expect(textarea.value).toBe('half a thought')

    // With a reply banner up, Up must not swap it for an edit.
    fireEvent.input(textarea, { target: { value: '' } })
    fireEvent.click((await findAllByRole('button', { name: 'Reply' }))[0])
    await findByLabelText('Message Ops')
    fireEvent.keyDown(
      (await findByLabelText('Message Ops')) as HTMLTextAreaElement,
      { key: 'ArrowUp' },
    )
    expect(queryByText('Editing')).toBeNull()
    expect(queryByText('Replying to')).toBeTruthy()
  })

  it('ArrowUp skips messages that cannot be edited', async () => {
    const { findByLabelText, findByText } = renderRoom([
      event('$old', 100, { sender: OWN_USER, body: 'editable one' }),
      event('$redacted', 200, { sender: OWN_USER, redacted: true }),
    ])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.keyDown(textarea, { key: 'ArrowUp' })

    expect(await findByText('Editing')).toBeTruthy()
    expect(
      ((await findByLabelText('Message Ops')) as HTMLTextAreaElement).value,
    ).toBe('editable one')
  })

  it('Escape closes the thread panel, then hands focus to the composer', async () => {
    const { services, findByLabelText, queryByLabelText } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    await findByLabelText('Thread')
    const before = services.composerFocus.value

    fireEvent.keyDown(document.body, { key: 'Escape' })

    await waitFor(() => expect(queryByLabelText('Thread')).toBeNull())
    expect(services.composerFocus.value).toBe(before + 1)
  })

  it('Escape cancelling a reply banner does not also close the thread', async () => {
    const {
      services,
      findByLabelText,
      findAllByRole,
      findByText,
      queryByText,
    } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    await findByLabelText('Thread')
    fireEvent.click((await findAllByRole('button', { name: 'Reply' }))[0])
    expect(await findByText('Replying to')).toBeTruthy()
    const before = services.composerFocus.value

    // The composer claims this Escape; the thread panel must survive it.
    fireEvent.keyDown(
      (await findByLabelText('Message Ops')) as HTMLTextAreaElement,
      { key: 'Escape' },
    )

    await waitFor(() => expect(queryByText('Replying to')).toBeNull())
    expect(await findByLabelText('Thread')).toBeTruthy()
    expect(services.composerFocus.value).toBe(before)
  })
})

describe('room command', () => {
  it('/room offers room-name completions and switches to the selected room', async () => {
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: OWN_USER,
              room_id: ROOM,
              name: 'Ops',
              canonical_alias: null,
              topic: null,
              last_activity_ts: 0,
            },
            {
              account_id: ACCOUNT,
              account_user_id: OWN_USER,
              room_id: OTHER_ROOM,
              name: 'axontest',
              canonical_alias: '#axontest:bostoncoop.net',
              topic: null,
              last_activity_ts: 1,
            },
          ],
        }),
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/timeline`,
        () => HttpResponse.json({ data: { events: [], next_cursor: null } }),
      ),
    )
    const { findByLabelText, findByRole } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/room axont' } })

    const menu = await findByRole('listbox', { name: 'Room matches' })
    expect(menu.textContent).toContain('#axontest:bostoncoop.net')

    fireEvent.keyDown(textarea, { key: 'Enter' })
    expect(textarea.value).toBe('/room #axontest:bostoncoop.net ')

    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() =>
      expect(window.location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent(OTHER_ROOM)}`,
      ),
    )

    // The keyed composer remounts for the new room; focus should follow it so
    // the user can keep typing without reaching for the mouse.
    const newComposer = (await findByLabelText(
      'Message axontest',
    )) as HTMLTextAreaElement
    await waitFor(() => expect(document.activeElement).toBe(newComposer))
  })

  it.each(['/room', '/pin'])(
    '%s neither offers nor resolves an image pack room (ADR 0156)',
    async (command) => {
      server.use(
        http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
          HttpResponse.json({
            data: [
              {
                account_id: ACCOUNT,
                account_user_id: OWN_USER,
                room_id: ROOM,
                name: 'Ops',
                last_activity_ts: 0,
              },
              {
                account_id: ACCOUNT,
                account_user_id: OWN_USER,
                room_id: OTHER_ROOM,
                name: 'packs',
                room_type: 'com.beeper.image_pack',
                last_activity_ts: 1,
              },
            ],
          }),
        ),
      )
      const { findByLabelText, findByText, queryByRole } = renderRoom([
        event('$root', 100),
      ])
      const textarea = (await findByLabelText(
        'Message Ops',
      )) as HTMLTextAreaElement

      fireEvent.input(textarea, { target: { value: `${command} packs` } })
      expect(queryByRole('listbox', { name: 'Room matches' })).toBeNull()
      fireEvent.keyDown(textarea, { key: 'Enter' })

      expect(await findByText('room not found: packs')).toBeTruthy()
      expect(window.location.pathname).not.toContain(
        encodeURIComponent(OTHER_ROOM),
      )
    },
  )

  it('/switch is a /room alias', async () => {
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: OWN_USER,
              room_id: ROOM,
              name: 'Ops',
              canonical_alias: null,
              topic: null,
              last_activity_ts: 0,
            },
            {
              account_id: ACCOUNT,
              account_user_id: OWN_USER,
              room_id: OTHER_ROOM,
              name: 'axontest',
              canonical_alias: '#axontest:bostoncoop.net',
              topic: null,
              last_activity_ts: 1,
            },
          ],
        }),
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/timeline`,
        () => HttpResponse.json({ data: { events: [], next_cursor: null } }),
      ),
    )
    const { findByLabelText } = renderRoom(
      [event('$root', 100)],
      undefined,
      RoomsIndexStub,
    )
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/switch axontest' } })
    fireEvent.keyDown(textarea, { key: 'Escape' })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() =>
      expect(window.location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent(OTHER_ROOM)}`,
      ),
    )
  })

  it('/search opens the URL-addressed search overlay with its args', async () => {
    const { findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/search deploy failed' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    // The overlay itself is ShellChrome's mount (SearchOverlay.test.tsx);
    // the command's contract is the URL param, cleared composer included.
    await waitFor(() =>
      expect(window.location.search).toBe('?search=deploy+failed'),
    )
    expect(textarea.value).toBe('')
  })

  it('answers a bare /room with its usage, not "unknown command"', async () => {
    const { findByLabelText, findByText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/room' } })
    fireEvent.keyDown(textarea, { key: 'Escape' }) // dismiss the completion menu
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(await findByText('usage: /room <room>')).toBeTruthy()
    // A known command used wrong keeps its text so it can be corrected.
    expect(textarea.value).toBe('/room')
  })

  it('/sort updates the persisted room-list sort', async () => {
    const { services, findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/sort oldest' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(services.settings.roomSort.value).toBe('oldest')
    expect(textarea.value).toBe('')
  })

  it('/pin and /unpin default to the current room', async () => {
    const { services, findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    const key = `${ACCOUNT}/${ROOM}`
    await waitFor(() =>
      expect(
        services.rooms.rooms.value.some((room) => roomKey(room) === key),
      ).toBe(true),
    )

    fireEvent.input(textarea, { target: { value: '/pin' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() =>
      expect(
        services.rooms.rooms.value
          .find((room) => roomKey(room) === key)
          ?.tags?.some((tag) => tag.name === 'm.favourite'),
      ).toBe(true),
    )

    fireEvent.input(textarea, { target: { value: '/unpin' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() =>
      expect(
        services.rooms.rooms.value
          .find((room) => roomKey(room) === key)
          ?.tags?.some((tag) => tag.name === 'm.favourite'),
      ).toBe(false),
    )
  })

  it('/unpin finds a favourite pack room by name, after any listed room (ADR 0156)', async () => {
    const row = (room_id: string, name: string, room_type: string | null) => ({
      account_id: ACCOUNT,
      account_user_id: OWN_USER,
      room_id,
      name,
      room_type,
      last_activity_ts: 0,
      tags: [{ name: 'm.favourite', order: 0.5 }],
    })
    const pack = 'com.beeper.image_pack'
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [
            row(ROOM, 'Ops', null),
            row('!packs:hs', 'Packs', pack),
            row('!listed:hs', 'Stickers', null),
            row('!hidden:hs', 'Stickers', pack),
          ],
        }),
      ),
    )
    const { services, findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    const favourites = () =>
      services.rooms.rooms.value
        .filter((room) => room.tags?.some((tag) => tag.name === 'm.favourite'))
        .map((room) => room.room_id)
    const run = (command: string) => {
      fireEvent.input(textarea, { target: { value: command } })
      fireEvent.keyDown(textarea, { key: 'Enter' })
    }

    run('/unpin Packs')
    await waitFor(() =>
      expect(favourites()).toEqual([ROOM, '!listed:hs', '!hidden:hs']),
    )
    run('/unpin Stickers')
    await waitFor(() => expect(favourites()).toEqual([ROOM, '!hidden:hs']))
  })

  it('/lowpriority toggles, and on/off set, the current room', async () => {
    const { services, findByLabelText, findByText } = renderRoom([
      event('$root', 100),
    ])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    const key = `${ACCOUNT}/${ROOM}`
    const lowPriority = () =>
      services.rooms.rooms.value
        .find((room) => roomKey(room) === key)
        ?.tags?.some((tag) => tag.name === 'm.lowpriority') ?? false
    await waitFor(() =>
      expect(
        services.rooms.rooms.value.some((room) => roomKey(room) === key),
      ).toBe(true),
    )
    const send = (body: string) => {
      fireEvent.input(textarea, { target: { value: body } })
      fireEvent.keyDown(textarea, { key: 'Enter' })
    }

    send('/lowpriority')
    await waitFor(() => expect(lowPriority()).toBe(true))
    send('/lowpriority on')
    await waitFor(() => expect(textarea.value).toBe(''))
    expect(lowPriority()).toBe(true)
    send('/lowpriority')
    await waitFor(() => expect(lowPriority()).toBe(false))
    send('/lowpriority off')
    await waitFor(() => expect(textarea.value).toBe(''))
    expect(lowPriority()).toBe(false)

    send('/lowpriority maybe')
    expect(await findByText('usage: /lowpriority [on|off]')).toBeTruthy()
  })

  it('/direct toggles, and on/off set, whether the room is a direct message', async () => {
    const directPath = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/direct`
    const writes: string[] = []
    server.use(
      http.put(directPath, () => {
        writes.push('on')
        return HttpResponse.json({ data: {} })
      }),
      http.delete(directPath, () => {
        writes.push('off')
        return HttpResponse.json({ data: {} })
      }),
    )
    const { services, findByLabelText, findByText } = renderRoom([
      event('$root', 100),
    ])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    const key = `${ACCOUNT}/${ROOM}`
    const direct = () =>
      services.rooms.rooms.value.find((room) => roomKey(room) === key)
        ?.is_direct === true
    await waitFor(() =>
      expect(
        services.rooms.rooms.value.some((room) => roomKey(room) === key),
      ).toBe(true),
    )
    const send = (body: string) => {
      fireEvent.input(textarea, { target: { value: body } })
      fireEvent.keyDown(textarea, { key: 'Enter' })
    }

    send('/direct')
    await waitFor(() => expect(direct()).toBe(true))
    send('/direct on')
    await waitFor(() => expect(writes).toHaveLength(2))
    expect(direct()).toBe(true)
    send('/direct')
    await waitFor(() => expect(direct()).toBe(false))
    send('/direct off')
    await waitFor(() => expect(writes).toHaveLength(4))
    expect(direct()).toBe(false)
    expect(writes).toEqual(['on', 'on', 'off', 'off'])

    send('/direct maybe')
    expect(await findByText('usage: /direct [on|off]')).toBeTruthy()
    expect(writes).toHaveLength(4)

    // gomuks's names set, never toggle.
    send('/converttodm')
    await waitFor(() => expect(writes).toHaveLength(5))
    expect(direct()).toBe(true)
    send('/converttodm')
    await waitFor(() => expect(writes).toHaveLength(6))
    expect(direct()).toBe(true)
    send('/converttoroom')
    await waitFor(() => expect(writes).toHaveLength(7))
    expect(direct()).toBe(false)
    expect(writes.slice(4)).toEqual(['on', 'on', 'off'])
    send('/converttoroom now')
    expect(await findByText('usage: /converttoroom')).toBeTruthy()
    expect(writes).toHaveLength(7)
  })

  it('/direct reports a refused write and leaves the room as it was', async () => {
    const directPath = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/direct`
    server.use(
      http.put(directPath, () =>
        HttpResponse.json(
          {
            error: {
              code: 'invalid_request',
              message: 'this room has more than 100 other members',
            },
          },
          { status: 400 },
        ),
      ),
    )
    const { services, findByLabelText, findByText } = renderRoom([
      event('$root', 100),
    ])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement
    const key = `${ACCOUNT}/${ROOM}`
    await waitFor(() =>
      expect(
        services.rooms.rooms.value.some((room) => roomKey(room) === key),
      ).toBe(true),
    )
    fireEvent.input(textarea, { target: { value: '/direct on' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })
    expect(
      await findByText(
        'Could not change direct message: this room has more than 100 other members',
      ),
    ).toBeTruthy()
    expect(
      services.rooms.rooms.value.find((room) => roomKey(room) === key)
        ?.is_direct === true,
    ).toBe(false)
  })

  describe('notification commands (ADR 0145 § 5)', () => {
    const modePath = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/notification-mode`

    /** A room whose mode is `initial` and that records each write. */
    function modeServer(initial: string) {
      let mode = initial
      const writes: string[] = []
      server.use(
        http.get(modePath, () =>
          HttpResponse.json({
            data: { mode, effective_mode: mode === 'default' ? 'all' : mode },
          }),
        ),
        http.put(modePath, async ({ request }) => {
          mode = ((await request.json()) as { mode: string }).mode
          writes.push(mode)
          return HttpResponse.json({
            data: { mode, effective_mode: mode === 'default' ? 'all' : mode },
          })
        }),
      )
      return writes
    }

    async function joinedComposer(view: ReturnType<typeof renderRoom>) {
      const textarea = (await view.findByLabelText(
        'Message Ops',
      )) as HTMLTextAreaElement
      await waitFor(() =>
        expect(
          view.services.rooms.rooms.value.some((room) => room.room_id === ROOM),
        ).toBe(true),
      )
      return (body: string) => {
        fireEvent.input(textarea, { target: { value: body } })
        fireEvent.keyDown(textarea, { key: 'Enter' })
        return textarea
      }
    }

    it('/mute and /notify write the room mode', async () => {
      const writes = modeServer('default')
      const send = await joinedComposer(renderRoom([event('$root', 100)]))

      const textarea = send('/mute')
      await waitFor(() => expect(writes).toEqual(['mute']))
      await waitFor(() => expect(textarea.value).toBe(''))
      send('/notify mentions')
      await waitFor(() =>
        expect(writes).toEqual(['mute', 'mentions_and_keywords']),
      )
      send('/notify ALL')
      await waitFor(() =>
        expect(writes).toEqual(['mute', 'mentions_and_keywords', 'all']),
      )
      send('/notify default')
      await waitFor(() => expect(writes).toHaveLength(4))
      expect(writes[3]).toBe('default')
    })

    it('/unmute returns a muted room to the default', async () => {
      const writes = modeServer('mute')
      const send = await joinedComposer(renderRoom([event('$root', 100)]))
      const textarea = send('/unmute')
      await waitFor(() => expect(writes).toEqual(['default']))
      await waitFor(() => expect(textarea.value).toBe(''))
    })

    it('/unmute leaves a room that is not muted alone', async () => {
      const writes = modeServer('mentions_and_keywords')
      const view = renderRoom([event('$root', 100)])
      const send = await joinedComposer(view)
      send('/unmute')
      expect(await view.findByText('This room is not muted.')).toBeTruthy()
      expect(writes).toEqual([])
    })

    it('/notify without a known mode answers with its usage', async () => {
      const writes = modeServer('default')
      const view = renderRoom([event('$root', 100)])
      const send = await joinedComposer(view)
      const textarea = send('/notify loud')
      expect(
        await view.findByText('usage: /notify <all|mentions|mute|default>'),
      ).toBeTruthy()
      expect(textarea.value).toBe('/notify loud')
      send('/mute now')
      expect(await view.findByText('usage: /mute')).toBeTruthy()
      expect(writes).toEqual([])
    })

    it('keeps the command when the write fails', async () => {
      server.use(
        http.put(modePath, () =>
          HttpResponse.json(
            { error: { code: 'upstream', message: 'homeserver said no' } },
            { status: 502 },
          ),
        ),
      )
      const view = renderRoom([event('$root', 100)])
      const send = await joinedComposer(view)
      const textarea = send('/mute')
      expect(
        await view.findByText(
          'Could not change notifications: homeserver said no',
        ),
      ).toBeTruthy()
      expect(textarea.value).toBe('/mute')
    })
  })

  it('/refresh and /rooms refresh the room list', async () => {
    let roomRequests = 0
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, () => {
        roomRequests += 1
        return HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: OWN_USER,
              room_id: ROOM,
              name: 'Ops',
              canonical_alias: null,
              topic: null,
              last_activity_ts: 0,
            },
          ],
        })
      }),
    )
    const { findByLabelText } = renderRoom([event('$root', 100)])
    await waitFor(() => expect(roomRequests).toBeGreaterThan(0))
    const mountedRequests = roomRequests
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/refresh' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() => expect(roomRequests).toBeGreaterThan(mountedRequests))
    const refreshedRequests = roomRequests

    fireEvent.input(textarea, { target: { value: '/rooms' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() => expect(roomRequests).toBeGreaterThan(refreshedRequests))
  })

  it('/join posts the M19c mutation and routes to the joined room', async () => {
    const joinedRoom = '!joined:hs'
    let joinBody: unknown = null
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`,
        async ({ request }) => {
          joinBody = await request.json()
          return HttpResponse.json({ data: { room_id: joinedRoom } })
        },
      ),
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: OWN_USER,
              room_id: joinedRoom,
              name: 'Joined',
              canonical_alias: null,
              topic: null,
              last_activity_ts: 0,
            },
          ],
        }),
      ),
    )
    const { findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/join #joined:hs' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() =>
      expect(window.location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent(joinedRoom)}`,
      ),
    )
    expect(joinBody).toEqual({
      room_id_or_alias: '#joined:hs',
      server_names: [],
    })
  })

  it.each([
    ['/join joined:hs', '#joined:hs'],
    ['/join joined@hs', '#joined:hs'],
    ['/join #joined', '#joined:hs'],
  ])('/join accepts shorthand alias %s', async (command, roomIdOrAlias) => {
    const joinedRoom = '!joined:hs'
    let joinBody: unknown = null
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`,
        async ({ request }) => {
          joinBody = await request.json()
          return HttpResponse.json({ data: { room_id: joinedRoom } })
        },
      ),
    )
    const { findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText(
      command === '/join #joined' ? 'Message Ops' : 'Message',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: command } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() =>
      expect(joinBody).toEqual({
        room_id_or_alias: roomIdOrAlias,
        server_names: [],
      }),
    )
  })

  it('/join shows a pending status while the request is in flight', async () => {
    const joinedRoom = '!joined:hs'
    let joinStarted = false
    let resolveJoin: (response: Response) => void = () => {}
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`, () => {
        joinStarted = true
        return new Promise<Response>((resolve) => {
          resolveJoin = resolve
        })
      }),
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: OWN_USER,
              room_id: ROOM,
              name: 'Ops',
              canonical_alias: '#ops:hs',
              topic: null,
              last_activity_ts: 1,
            },
          ],
        }),
      ),
    )
    const { findByLabelText, findByRole, queryByRole } = renderRoom([
      event('$root', 100),
    ])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/join #joined:hs' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    const status = await findByRole('status')
    expect(status.textContent).toBe('Joining #joined:hs…')
    expect(status.closest('.composer')).not.toBeNull()
    await waitFor(() => expect(joinStarted).toBe(true))

    resolveJoin(HttpResponse.json({ data: { room_id: joinedRoom } }))
    await waitFor(() =>
      expect(window.location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent(joinedRoom)}`,
      ),
    )
    await waitFor(() => expect(queryByRole('status')).toBeNull())
  })

  it('/join accepts a Matrix.to event link with via hints', async () => {
    const joinedRoom = '!joined:hs'
    let joinBody: unknown = null
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`,
        async ({ request }) => {
          joinBody = await request.json()
          return HttpResponse.json({ data: { room_id: joinedRoom } })
        },
      ),
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: OWN_USER,
              room_id: ROOM,
              name: 'Ops',
              canonical_alias: '#ops:hs',
              topic: null,
              last_activity_ts: 1,
            },
          ],
        }),
      ),
    )
    const { findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, {
      target: {
        value:
          '/join https://matrix.to/#/%23joined%3Ahs/%24event?via=hs&via=backup',
      },
    })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() =>
      expect(window.location.href).toContain(
        `/${ACCOUNT}/rooms/${encodeURIComponent(joinedRoom)}?event=%24event`,
      ),
    )
    expect(joinBody).toEqual({
      room_id_or_alias: '#joined:hs',
      server_names: ['hs', 'backup'],
    })
  })

  it('/join without a target opens the find/join room interface', async () => {
    const { findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/join' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() =>
      expect(window.location.pathname).toBe('/rooms/discover'),
    )
  })

  it('/find opens the room directory search interface', async () => {
    const { findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/find' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => {
      expect(window.location.pathname).toBe('/rooms/discover')
      expect(window.location.hash).toBe('#find')
    })
  })

  it('/create opens the create-room interface', async () => {
    const { findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/create' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => {
      expect(window.location.pathname).toBe('/rooms/create')
      expect(window.location.hash).toBe('#create')
    })
  })

  it('/create with arguments answers with usage', async () => {
    const { findByLabelText, findByText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/create extra' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(await findByText('usage: /create')).toBeTruthy()
    expect(textarea.value).toBe('/create extra')
  })

  it('/dm without a target opens the direct-message form', async () => {
    const { findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/dm' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(window.location.pathname).toBe('/rooms/dm'))
  })

  it('/invite sends normalized Matrix user IDs to the current room', async () => {
    const inviteBodies: unknown[] = []
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/invite`,
        async ({ request }) => {
          inviteBodies.push(await request.json())
          return HttpResponse.json({ data: {} })
        },
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/members`,
        () =>
          HttpResponse.json({
            data: [
              {
                user_id: OWN_USER,
                membership: 'join',
                display_name: 'Me',
                avatar_url: null,
              },
              {
                user_id: '@alice:hs',
                membership: 'invite',
                display_name: 'Alice',
                avatar_url: null,
              },
              {
                user_id: '@bob:Example.ORG',
                membership: 'invite',
                display_name: 'Bob',
                avatar_url: null,
              },
            ],
          }),
      ),
    )
    const { findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, {
      target: { value: '/invite Alice Bob:Example.ORG' },
    })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() =>
      expect(inviteBodies).toEqual([
        { user_id: '@alice:hs' },
        { user_id: '@bob:Example.ORG' },
      ]),
    )
    await waitFor(() => expect(textarea.value).toBe(''))
  })

  it('/invite leaves the command recoverable when the server rejects it', async () => {
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/invite`,
        () =>
          HttpResponse.json(
            {
              error: {
                code: 'forbidden',
                message: 'invite blocked',
              },
            },
            { status: 403 },
          ),
      ),
    )
    const { findByLabelText, findByText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/invite bob' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(
      await findByText(
        'Could not invite users. This account is not allowed to invite people to this room.',
      ),
    ).toBeTruthy()
    expect(textarea.value).toBe('/invite bob')
  })

  it('/dm starts a direct message by localpart and routes to the room', async () => {
    const createdRoom = '!dm:hs'
    let dmBody: unknown = null
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [] }),
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/dm`,
        async ({ request }) => {
          dmBody = await request.json()
          return HttpResponse.json({ data: { room_id: createdRoom } })
        },
      ),
    )
    const { findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/dm bob' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(dmBody).toEqual({ user_id: '@bob:hs' }))
    await waitFor(() =>
      expect(window.location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent(createdRoom)}`,
      ),
    )
  })

  it('/dm opens an existing DM while its encryption is unknown', async () => {
    const existingRoom = '!existing-dm:hs'
    const createDm = vi.fn(() =>
      HttpResponse.json({ data: { room_id: '!new-dm:hs' } }),
    )
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: OWN_USER,
              room_id: existingRoom,
              is_direct: true,
              last_activity_ts: 100,
              notification_count: 0,
              highlight_count: 0,
            },
          ],
        }),
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(existingRoom)}/members`,
        () =>
          HttpResponse.json({
            data: [
              { user_id: OWN_USER, membership: 'join' },
              { user_id: '@bob:hs', membership: 'join' },
            ],
          }),
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(existingRoom)}/metadata`,
        () =>
          HttpResponse.json({
            data: {
              encryption: { status: 'unknown', absence_confirmed_at: null },
            },
          }),
      ),
      http.post(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/dm`, createDm),
    )
    const { findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = await findByLabelText('Message')
    fireEvent.input(textarea, { target: { value: '/dm bob' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() =>
      expect(window.location.pathname).toBe(
        `/${ACCOUNT}/rooms/${encodeURIComponent(existingRoom)}`,
      ),
    )
    expect(createDm).not.toHaveBeenCalled()
  })

  it('/dm falls back to the room server when room metadata is missing', async () => {
    const roomWithServer = '!unknown:bostoncoop.net'
    let dmBody: unknown = null
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [] }),
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/dm`,
        async ({ request }) => {
          dmBody = await request.json()
          return HttpResponse.json({ data: { room_id: '!dm:bostoncoop.net' } })
        },
      ),
    )
    const { findByLabelText } = renderRoom(
      [],
      `/${ACCOUNT}/rooms/${encodeURIComponent(roomWithServer)}`,
    )
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/dm bob' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() =>
      expect(dmBody).toEqual({ user_id: '@bob:bostoncoop.net' }),
    )
  })

  it('/dm repairs a full Matrix username missing @', async () => {
    const createdRoom = '!dm:hs'
    let dmBody: unknown = null
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [] }),
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/dm`,
        async ({ request }) => {
          dmBody = await request.json()
          return HttpResponse.json({ data: { room_id: createdRoom } })
        },
      ),
    )
    const { findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/dm Bob:Example.ORG' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(dmBody).toEqual({ user_id: '@bob:Example.ORG' }))
  })

  it('/join repairs a bare alias using the account homeserver', async () => {
    let joinBody: unknown = null
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`,
        async ({ request }) => {
          joinBody = await request.json()
          return HttpResponse.json({ data: { room_id: '!ops:hs' } })
        },
      ),
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    const { findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/join ops' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() =>
      expect(joinBody).toEqual({
        room_id_or_alias: '#ops:hs',
        server_names: [],
      }),
    )
  })

  it('/join leaves the command recoverable when the server rejects it', async () => {
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`, () =>
        HttpResponse.json(
          {
            error: {
              code: 'forbidden',
              message: 'not invited',
            },
          },
          { status: 403 },
        ),
      ),
    )
    const { findByLabelText, findByText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/join #private:hs' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(await findByText('not invited')).toBeTruthy()
    expect(textarea.value).toBe('/join #private:hs')
    expect(window.location.pathname).toBe(
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
    )
  })

  it('/join explains ambiguous room-entry timeouts', async () => {
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`, () =>
        HttpResponse.json(
          {
            error: {
              code: 'bad_gateway',
              message: 'join timed out after 30s',
            },
          },
          { status: 502 },
        ),
      ),
    )
    const { findByLabelText, findByText, queryByRole } = renderRoom([
      event('$root', 100),
    ])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/join #matrix:matrix.org' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(
      await findByText(
        /The room may still appear after sync catches up; for large federated rooms/,
      ),
    ).toBeTruthy()
    expect(queryByRole('status')).toBeNull()
    expect(textarea.value).toBe('/join #matrix:matrix.org')
  })

  it('/knock posts the M19c mutation with a reason and stays in place', async () => {
    let knockBody: unknown = null
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/knock`,
        async ({ request }) => {
          knockBody = await request.json()
          return HttpResponse.json({ data: { room_id: '!private:hs' } })
        },
      ),
      http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    const { findByLabelText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText('Message')) as HTMLTextAreaElement

    fireEvent.input(textarea, {
      target: { value: '/knock #private:hs please let me in' },
    })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() =>
      expect(knockBody).toEqual({
        room_id_or_alias: '#private:hs',
        reason: 'please let me in',
        server_names: [],
      }),
    )
    await waitFor(() => expect(textarea.value).toBe(''))
    expect(window.location.pathname).toBe(
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
    )
  })

  it('/leave posts the M19b mutation, refreshes rooms, and leaves the room route', async () => {
    let leaveRequests = 0
    let roomRequests = 0
    server.use(
      http.get(`${TEST_BASE_URL}/v1/rooms`, () => {
        roomRequests += 1
        return HttpResponse.json({
          data: [
            {
              account_id: ACCOUNT,
              account_user_id: OWN_USER,
              room_id: ROOM,
              name: 'Ops',
              canonical_alias: null,
              topic: null,
              last_activity_ts: 0,
            },
          ],
        })
      }),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/leave`,
        () => {
          leaveRequests += 1
          return HttpResponse.json({ data: {} })
        },
      ),
    )
    const { services, findByLabelText } = renderRoom([event('$root', 100)])
    await waitFor(() => expect(roomRequests).toBeGreaterThan(0))
    const mountedRequests = roomRequests
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/leave' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(leaveRequests).toBe(1))
    await waitFor(() => expect(roomRequests).toBeGreaterThan(mountedRequests))
    await waitFor(() => expect(services.rooms.rooms.value).toEqual([]))
    await waitFor(() => expect(window.location.pathname).toBe('/'))
  })

  // ADR 0121 step 4: a 504 is not a failure, so the command is spent instead
  // of left in the composer to be sent again, and the composer says why.
  it('/leave that axon timed out on reports pending and is not sent again', async () => {
    let leaveRequests = 0
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/leave`,
        () => {
          leaveRequests += 1
          return HttpResponse.json(
            {
              error: {
                code: 'gateway_timeout',
                message: 'leave timed out after 30s',
              },
            },
            { status: 504 },
          )
        },
      ),
    )
    const { findByLabelText, findByText, queryByText } = renderRoom([
      event('$root', 100),
    ])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/leave' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(await findByText(LEAVE_PENDING_MESSAGE)).toBeTruthy()
    expect(leaveRequests).toBe(1)
    expect(textarea.value).toBe('')
    expect(queryByText('leave timed out after 30s')).toBeNull()
    expect(window.location.pathname).toBe(
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
    )

    fireEvent.input(textarea, { target: { value: '/leave' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() => expect(textarea.value).toBe(''))
    expect(leaveRequests).toBe(1)
  })

  it('/leave asks for confirmation when this account is the only joined member', async () => {
    let leaveRequests = 0
    // What the packaged apps make of it: a call the shell does not permit.
    const confirm = vi
      .spyOn(window, 'confirm')
      .mockImplementation(
        () => Promise.reject(new Error('not allowed')) as unknown as boolean,
      )
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
        () =>
          HttpResponse.json({
            data: [
              {
                user_id: OWN_USER,
                membership: 'join',
                display_name: 'Me',
              },
            ],
          }),
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/leave`,
        () => {
          leaveRequests += 1
          return HttpResponse.json({ data: {} })
        },
      ),
    )
    const { findByLabelText, findByRole, queryByRole } = renderRoom(
      [event('$root', 100)],
      undefined,
      RoomsIndexStub,
    )
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/leave' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    const dialog = await findByRole('dialog', { name: 'Leave Ops' })
    expect(within(dialog).getByText(/only joined member/)).toBeTruthy()
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
    await waitFor(() => expect(queryByRole('dialog')).toBeNull())
    expect(leaveRequests).toBe(0)
    expect(textarea.value).toBe('/leave')
    expect(window.location.pathname).toBe(
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
    )

    fireEvent.keyDown(textarea, { key: 'Enter' })
    fireEvent.click(
      within(await findByRole('dialog', { name: 'Leave Ops' })).getByRole(
        'button',
        { name: 'Leave room' },
      ),
    )
    await waitFor(() => expect(window.location.pathname).toBe('/'))
    expect(leaveRequests).toBe(1)
    expect(confirm).not.toHaveBeenCalled()
    confirm.mockRestore()
  })

  describe('/leave when another room is opened meanwhile', () => {
    const otherPath = `/${ACCOUNT}/rooms/${encodeURIComponent(OTHER_ROOM)}`
    const listed = (roomId: string, name: string) => ({
      account_id: ACCOUNT,
      account_user_id: OWN_USER,
      room_id: roomId,
      name,
      canonical_alias: null,
      topic: null,
      last_activity_ts: 0,
    })

    function gate() {
      let open = () => {}
      const promise = new Promise<void>((resolve) => {
        open = resolve
      })
      return { promise, open }
    }

    /** Type `/leave` in Ops, which this account is the only member of. */
    async function leaveOps(refusal: string | null = null) {
      const left: string[] = []
      const gates: {
        members: Promise<void> | null
        leave: Promise<void> | null
      } = { members: null, leave: null }
      let memberReads = 0
      server.use(
        http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
          HttpResponse.json({
            data: [listed(ROOM, 'Ops'), listed(OTHER_ROOM, 'axontest')],
          }),
        ),
        http.get(
          `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/timeline`,
          () => HttpResponse.json({ data: { events: [], next_cursor: null } }),
        ),
        http.get(
          `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
          async ({ params }) => {
            if (params.roomId === ROOM) {
              memberReads += 1
              await gates.members
            }
            return HttpResponse.json({
              data: [
                { user_id: OWN_USER, membership: 'join', display_name: 'Me' },
              ],
            })
          },
        ),
        http.post(
          `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/leave`,
          async ({ params }) => {
            left.push(String(params.roomId))
            await gates.leave
            return refusal === null
              ? HttpResponse.json({ data: {} })
              : HttpResponse.json(
                  { error: { code: 'upstream_error', message: refusal } },
                  { status: 502 },
                )
          },
        ),
      )
      const view = renderRoom([], undefined, RoomsIndexStub)
      const textarea = await view.findByLabelText('Message Ops')
      await waitFor(() => expect(memberReads).toBe(1))
      return {
        ...view,
        left,
        gates,
        memberReads: () => memberReads,
        send: () => {
          fireEvent.input(textarea, { target: { value: '/leave' } })
          fireEvent.keyDown(textarea, { key: 'Enter' })
        },
        openOther: async () => {
          act(() => {
            window.history.pushState(null, '', otherPath)
            window.dispatchEvent(new PopStateEvent('popstate'))
          })
          await view.findByLabelText('Message axontest')
        },
      }
    }

    /** Long enough for an answer just released to be acted on. */
    const settle = () => act(() => new Promise((done) => setTimeout(done, 50)))

    it('drops the question', async () => {
      const page = await leaveOps()
      page.send()
      await page.findByRole('dialog', { name: 'Leave Ops' })
      await page.openOther()
      expect(page.queryByRole('dialog')).toBeNull()
      await settle()
      expect(page.left).toEqual([])
      expect(window.location.pathname).toBe(otherPath)
    })

    it('does not ask once the member list answers', async () => {
      const page = await leaveOps()
      const members = gate()
      page.gates.members = members.promise
      page.send()
      await waitFor(() => expect(page.memberReads()).toBe(2))
      await page.openOther()
      members.open()
      await settle()
      expect(page.queryByRole('dialog')).toBeNull()
      expect(page.left).toEqual([])
    })

    it('stays in the other room when the leave finishes', async () => {
      const page = await leaveOps()
      const leave = gate()
      page.gates.leave = leave.promise
      page.send()
      const dialog = await page.findByRole('dialog', { name: 'Leave Ops' })
      fireEvent.click(
        within(dialog).getByRole('button', { name: 'Leave room' }),
      )
      await waitFor(() => expect(page.left).toEqual([ROOM]))
      await page.openOther()
      leave.open()
      await waitFor(() =>
        expect(page.services.rooms.rooms.value.map((r) => r.room_id)).toEqual([
          OTHER_ROOM,
        ]),
      )
      await settle()
      expect(window.location.pathname).toBe(otherPath)
    })

    it.each(['/leave', 'Room Information'])(
      'reports a %s that fails by then in the room list',
      async (from) => {
        const page = await leaveOps('homeserver said no')
        const leave = gate()
        page.gates.leave = leave.promise
        if (from === '/leave') {
          page.send()
        } else {
          fireEvent.click(
            await page.findByRole('button', { name: 'Open room information' }),
          )
          const panel = await page.findByLabelText('Room information')
          fireEvent.click(within(panel).getByRole('button', { name: 'Leave' }))
        }
        const dialog = await page.findByRole('dialog', { name: 'Leave Ops' })
        fireEvent.click(
          within(dialog).getByRole('button', { name: 'Leave room' }),
        )
        await waitFor(() => expect(page.left).toEqual([ROOM]))
        await page.openOther()
        leave.open()
        // `RoomList`, not mounted here, shows this in its banner.
        await waitFor(() =>
          expect(page.services.rooms.error.value).toBe(
            'Could not leave Ops: homeserver said no',
          ),
        )
        expect(window.location.pathname).toBe(otherPath)
      },
    )

    it('stays there after leaving from Room Information, too', async () => {
      const page = await leaveOps()
      const leave = gate()
      page.gates.leave = leave.promise
      fireEvent.click(
        await page.findByRole('button', { name: 'Open room information' }),
      )
      const panel = await page.findByLabelText('Room information')
      fireEvent.click(within(panel).getByRole('button', { name: 'Leave' }))
      const dialog = await page.findByRole('dialog', { name: 'Leave Ops' })
      fireEvent.click(
        within(dialog).getByRole('button', { name: 'Leave room' }),
      )
      await waitFor(() => expect(page.left).toEqual([ROOM]))
      await page.openOther()
      // The panel stays, for the new room, without the old room's question.
      expect(page.queryByRole('dialog', { name: /^Leave / })).toBeNull()
      leave.open()
      await settle()
      expect(window.location.pathname).toBe(otherPath)
    })
  })

  it('/leave sent twice during the member check leaves once', async () => {
    let memberReads = 0
    let leaveRequests = 0
    let answer = () => {}
    let held: Promise<void> | null = null
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
        async () => {
          memberReads += 1
          await held
          return HttpResponse.json({
            data: [
              { user_id: OWN_USER, membership: 'join', display_name: 'Me' },
              { user_id: '@bob:hs', membership: 'join', display_name: 'Bob' },
            ],
          })
        },
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/leave`,
        () => {
          leaveRequests += 1
          return HttpResponse.json({ data: {} })
        },
      ),
    )
    const { findByLabelText } = renderRoom(
      [event('$root', 100)],
      undefined,
      RoomsIndexStub,
    )
    const textarea = await findByLabelText('Message Ops')
    await waitFor(() => expect(memberReads).toBe(1))
    held = new Promise<void>((resolve) => {
      answer = resolve
    })
    fireEvent.input(textarea, { target: { value: '/leave' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() => expect(memberReads).toBe(2))
    fireEvent.keyDown(textarea, { key: 'Enter' })
    await waitFor(() => expect(memberReads).toBe(3))
    answer()
    await waitFor(() => expect(window.location.pathname).toBe('/'))
    expect(leaveRequests).toBe(1)
  })

  it('/leave skips the last-member confirmation when another user is joined', async () => {
    let leaveRequests = 0
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
        () =>
          HttpResponse.json({
            data: [
              {
                user_id: OWN_USER,
                membership: 'join',
                display_name: 'Me',
              },
              {
                user_id: '@bob:hs',
                membership: 'join',
                display_name: 'Bob',
              },
            ],
          }),
      ),
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/leave`,
        () => {
          leaveRequests += 1
          return HttpResponse.json({ data: {} })
        },
      ),
    )
    const { findByLabelText, queryByRole } = renderRoom(
      [event('$root', 100)],
      undefined,
      RoomsIndexStub,
    )
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/leave' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(leaveRequests).toBe(1))
    expect(queryByRole('dialog')).toBeNull()
    await waitFor(() => expect(window.location.pathname).toBe('/'))
  })

  it('/part is a /leave alias', async () => {
    let leaveRequests = 0
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/leave`,
        () => {
          leaveRequests += 1
          return HttpResponse.json({ data: {} })
        },
      ),
    )
    const { findByLabelText } = renderRoom(
      [event('$root', 100)],
      undefined,
      RoomsIndexStub,
    )
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/part' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    await waitFor(() => expect(leaveRequests).toBe(1))
    await waitFor(() => expect(window.location.pathname).toBe('/'))
  })

  it('/forget leaves the command in place when the server rejects it', async () => {
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/forget`,
        () =>
          HttpResponse.json(
            {
              error: {
                code: 'bad_request',
                message: "room isn't left or banned",
              },
            },
            { status: 400 },
          ),
      ),
    )
    const { findByLabelText, findByText } = renderRoom([event('$root', 100)])
    const textarea = (await findByLabelText(
      'Message Ops',
    )) as HTMLTextAreaElement

    fireEvent.input(textarea, { target: { value: '/forget' } })
    fireEvent.keyDown(textarea, { key: 'Enter' })

    expect(await findByText("room isn't left or banned")).toBeTruthy()
    expect(textarea.value).toBe('/forget')
    expect(window.location.pathname).toBe(
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`,
    )
  })
})

describe('staged Escape when focus has drifted (ADR 0078)', () => {
  it('cancels a reply banner even when the composer is not focused', async () => {
    const { findByLabelText, findAllByRole, findByText, queryByText } =
      renderRoom([event('$1', 100)])
    await findByLabelText('Message Ops')
    fireEvent.click((await findAllByRole('button', { name: 'Reply' }))[0])
    expect(await findByText('Replying to')).toBeTruthy()

    // Focus lives on <body> for a beat while the composer remounts; an Escape
    // there must still reach the banner rather than falling through.
    ;(document.activeElement as HTMLElement | null)?.blur()
    fireEvent.keyDown(document.body, { key: 'Escape' })

    await waitFor(() => expect(queryByText('Replying to')).toBeNull())
  })

  it('cancels the banner before closing the thread panel', async () => {
    const {
      findByLabelText,
      findAllByRole,
      findByText,
      queryByLabelText,
      queryByText,
    } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root`,
    )
    await findByLabelText('Thread')
    fireEvent.click((await findAllByRole('button', { name: 'Reply' }))[0])
    expect(await findByText('Replying to')).toBeTruthy()
    ;(document.activeElement as HTMLElement | null)?.blur()

    fireEvent.keyDown(document.body, { key: 'Escape' })
    await waitFor(() => expect(queryByText('Replying to')).toBeNull())
    // One Escape, one stage: the thread survives.
    expect(await findByLabelText('Thread')).toBeTruthy()

    fireEvent.keyDown(document.body, { key: 'Escape' })
    await waitFor(() => expect(queryByLabelText('Thread')).toBeNull())
  })
})

describe('sending media (M-W8.5, ADR 0065)', () => {
  const UPLOAD_ID = '22222222-2222-4222-8222-222222222222'
  const UPLOAD_PATH = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/media/uploads`
  const SEND_MEDIA_PATH = `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/send-media`

  function serveMediaSend(): { sendBody: () => Record<string, unknown> } {
    let sendBody: Record<string, unknown> = {}
    server.use(
      http.post(UPLOAD_PATH, () =>
        HttpResponse.json({ data: { upload_id: UPLOAD_ID } }),
      ),
      http.post(SEND_MEDIA_PATH, async ({ request }) => {
        sendBody = (await request.json()) as Record<string, unknown>
        return HttpResponse.json({ data: { event_id: '$img' } })
      }),
    )
    return { sendBody: () => sendBody }
  }

  const png = () => new File(['bytes'], 'cat.png', { type: 'image/png' })

  it('uploads a dropped file and sends it with the typed text as the caption', async () => {
    const seen = serveMediaSend()
    const { getByRole, getByLabelText, getByText, container } = renderRoom([
      event('$a', 100),
    ])
    await waitFor(() => getByText('body of $a'))

    const stream = container.querySelector('.room-stream')!
    fireEvent.drop(stream, {
      dataTransfer: { files: [png()], types: ['Files'] },
    })

    // Staged, not sent: the pause is what lets a caption be typed.
    await waitFor(() => getByText('cat.png'))
    expect(seen.sendBody()).toEqual({})

    const textarea = getByRole('textbox')
    fireEvent.input(textarea, { target: { value: 'look at this' } })
    fireEvent.submit(textarea.closest('form')!)

    await waitFor(() =>
      expect(seen.sendBody()).toEqual({
        upload_id: UPLOAD_ID,
        caption: 'look at this',
        reply_to: null,
        thread_root: null,
        txn_id: expect.any(String),
      }),
    )
    // The chip is gone once the send is under way.
    expect(getByLabelText('Attach a file')).toBeTruthy()
  })

  it('sends Markdown captions with formatting even without inline emoji', async () => {
    const seen = serveMediaSend()
    const { getByRole, getByText, container } = renderRoom([event('$a', 100)])
    await waitFor(() => getByText('body of $a'))
    fireEvent.drop(container.querySelector('.room-stream')!, {
      dataTransfer: { files: [png()], types: ['Files'] },
    })
    await waitFor(() => getByText('cat.png'))
    const textarea = getByRole('textbox')
    fireEvent.input(textarea, { target: { value: '**look** at this' } })
    fireEvent.submit(textarea.closest('form')!)
    await waitFor(() =>
      expect(seen.sendBody()).toEqual({
        upload_id: UPLOAD_ID,
        caption: '**look** at this',
        reply_to: null,
        thread_root: null,
        format: 'org.matrix.custom.html',
        formatted_body: '<p><strong>look</strong> at this</p>',
        txn_id: expect.any(String),
      }),
    )
  })

  it('sends a staged file bare, with no caption, on an empty composer', async () => {
    const seen = serveMediaSend()
    const { getByRole, getByText, container } = renderRoom([event('$a', 100)])
    await waitFor(() => getByText('body of $a'))

    const stream = container.querySelector('.room-stream')!
    fireEvent.drop(stream, {
      dataTransfer: { files: [png()], types: ['Files'] },
    })
    await waitFor(() => getByText('cat.png'))

    fireEvent.submit(getByRole('textbox').closest('form')!)

    await waitFor(() =>
      expect(seen.sendBody()).toMatchObject({
        upload_id: UPLOAD_ID,
        caption: null,
      }),
    )
  })

  it('keeps a staged file for the room you staged it in (issue #89)', async () => {
    // The composer's text draft has always survived a room switch (ADR 0048);
    // the file did not, and it is the half that cannot be retyped.
    const { getByText, queryByText, container } = renderRoom([event('$a', 100)])
    await waitFor(() => getByText('body of $a'))
    fireEvent.drop(container.querySelector('.room-stream')!, {
      dataTransfer: { files: [png()], types: ['Files'] },
    })
    await waitFor(() => getByText('cat.png'))

    const go = (roomId: string) => {
      window.history.pushState(
        null,
        '',
        `/${ACCOUNT}/rooms/${encodeURIComponent(roomId)}`,
      )
      window.dispatchEvent(new PopStateEvent('popstate'))
    }

    go('!other:hs')

    // Not in the other room: `scope` is what keeps a send from picking up a
    // file staged somewhere else, and it is resolved during render, so there is
    // no frame in which this room could submit it.
    await waitFor(() => expect(queryByText('cat.png')).toBeNull())

    go(ROOM)

    expect(await waitFor(() => getByText('cat.png'))).toBeTruthy()
  })

  it('keeps a staged file across the mobile back-to-list route', async () => {
    // How a phone changes rooms: there is no sidebar to click, so the trip is
    // room -> `/` -> room, and `/` unmounts RoomPage entirely. Retention that
    // lives inside the component dies here while surviving the desktop
    // room-to-room switch — which is exactly how this reached a device.
    // A default route that is *not* RoomPage, so `/` unmounts it as the shell
    // does (`app.tsx` routes `/` to RoomsIndex).
    const { getByText, queryByText, container } = renderRoom(
      [event('$a', 100)],
      undefined,
      () => <p>room list</p>,
    )
    await waitFor(() => getByText('body of $a'))
    fireEvent.drop(container.querySelector('.room-stream')!, {
      dataTransfer: { files: [png()], types: ['Files'] },
    })
    await waitFor(() => getByText('cat.png'))

    const go = (path: string) => {
      window.history.pushState(null, '', path)
      window.dispatchEvent(new PopStateEvent('popstate'))
    }

    go('/')
    await waitFor(() => getByText('room list'))
    await waitFor(() => expect(queryByText('cat.png')).toBeNull())
    go(`/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}`)

    expect(await waitFor(() => getByText('cat.png'))).toBeTruthy()
  })
})

describe('thread linked-event notice', () => {
  // The thread timeline route ignores `at_ts` (#1146): it serves the newest
  // page, so an older reply missing from it proves nothing. Neither the panel
  // nor the room stream (which never renders thread replies) may accuse it.
  it('does not accuse a linked reply that is older than the thread page', async () => {
    server.use(
      http.get(EVENTS_PATH, ({ params }) =>
        HttpResponse.json({
          data:
            params.eventId === '$reply'
              ? event('$reply', 200, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                })
              : event(params.eventId as string, 100),
        }),
      ),
    )
    const { findByLabelText, queryByRole } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root&event=%24reply`,
    )
    await findByLabelText('Thread')
    await new Promise((resolve) => setTimeout(resolve, 80))
    expect(queryByRole('alert')).toBeNull()
  })

  it('explains a linked reply hidden because deleted messages are hidden', async () => {
    const deletedReply = event('$gone-reply', 200, {
      relates_to: { rel_type: 'm.thread', event_id: '$root' },
      redacted: true,
    })
    server.use(
      http.get(EVENTS_PATH, ({ params }) =>
        HttpResponse.json({
          data:
            params.eventId === '$gone-reply'
              ? deletedReply
              : event(params.eventId as string, 100),
        }),
      ),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/threads/:rootId/timeline`,
        () =>
          HttpResponse.json({
            data: { events: [deletedReply], next_cursor: null },
          }),
      ),
    )
    const { findByLabelText, services } = renderRoom(
      [event('$root', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root&event=%24gone-reply`,
    )
    services.settings.hideRedactedEvents.value = true
    const panel = await findByLabelText('Thread')
    const alert = await within(panel).findByRole('alert')
    expect(alert.textContent).toContain('The linked message was deleted')

    fireEvent.click(within(alert).getByRole('button', { name: 'Dismiss' }))
    await waitFor(() => expect(within(panel).queryByRole('alert')).toBeNull())
  })

  it('explains a thread link whose root Axon does not have', async () => {
    server.use(
      http.get(EVENTS_PATH, ({ params }) =>
        params.eventId === '$ghost'
          ? new HttpResponse(null, { status: 404 })
          : HttpResponse.json({ data: event(params.eventId as string, 0) }),
      ),
    )
    const { findByLabelText } = renderRoom(
      [event('$other', 100)],
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24ghost`,
    )
    const panel = await findByLabelText('Thread')
    expect((await within(panel).findByRole('alert')).textContent).toContain(
      "This thread's first message isn't available",
    )
  })
})
