/**
 * Polls on the page itself (ADR 0155): which ends the room shows, and that the
 * ones it does not show cannot hold its unread count up.
 */
import { cleanup, render, waitFor } from '@testing-library/preact'
import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import { LocationProvider, Route, Router } from 'preact-iso'
import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest'
import type { PollDto } from '../polls'
import { ServicesContext } from '../services'
import type { TimelineEvent } from '../stores/timeline'
import {
  closedPollDto,
  END_LIE,
  POLL_ACCOUNT,
  POLL_ROOM,
  pollDto,
  pollEnd,
  pollStart,
} from '../test/polls'
import { roomPageReadHandlers } from '../test/room-details'
import { TEST_BASE_URL, testServices } from '../test/services'
import { RoomPage } from './RoomPage'

const server = setupServer(...roomPageReadHandlers(TEST_BASE_URL))
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
let opened: ReturnType<typeof testServices> | null = null
afterEach(() => {
  cleanup()
  // A receipt still waiting to go out would reach the next test's handler.
  opened?.ephemeralSender.resetSession()
  server.resetHandlers()
  window.history.replaceState(null, '', '/')
})
afterAll(() => server.close())

function openRoom(
  events: TimelineEvent[],
  poll: PollDto | null = null,
  options: { thread?: string; pinned?: TimelineEvent[] } = {},
) {
  let pinReads = 0
  const reads: string[] = []
  const v1 = `${TEST_BASE_URL}/v1`
  const room = `${v1}/accounts/:accountId/rooms/:roomId`
  server.use(
    http.post(`${room}/read`, async ({ request }) => {
      reads.push(((await request.json()) as { event_id: string }).event_id)
      return HttpResponse.json({ data: {} })
    }),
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
            last_activity_ts: events[0].origin_ts,
            last_event_id: events[0].event_id,
            notification_count: 1,
            highlight_count: 0,
          },
        ],
      }),
    ),
    http.get(`${room}/timeline`, () =>
      HttpResponse.json({ data: { events, next_cursor: null } }),
    ),
    http.get(`${room}/threads`, () => HttpResponse.json({ data: [] })),
    http.get(`${room}/threads/:rootId/timeline`, () =>
      HttpResponse.json({ data: { events: [], next_cursor: null } }),
    ),
    http.get(`${v1}/accounts/:accountId/events/:eventId`, ({ params }) =>
      HttpResponse.json({
        data: events.find(({ event_id }) => event_id === params.eventId),
      }),
    ),
    http.get(`${room}/pinned`, () => {
      pinReads += 1
      return HttpResponse.json({ data: options.pinned ?? [] })
    }),
    http.get(`${room}/members`, () => HttpResponse.json({ data: [] })),
    http.get(`${v1}/accounts/:accountId/events/:eventId/poll`, () =>
      poll === null
        ? HttpResponse.json({ error: { code: 'not_found' } }, { status: 404 })
        : HttpResponse.json({ data: poll }),
    ),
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
      (options.thread === undefined
        ? ''
        : `?thread=${encodeURIComponent(options.thread)}`),
  )
  const services = testServices({ now: () => 5000 })
  opened = services
  const view = render(
    <ServicesContext.Provider value={services}>
      <LocationProvider>
        <Router>
          <Route path="/:accountId/rooms/:roomId" component={RoomPage} />
          <Route default component={RoomPage} />
        </Router>
      </LocationProvider>
    </ServicesContext.Provider>,
  )
  /** Deliver a frame on the open socket. */
  const frame = async (type: string, payload: unknown) => {
    if (services.sockets.length === 0) {
      services.live.start()
      await waitFor(() => expect(services.sockets.length).toBeGreaterThan(0))
      services.sockets[0].emitOpen()
    }
    services.sockets[0].emitMessage(
      JSON.stringify({ type, account_id: POLL_ACCOUNT, payload }),
    )
  }
  return { services, reads, frame, pinReads: () => pinReads, ...view }
}

const start = pollStart({ poll: pollDto() })
const rowIds = () =>
  [...document.querySelectorAll('.timeline [data-event-id]')].map((row) =>
    row.getAttribute('data-event-id'),
  )

describe('poll ends in the room', () => {
  it('shows the end that closed the poll', async () => {
    const { findByText } = openRoom([pollEnd({ poll: closedPollDto() }), start])
    await findByText(/Poll ended:/)
    expect(rowIds()).toContain('$end')
  })

  it.each([
    ['one that closed nothing', pollDto(), '$end'],
    // It belongs to a thread, and nothing else here is unread.
    ['one in a thread', closedPollDto({ thread_root: '$root' }), '$end'],
  ])('leaves out %s, and still marks the room read', async (_, poll, read) => {
    const { reads, findByText } = openRoom([pollEnd({ poll }), start])
    await findByText('Which color?')
    await waitFor(() => expect(reads).toContain(read))
    expect(rowIds()).not.toContain('$end')
    expect(document.body.textContent).not.toContain(END_LIE)
  })

  it('leaves it out in developer mode too', async () => {
    const { services, findByText } = openRoom([
      pollEnd({ poll: pollDto() }),
      start,
    ])
    services.settings.developerMode.value = true
    await findByText('Which color?')
    expect(rowIds()).not.toContain('$end')
  })

  it('shows a live end only after a read confirms it', async () => {
    const { frame, findByText } = openRoom([start], closedPollDto())
    await findByText('Which color?')
    await frame('timeline.event', pollEnd())
    await findByText(/Poll ended:/)
    expect(document.body.textContent).not.toContain(END_LIE)
  })
})

const settled = () => new Promise((resolve) => setTimeout(resolve, 50))
const change = { room_id: POLL_ROOM, event_id: '$poll' }

it('keeps the poll that starts an open thread current', async () => {
  const { frame } = openRoom([start], pollDto({ voter_count: 7 }), {
    thread: '$poll',
  })
  await waitFor(() =>
    expect(
      document.querySelector('.thread-panel .poll')?.textContent,
    ).toContain('7 people voted'),
  )
  // The frame carries no poll, and reading it again does not work just now.
  server.use(
    http.get(
      `${TEST_BASE_URL}/v1/accounts/:accountId/events/:eventId/poll`,
      () => new HttpResponse(null, { status: 503 }),
    ),
  )
  await frame('timeline.event', pollStart({ edited: true }))
  await settled()
  expect(document.querySelector('.thread-panel .poll')).not.toBeNull()
})

describe('pinned polls', () => {
  it('reads the pins again when the poll of a pinned end changes', async () => {
    const { frame, pinReads, findByText } = openRoom([start], pollDto(), {
      pinned: [pollEnd()],
    })
    await findByText('Which color?')
    await waitFor(() => expect(pinReads()).toBe(1))
    await settled()
    await frame('poll.changed', change)
    await waitFor(() => expect(pinReads()).toBe(2))
  })

  it('does not read them again for each vote in a pinned poll', async () => {
    const { frame, pinReads, findByText } = openRoom([start], pollDto(), {
      pinned: [start],
    })
    await findByText('Which color?')
    await waitFor(() => expect(pinReads()).toBe(1))
    await settled()
    await frame('poll.changed', change)
    await settled()
    expect(pinReads()).toBe(1)
  })
})
