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
import {
  afterAll,
  afterEach,
  beforeAll,
  describe,
  expect,
  it,
  vi,
} from 'vitest'
import type { PollDto } from '../polls'
import { ServicesContext } from '../services'
import type { MembersStore } from '../stores/members'
import { SENT_VOTE_MS } from '../stores/polls'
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
import { TEST_BASE_URL, testServices } from '../test/services'
import { EventBody } from './EventBody'
import { PinnedMessageList } from './PinnedMessages'
import { VOTING_SUPPORT_RETRY_MS } from './PollCard'

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  cleanup()
  vi.useRealTimers()
  server.resetHandlers()
})
afterAll(() => server.close())

async function show(
  event: TimelineEvent,
  canVote = true,
  { me = '@me:hs', level = 0 } = {},
) {
  const votes: string[][] = []
  const ends: string[] = []
  let levelReads = 0
  server.use(
    http.get(`${TEST_BASE_URL}/v1/capabilities`, () =>
      HttpResponse.json({ data: { polls: canVote } }),
    ),
    http.post(
      `${TEST_BASE_URL}/v1/accounts/:a/rooms/:r/polls/:e/votes`,
      async ({ request }) => {
        const body = (await request.json()) as { answer_ids: string[] }
        votes.push(body.answer_ids)
        return HttpResponse.json({ data: { event_id: '$vote' } })
      },
    ),
    http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
      HttpResponse.json({
        data: [
          {
            account_id: POLL_ACCOUNT,
            room_id: POLL_ROOM,
            account_user_id: me,
          },
        ],
      }),
    ),
    http.post(
      `${TEST_BASE_URL}/v1/accounts/:a/rooms/:r/polls/:e/end`,
      ({ params }) => {
        ends.push(params.e as string)
        return HttpResponse.json({ data: { event_id: '$end' } })
      },
    ),
    http.get(`${TEST_BASE_URL}/v1/accounts/:a/rooms/:r/power_levels`, () => {
      levelReads += 1
      return HttpResponse.json({ data: { own_level: level, redact: 50 } })
    }),
    http.get(`${TEST_BASE_URL}/v1/accounts/:a/events/:e/poll`, () =>
      HttpResponse.json({
        data: pollDto({
          answers: [
            { id: 'red', text: 'Red', count: 3, voters: ['@bob:hs', '@cy:hs'] },
            { id: 'blue', text: 'Blue', count: 0, voters: [] },
          ],
        }),
      }),
    ),
  )
  const services = testServices({ token: 't' })
  await services.rooms.refresh()
  services.capabilities.refresh()
  await waitFor(() => expect(services.capabilities.polls.value).toBe(canVote))
  const view = (shown: TimelineEvent) => (
    <ServicesContext.Provider value={services}>
      <EventBody
        event={shown}
        resolveName={(id) => (id === '@bob:hs' ? 'Bob' : id)}
      />
    </ServicesContext.Provider>
  )
  const { rerender } = render(view(event))
  return {
    votes,
    ends,
    levelReads: () => levelReads,
    services,
    update: (next: TimelineEvent) => rerender(view(next)),
  }
}

const card = (poll: Partial<PollDto> = {}) => pollStart({ poll: pollDto(poll) })
const answer = (name: RegExp) => screen.getByRole('button', { name })
const pressed = (name: RegExp) => answer(name).getAttribute('aria-pressed')

describe('PollCard', () => {
  it('votes on the press when one answer is allowed, and shows it at once', async () => {
    const { votes } = await show(card())
    expect(screen.getByText('Which color?')).toBeTruthy()
    expect(answer(/Red/).textContent).toContain('1 vote')
    fireEvent.click(answer(/Blue/))
    await waitFor(() => expect(pressed(/Blue/)).toBe('true'))
    // The count is the server's to change.
    expect(answer(/Blue/).textContent).toContain('0 votes')
    await waitFor(() => expect(votes).toEqual([['blue']]))
  })

  it('changes a vote and withdraws it', async () => {
    const { votes } = await show(card({ my_answers: ['red'] }))
    expect(pressed(/Red/)).toBe('true')
    fireEvent.click(answer(/Red/))
    fireEvent.click(answer(/Remove vote/))
    await waitFor(() => expect(votes).toEqual([[]]))
    await waitFor(() => expect(pressed(/Red/)).toBe('false'))
  })

  it('collects several answers, up to the limit, before it votes', async () => {
    const { votes } = await show(card({ max_selections: 2 }))
    expect(screen.getByText('Choose up to 2 answers.')).toBeTruthy()
    fireEvent.click(answer(/Red/))
    fireEvent.click(answer(/Green/))
    fireEvent.click(answer(/Blue/))
    expect(pressed(/Blue/)).toBe('false')
    expect(votes).toEqual([])
    fireEvent.click(screen.getByRole('button', { name: 'Vote' }))
    await waitFor(() => expect(votes).toEqual([['red', 'green']]))
  })

  it('hides an undisclosed poll’s counts and says votes are not anonymous', async () => {
    const answers = [
      { id: 'red', text: 'Red' },
      { id: 'blue', text: 'Blue' },
    ]
    await show(card({ kind: 'undisclosed', answers }))
    expect(screen.getByText(/not anonymous/)).toBeTruthy()
    expect(answer(/Red/).textContent).not.toMatch(/vote/)
    expect(screen.queryByText('Show who voted')).toBeNull()
  })

  it('shows a closed poll without voting controls', async () => {
    await show(pollStart({ poll: closedPollDto({ my_answers: ['red'] }) }))
    expect(screen.queryByRole('button', { name: /Red/ })).toBeNull()
    expect(screen.queryByText('Remove vote')).toBeNull()
    expect(screen.getByText('Your vote')).toBeTruthy()
    expect(screen.getByText('Most votes')).toBeTruthy()
    expect(screen.getByText(/Poll ended/)).toBeTruthy()
  })

  it('offers no voting on a server that cannot send votes', async () => {
    await show(card(), false)
    expect(screen.getByText('Red')).toBeTruthy()
    expect(screen.queryByRole('button', { name: /Red/ })).toBeNull()
    expect(screen.getByText(/can’t vote here yet/)).toBeTruthy()
  })

  it.each([
    ['the server supports voting', card(), true],
    ['the poll has ended', pollStart({ poll: closedPollDto() }), false],
  ])('does not say that voting is missing when %s', async (_, event, votes) => {
    await show(event, votes)
    expect(screen.queryByText(/can’t vote here yet/)).toBeNull()
  })

  it('says that results may be incomplete', async () => {
    await show(card({ undecryptable_count: 2 }))
    expect(screen.getByText(/Results may be incomplete/)).toBeTruthy()
  })

  it('goes back to the server’s vote when one fails, and offers a retry', async () => {
    await show(card({ my_answers: ['red'] }))
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/:a/rooms/:r/polls/:e/votes`, () =>
        HttpResponse.json(
          { error: { code: 'x', message: 'homeserver said no' } },
          { status: 502 },
        ),
      ),
    )
    fireEvent.click(answer(/Blue/))
    const alert = await screen.findByRole('alert')
    expect(alert.textContent).toContain('homeserver said no')
    expect(within(alert).getByText('Retry vote')).toBeTruthy()
    expect(pressed(/Red/)).toBe('true')
    fireEvent.click(within(alert).getByText('Dismiss'))
    expect(screen.queryByRole('alert')).toBeNull()
  })

  it('says that a removal failed even if the vote has not synced yet', async () => {
    await show(card())
    fireEvent.click(answer(/Red/))
    await waitFor(() => expect(pressed(/Red/)).toBe('true'))
    await waitFor(() => expect(screen.queryByText(/Sending/)).toBeNull())
    server.use(
      http.post(`${TEST_BASE_URL}/v1/accounts/:a/rooms/:r/polls/:e/votes`, () =>
        HttpResponse.json(
          { error: { code: 'x', message: 'homeserver said no' } },
          { status: 502 },
        ),
      ),
    )
    // The server still shows no vote, which is also what was asked for.
    fireEvent.click(answer(/Remove vote/))
    expect((await screen.findByRole('alert')).textContent).toContain(
      'homeserver said no',
    )
  })

  it('asks again whether the server takes votes until it answers', async () => {
    vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] })
    let asked = 0
    server.use(
      http.get(`${TEST_BASE_URL}/v1/capabilities`, () => {
        asked += 1
        return asked < 3
          ? new HttpResponse(null, { status: 502 })
          : HttpResponse.json({ data: { polls: true } })
      }),
    )
    /** Real time for a request. Testing Library's own waits need intervals. */
    const settle = () => new Promise((resolve) => setTimeout(resolve, 30))
    render(
      <ServicesContext.Provider value={testServices({ token: 't' })}>
        <EventBody event={card()} />
      </ServicesContext.Provider>,
    )
    const red = () => screen.queryByRole('button', { name: /Red/ })
    await settle()
    expect(red()).toBeNull()
    for (let i = 0; i < 20 && red() === null; i += 1) {
      vi.advanceTimersByTime(VOTING_SUPPORT_RETRY_MS)
      await settle()
    }
    expect(red()).toBeTruthy()
    vi.advanceTimersByTime(VOTING_SUPPORT_RETRY_MS * 3)
    await settle()
    expect(asked).toBe(3)
  })

  it('lists who voted on request, and says when the list is cut short', async () => {
    await show(card({ voter_count: 3 }))
    fireEvent.click(screen.getByRole('button', { name: 'Show who voted' }))
    expect(await screen.findByText('Bob, @cy:hs, and 1 more')).toBeTruthy()
  })

  it('shows a start’s text until its poll is read', async () => {
    const { update } = await show(pollStart())
    expect(screen.getByText(/1\. Red/)).toBeTruthy()
    update(card())
    expect(answer(/Red/)).toBeTruthy()
  })
})

it('shows a deleted poll as deleted', async () => {
  await show(pollStart({ redacted: true, body: null, content: null }))
  expect(screen.getByText('message deleted')).toBeTruthy()
})

describe('ending a poll', () => {
  const endButton = () => screen.queryByRole('button', { name: 'End poll' })

  it('asks its creator first, then ends it', async () => {
    const { ends, levelReads } = await show(card(), true, { me: '@alice:hs' })
    fireEvent.click(endButton()!)
    // Not on a button: an Enter still held down would press it.
    expect(document.activeElement).toBe(
      screen.getByRole('group', { name: 'End this poll?' }),
    )
    expect(ends).toEqual([])
    fireEvent.click(answer(/Keep open/))
    expect(document.activeElement).toBe(endButton())
    fireEvent.click(endButton()!)
    fireEvent.click(answer(/End for everyone/))
    expect(await screen.findByText('Ending the poll…')).toBeTruthy()
    await waitFor(() => expect(ends).toEqual(['$poll']))
    expect(endButton()).toBeNull()
    expect(levelReads()).toBe(0)
  })

  it('leaves the focus alone when an end that was sent did not count', async () => {
    const { services } = await show(card(), true, { me: '@alice:hs' })
    fireEvent.click(endButton()!)
    fireEvent.click(answer(/Keep open/))
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
    fireEvent.click(endButton()!)
    fireEvent.click(answer(/End for everyone/))
    await vi.waitFor(() =>
      expect([...services.polls.endings.value.values()]).toMatchObject([
        { phase: 'sent' },
      ]),
    )
    answer(/Red/).focus()
    await vi.advanceTimersByTimeAsync(SENT_VOTE_MS)
    await vi.waitFor(() => expect(endButton()).not.toBeNull())
    expect(document.activeElement).toBe(answer(/Red/))
  })

  it('is offered to someone who can redact other people’s messages', async () => {
    await show(card(), true, { level: 50 })
    await waitFor(() => expect(endButton()).not.toBeNull())
  })

  it('is not offered to anyone else', async () => {
    const { services, levelReads } = await show(card(), true, { level: 49 })
    await waitFor(() =>
      expect(
        services.redactPower.mayRedactOthers(POLL_ACCOUNT, POLL_ROOM),
      ).toBe(false),
    )
    expect(levelReads()).toBe(1)
    expect(endButton()).toBeNull()
  })

  it('is not offered once the poll closed, or by a server without polls', async () => {
    await show(pollStart({ poll: closedPollDto() }), true, { me: '@alice:hs' })
    expect(endButton()).toBeNull()
    cleanup()
    await show(card(), false, { me: '@alice:hs' })
    expect(endButton()).toBeNull()
  })

  it('says why it failed, and tries again', async () => {
    const { ends } = await show(card(), true, { me: '@alice:hs' })
    server.use(
      http.post(
        `${TEST_BASE_URL}/v1/accounts/:a/rooms/:r/polls/:e/end`,
        () =>
          HttpResponse.json(
            { error: { code: 'forbidden', message: 'not allowed' } },
            { status: 403 },
          ),
        { once: true },
      ),
    )
    fireEvent.click(endButton()!)
    answer(/End for everyone/).focus()
    fireEvent.click(answer(/End for everyone/))
    expect(await screen.findByText(/was not sent: not allowed/)).toBeTruthy()
    answer(/Try again/).focus()
    fireEvent.click(answer(/Try again/))
    await waitFor(() => expect(ends).toEqual(['$poll']))
  })

  it('takes the focus when the pressed button goes', async () => {
    const { update } = await show(card(), true, { me: '@alice:hs' })
    const poll = screen.getByRole('region', { name: 'Which color?' })
    fireEvent.click(endButton()!)
    answer(/End for everyone/).focus()
    fireEvent.click(answer(/End for everyone/))
    await screen.findByText('Ending the poll…')
    expect(document.activeElement).toBe(poll)
    update(pollStart({ poll: closedPollDto() }))
    await screen.findByText(/Poll ended/)
    expect(document.activeElement).toBe(poll)
  })

  it('leaves the focus where the user has put it since', async () => {
    await show(card(), true, { me: '@alice:hs' })
    fireEvent.click(endButton()!)
    const end = answer(/End for everyone/)
    answer(/Red/).focus()
    fireEvent.click(end)
    await screen.findByText('Ending the poll…')
    expect(document.activeElement).toBe(answer(/Red/))
  })
})

describe('the closing row', () => {
  it('is worded from the poll', async () => {
    await show(pollEnd({ poll: closedPollDto() }))
    const text = document.body.textContent
    expect(text).toContain('Poll ended: Which color?')
    expect(text).toContain('Most votes: Red (1 vote)')
    expect(text).not.toContain(END_LIE)
  })

  it('names no winner when some votes could not be read', async () => {
    await show(pollEnd({ poll: closedPollDto({ undecryptable_count: 1 }) }))
    expect(screen.queryByText(/Most votes/)).toBeNull()
    expect(screen.getByText(/Results may be incomplete/)).toBeTruthy()
  })

  it('shows none of an unconfirmed end’s own text', async () => {
    await show(pollEnd({ body: END_LIE }))
    expect(document.body.textContent).toContain('poll end (not confirmed)')
    expect(document.body.textContent).not.toContain(END_LIE)
  })

  it('shows none of a pinned end’s own text', () => {
    render(
      <PinnedMessageList
        events={[pollEnd()]}
        members={{ displayName: (id: string) => id } as unknown as MembersStore}
      />,
    )
    expect(document.body.textContent).toContain('Poll end (not confirmed)')
    expect(document.body.textContent).not.toContain(END_LIE)
  })
})
