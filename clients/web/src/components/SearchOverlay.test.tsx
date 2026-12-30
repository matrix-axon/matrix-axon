import {
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/preact'
import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import {
  vi,
  afterAll,
  afterEach,
  beforeAll,
  describe,
  expect,
  it,
} from 'vitest'
import { App } from '../app'
import type { components } from '../api/schema'
import { TEST_BASE_URL, UNKNOWN_BACKUP, testServices } from '../test/services'
import { fakeBackButton } from '../test/back-button'

const ACCOUNT = '6b53f7f0-0000-4000-8000-000000000001'
const ROOM = '!ops:hs'

function account(): components['schemas']['AccountDto'] {
  return {
    account_id: ACCOUNT,
    user_id: '@alice:hs',
    homeserver_url: 'https://hs',
    state: 'active',
    sync_state: 'ready',
    backup: UNKNOWN_BACKUP,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
}

function room(): components['schemas']['RoomDto'] {
  return {
    account_id: ACCOUNT,
    account_user_id: '@alice:hs',
    room_id: ROOM,
    name: 'Ops Team',
    last_activity_ts: 1000,
    highlight_count: 0,
    notification_count: 0,
    is_direct: false,
  }
}

function hit(id: string, body: string) {
  return {
    score: 1,
    event: {
      account_id: ACCOUNT,
      event_id: id,
      room_id: ROOM,
      sender: '@bob:hs',
      origin_ts: 1_700_000_000_000,
      arrival_order: 1_700_000_000_000,
      type: 'm.room.message',
      body,
      redacted: false,
      edited: false,
      edit_count: 0,
    },
  }
}

const server = setupServer(
  http.get(`${TEST_BASE_URL}/v1/accounts`, () =>
    HttpResponse.json({ data: [account()] }),
  ),
  http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
    HttpResponse.json({ data: [room()] }),
  ),
  http.get(`${TEST_BASE_URL}/v1/invites`, () =>
    HttpResponse.json({ data: [] }),
  ),
  http.get(`${TEST_BASE_URL}/v1/accounts/:accountId/verify`, () =>
    HttpResponse.json({ data: [] }),
  ),
  http.get(`${TEST_BASE_URL}/v1/status`, () =>
    HttpResponse.json({
      data: { backfill: { paused: false, free_bytes: 0, accounts: [] } },
    }),
  ),
)
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  cleanup()
  server.resetHandlers()
  history.replaceState(null, '', '/')
})
afterAll(() => server.close())

function searchHandler(
  pages: Record<
    string,
    { results: unknown[]; total: number; next_cursor: string | null }
  >,
  seen?: URLSearchParams[],
) {
  return http.get(`${TEST_BASE_URL}/v1/search`, ({ request }) => {
    const params = new URL(request.url).searchParams
    seen?.push(params)
    return HttpResponse.json({ data: pages[params.get('cursor') ?? ''] })
  })
}

describe('SearchOverlay', () => {
  it('restarts at page one in the requested server order and restores that sort on reopen', async () => {
    const seen: URLSearchParams[] = []
    server.use(
      http.get(`${TEST_BASE_URL}/v1/search`, ({ request }) => {
        const params = new URL(request.url).searchParams
        seen.push(params)
        const sort = params.get('sort') ?? 'relevance'
        const cursor = params.get('cursor')
        return HttpResponse.json({
          data: {
            results: [
              hit(
                cursor ? `$${sort}-page-two` : `$${sort}-first`,
                `${sort} match`,
              ),
            ],
            total: 200,
            next_cursor: cursor ? null : `${sort}-cursor`,
          },
        })
      }),
    )
    history.replaceState(null, '', '/?search=all:true+needle')
    const { getByRole, getAllByRole, queryByRole } = render(
      <App services={testServices()} />,
    )
    await waitFor(() =>
      expect(getAllByRole('link', { name: /relevance match/ })).toHaveLength(1),
    )
    fireEvent.click(getByRole('button', { name: 'Load more results' }))
    await waitFor(() =>
      expect(getAllByRole('link', { name: /relevance match/ })).toHaveLength(2),
    )
    {
      const select = getByRole('combobox', {
        name: 'sort',
      }) as HTMLSelectElement
      select.value = 'newest'
      fireEvent(select, new Event('change', { bubbles: true }))
    }
    await waitFor(() =>
      expect(seen.at(-1)!.get('sort'), window.location.href).toBe('newest'),
    )
    await waitFor(() => {
      expect(getAllByRole('link', { name: /newest match/ })).toHaveLength(1)
    })
    expect(seen.at(-1)!.get('sort')).toBe('newest')
    expect(seen.at(-1)!.has('cursor')).toBe(false)
    expect(getByRole('dialog').textContent).not.toContain(
      'sorted among loaded results',
    )
    fireEvent.click(getByRole('button', { name: 'Load more results' }))
    await waitFor(() =>
      expect(seen.at(-1)!.get('cursor')).toBe('newest-cursor'),
    )
    expect(seen.at(-1)!.get('sort')).toBe('newest')
    fireEvent.keyDown(document, { key: 'Escape' })
    await waitFor(() => expect(queryByRole('dialog')).toBeNull())
    const requests = seen.length
    fireEvent.click(getByRole('button', { name: 'Search messages' }))
    await waitFor(() =>
      expect(
        (getByRole('combobox', { name: 'sort' }) as HTMLSelectElement).value,
      ).toBe('newest'),
    )
    expect(seen).toHaveLength(requests)
    {
      const select = getByRole('combobox', {
        name: 'sort',
      }) as HTMLSelectElement
      select.value = 'oldest'
      fireEvent(select, new Event('change', { bubbles: true }))
    }
    await waitFor(() =>
      expect(getAllByRole('link', { name: /oldest match/ })).toHaveLength(1),
    )
    expect(seen.at(-1)!.get('sort')).toBe('oldest')
    expect(seen.at(-1)!.has('cursor')).toBe(false)
    {
      const select = getByRole('combobox', {
        name: 'sort',
      }) as HTMLSelectElement
      select.value = 'relevance'
      fireEvent(select, new Event('change', { bubbles: true }))
    }
    await waitFor(() =>
      expect(getAllByRole('link', { name: /relevance match/ })).toHaveLength(1),
    )
    expect(seen.at(-1)!.get('sort')).toBe('relevance')
    expect(seen.at(-1)!.has('cursor')).toBe(false)
  })

  it('opens from ?search= with the hint, and Escape strips the param', async () => {
    history.replaceState(null, '', '/?search=')
    const { getByRole, queryByRole } = render(<App services={testServices()} />)
    const dialog = getByRole('dialog', { name: 'Search messages' })
    expect(dialog.textContent).toContain('Type to search')

    fireEvent.keyDown(document, { key: 'Escape' })
    await waitFor(() => {
      expect(queryByRole('dialog', { name: 'Search messages' })).toBeNull()
    })
    expect(window.location.search).toBe('')
  })

  it('leaves by history on Android’s Back, so a second Back cannot reopen it (#1590)', async () => {
    const back = fakeBackButton()
    history.replaceState(null, '', '/')
    const { queryByRole } = render(<App services={testServices()} />)
    fireEvent.keyDown(document, { key: '/' })
    await waitFor(() => expect(back.listening()).toBe(true))
    const historyBack = vi.spyOn(history, 'back')

    back.press({ canGoBack: true })

    expect(historyBack).toHaveBeenCalledTimes(1)
    await waitFor(() => expect(queryByRole('dialog')).toBeNull())
    expect(window.location.search).toBe('')
    historyBack.mockRestore()
  })

  it('closes a search opened by a link, which has no history, on Back', async () => {
    const back = fakeBackButton()
    history.replaceState(null, '', '/?search=')
    const { queryByRole } = render(<App services={testServices()} />)
    await waitFor(() => expect(back.listening()).toBe(true))
    const length = history.length

    back.press({ canGoBack: false })

    await waitFor(() => expect(queryByRole('dialog')).toBeNull())
    expect(history.length).toBe(length)
  })

  it('opens with / and the topbar button', async () => {
    const { getByRole, queryByRole } = render(<App services={testServices()} />)
    expect(queryByRole('dialog', { name: 'Search messages' })).toBeNull()

    fireEvent.keyDown(document, { key: '/' })
    await waitFor(() => {
      expect(getByRole('dialog', { name: 'Search messages' })).toBeTruthy()
    })
    expect(window.location.search).toBe('?search=')
  })

  it.each([
    { name: 'shows the nearest messages in room order', bridgeMoved: false },
    {
      name: 'drops the newer page when the bridge boundary changes',
      bridgeMoved: true,
    },
  ])('$name for a thread hit', async ({ bridgeMoved }) => {
    const threadId = '$thread-root'
    const match = {
      ...hit('$match', 'needle match').event,
      relates_to: { rel_type: 'm.thread', event_id: threadId },
    }
    const tiedAfter = hit(
      '$tied-after',
      'After the match at the same timestamp',
    ).event
    const older = [
      tiedAfter,
      match,
      {
        ...hit('$before-near', 'When should we deploy?').event,
        type: 'm.poll.start',
      },
      hit('$before-far', 'Further before').event,
      hit('$before-outside', 'Outside the older window').event,
    ]
    const newer = [
      hit('$after-outside', 'Outside the newer window').event,
      {
        ...hit('$after-near', 'Who is on call?').event,
        type: 'org.matrix.msc3381.poll.start',
      },
      {
        ...hit('$poll-response', '').event,
        type: 'org.matrix.msc3381.poll.response',
      },
      tiedAfter,
    ]
    const reads: URLSearchParams[] = []
    server.use(
      searchHandler({
        '': {
          results: [{ score: 1, event: match }],
          total: 1,
          next_cursor: null,
        },
      }),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/timeline`,
        ({ request }) => {
          const query = new URL(request.url).searchParams
          reads.push(query)
          const after = query.has('after_event_id')
          return HttpResponse.json({
            data: {
              events: after ? newer : older,
              portal_history: {
                created_ts: 100,
                bridge_ts: after && bridgeMoved ? 120 : 110,
              },
            },
          })
        },
      ),
    )
    history.replaceState(null, '', '/?search=all:true+needle')
    const { findByRole, findByText, getByRole, queryByText } = render(
      <App services={testServices()} />,
    )
    const link = await findByRole('link', { name: /needle match/ })
    expect(
      new URL(
        link.getAttribute('href')!,
        window.location.origin,
      ).searchParams.get('thread'),
    ).toBe(threadId)
    fireEvent.click(getByRole('checkbox', { name: 'Show context' }))

    const before = await findByRole('list', {
      name: 'Messages before the match',
    })
    expect(
      within(before)
        .getAllByRole('listitem')
        .map((item) => item.textContent),
    ).toEqual(['@bob Further before', '@bob When should we deploy?'])
    if (bridgeMoved) {
      await findByText('Some context is unavailable.')
      expect(
        queryByText(/After the match at the same timestamp|Who is on call\?/),
      ).toBeNull()
    } else {
      const after = await findByRole('list', {
        name: 'Messages after the match',
      })
      expect(
        within(after)
          .getAllByRole('listitem')
          .map((item) => item.textContent),
      ).toEqual([
        '@bob After the match at the same timestamp',
        '@bob Who is on call?',
      ])
    }
    expect(reads.map((query) => query.get('display_order'))).toEqual([
      'true',
      'true',
    ])
    expect(reads.map((query) => query.get('at_ts'))).toContain(
      String(match.origin_ts),
    )
    expect(reads.map((query) => query.get('after_event_id'))).toContain(
      match.event_id,
    )
  })

  it.each([
    { room: 'a short room', fullPage: false },
    { room: 'a busy room', fullPage: true },
  ])(
    'rejects the latest page from a legacy server in $room',
    async ({ fullPage }) => {
      const match = hit('$match', 'needle match')
      const before = hit('$before', 'The preceding message').event
      const recent = Array.from({ length: fullPage ? 24 : 1 }, (_, i) => ({
        ...hit(`$recent${i}`, `Recent message ${i}`).event,
        origin_ts: match.event.origin_ts + 100 - i,
      }))
      server.use(
        searchHandler({
          '': { results: [match], total: 1, next_cursor: null },
        }),
        http.get(
          `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/timeline`,
          ({ request }) => {
            // A legacy server honors at_ts and ignores after_event_id.
            const query = new URL(request.url).searchParams
            const latest = fullPage ? recent : [...recent, match.event, before]
            return HttpResponse.json({
              data: query.has('at_ts')
                ? { events: [match.event, before], next_cursor: null }
                : {
                    events: latest,
                    next_cursor: fullPage ? 'older-page' : null,
                  },
            })
          },
        ),
      )
      history.replaceState(null, '', '/?search=all:true+needle')
      const { findByRole, findByText, getByRole, queryByRole } = render(
        <App services={testServices()} />,
      )
      await findByRole('link', { name: /needle match/ })
      fireEvent.click(getByRole('checkbox', { name: 'Show context' }))

      expect(await findByText('The preceding message')).toBeTruthy()
      expect(await findByText('Some context is unavailable.')).toBeTruthy()
      expect(
        queryByRole('list', { name: 'Messages after the match' }),
      ).toBeNull()
    },
  )

  it('describes the bounded context window when it contains only state events', async () => {
    const match = hit('$match', 'needle match')
    const stateEvents = Array.from({ length: 24 }, (_, i) => ({
      ...hit(`$state${i}`, 'Room membership changed').event,
      type: 'm.room.member',
      state_key: '@bob:hs',
    }))
    server.use(
      searchHandler({ '': { results: [match], total: 1, next_cursor: null } }),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/timeline`,
        ({ request }) =>
          HttpResponse.json({
            data: new URL(request.url).searchParams.has('at_ts')
              ? {
                  events: [match.event, ...stateEvents.slice(1)],
                  next_cursor: 'older-page',
                }
              : { events: stateEvents, next_cursor: null },
          }),
      ),
    )
    history.replaceState(null, '', '/?search=all:true+needle')
    const { findByRole, findByText, getByRole } = render(
      <App services={testServices()} />,
    )
    await findByRole('link', { name: /needle match/ })
    fireEvent.click(getByRole('checkbox', { name: 'Show context' }))
    await findByText('No messages found in this context window.')
  })

  it('withholds spoilers in the match and preserves line breaks in available context', async () => {
    const match = {
      ...hit('$match', 'needle match private ending').event,
      content: {
        format: 'org.matrix.custom.html',
        formatted_body:
          '<table><tr><th>needle</th><td>match <span data-mx-spoiler>private ending</span></td></tr></table>',
      },
    }
    const redacted = {
      ...hit('$redacted', 'redacted body').event,
      redacted: true,
    }
    const spoiler = {
      ...hit('$spoiler', 'spoiler body').event,
      content: {
        format: 'org.matrix.custom.html',
        formatted_body:
          '<p>First line<br>Second line <span data-mx-spoiler>spoiler body</span></p><table><tr><td>Alice</td><td>42</td></tr><tr><td>Bob</td><td>17</td></tr></table>',
      },
    }
    const readContext = vi.fn(({ request }: { request: Request }) => {
      if (new URL(request.url).searchParams.has('after_event_id')) {
        return new HttpResponse(null, { status: 503 })
      }
      return HttpResponse.json({ data: { events: [match, redacted, spoiler] } })
    })
    server.use(
      searchHandler({
        '': {
          results: [{ score: 1, event: match }],
          total: 1,
          next_cursor: null,
        },
      }),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/timeline`,
        readContext,
      ),
    )
    history.replaceState(null, '', '/?search=all:true+needle')
    const { findByRole, findByText, getByRole, queryByText } = render(
      <App services={testServices()} />,
    )
    const link = await findByRole('link', { name: /needle match/ })
    expect(link.textContent).toContain('needle match [spoiler]')
    expect(link.querySelector('mark')?.textContent).toBe('needle')
    expect(link.textContent).not.toContain('private ending')
    expect(readContext).not.toHaveBeenCalled()

    fireEvent.click(getByRole('checkbox', { name: 'Show context' }))
    const before = await findByRole('list', {
      name: 'Messages before the match',
    })
    expect(before.textContent).toContain(
      'First line\nSecond line [spoiler]\nAlice 42\nBob 17',
    )
    expect(queryByText(/spoiler body|redacted body/)).toBeNull()
    await findByText('Some context is unavailable.')
    expect(getByRole('link', { name: /needle match/ })).toBeTruthy()
  })

  it('omits the quoted fallback from a matching reply', async () => {
    const match = {
      ...hit(
        '$reply',
        '> <@alice:hs> quoted needle\n> More quoted text\n\nMy reply',
      ).event,
      content: {
        'm.relates_to': { 'm.in_reply_to': { event_id: '$original' } },
      },
    }
    server.use(
      searchHandler({
        '': {
          results: [{ score: 1, event: match }],
          total: 1,
          next_cursor: null,
        },
      }),
    )
    history.replaceState(null, '', '/?search=all:true+needle')
    const { findByRole } = render(<App services={testServices()} />)
    const link = await findByRole('link', { name: /My reply/ })
    expect(link.querySelector('.search-hit-body')?.textContent).toBe('My reply')
    expect(link.querySelector('mark')).toBeNull()
  })

  it('aborts in-flight context reads when the toggle is switched off', async () => {
    const match = hit('$match', 'needle match')
    const signals: AbortSignal[] = []
    let release!: () => void
    const response = new Promise<void>((resolve) => {
      release = resolve
    })
    server.use(
      searchHandler({ '': { results: [match], total: 1, next_cursor: null } }),
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/timeline`,
        async ({ request }) => {
          signals.push(request.signal)
          await response
          return HttpResponse.json({ data: { events: [] } })
        },
      ),
    )
    history.replaceState(null, '', '/?search=all:true+needle')
    const { findByRole, getByRole, queryByText } = render(
      <App services={testServices()} />,
    )
    await findByRole('link', { name: /needle match/ })
    const toggle = getByRole('checkbox', { name: 'Show context' })
    try {
      fireEvent.click(toggle)
      await waitFor(() => expect(signals).toHaveLength(2))
      fireEvent.click(toggle)
      await waitFor(() =>
        expect(signals.every((signal) => signal.aborted)).toBe(true),
      )
      expect(queryByText('Loading context…')).toBeNull()
    } finally {
      release()
    }
  })

  it('runs the URL query and renders highlighted, linked hits', async () => {
    const seen: URLSearchParams[] = []
    server.use(
      searchHandler(
        {
          '': {
            results: [hit('$1', 'the deploy failed again')],
            total: 1,
            next_cursor: null,
          },
        },
        seen,
      ),
    )
    history.replaceState(
      null,
      '',
      `/?search=${encodeURIComponent('all:true deploy')}`,
    )
    const { getByRole, container } = render(<App services={testServices()} />)

    await waitFor(() => {
      expect(getByRole('dialog').textContent).toContain('1 result')
    })
    expect(seen[0].get('q')).toBe('deploy')
    expect(seen[0].has('account_id')).toBe(false)

    const mark = container.querySelector('.search-hit-body mark')
    expect(mark?.textContent).toBe('deploy')
    const link = container.querySelector<HTMLAnchorElement>('a.search-hit')
    expect(link?.getAttribute('href')).toBe(
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?event=%241`,
    )
    // Room context comes from the rooms store (loaded async), sender from
    // the MXID.
    await waitFor(() => {
      expect(container.querySelector('a.search-hit')?.textContent).toContain(
        'Ops Team',
      )
    })
    expect(link?.textContent).toContain('@bob')
  })

  it('routes a thread hit to its thread-local event deep link', async () => {
    server.use(
      searchHandler({
        '': {
          results: [
            {
              ...hit('$reply', 'the threaded deploy failed'),
              event: {
                ...hit('$reply', 'the threaded deploy failed').event,
                relates_to: { rel_type: 'm.thread', event_id: '$root' },
              },
            },
          ],
          total: 1,
          next_cursor: null,
        },
      }),
    )
    history.replaceState(null, '', `/?search=${encodeURIComponent('deploy')}`)
    const { container, getByRole } = render(<App services={testServices()} />)

    await waitFor(() => {
      expect(getByRole('dialog').textContent).toContain('1 result')
    })

    expect(
      container
        .querySelector<HTMLAnchorElement>('a.search-hit')
        ?.getAttribute('href'),
    ).toBe(
      `/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}?thread=%24root&event=%24reply`,
    )
  })

  it('submits the typed input merged over the URL chips', async () => {
    const seen: URLSearchParams[] = []
    server.use(
      searchHandler(
        {
          '': { results: [], total: 0, next_cursor: null },
        },
        seen,
      ),
    )
    history.replaceState(null, '', '/?search=')
    const { getByRole, getByLabelText } = render(
      <App services={testServices()} />,
    )

    const input = getByLabelText('Search query')
    fireEvent.input(input, { target: { value: 'sender:bob deploy' } })
    fireEvent.click(getByRole('button', { name: 'Search' }))

    await waitFor(() => {
      expect(seen).toHaveLength(1)
    })
    expect(seen[0].get('q')).toBe('deploy')
    expect(seen[0].get('sender')).toBe('bob')
    // The token became a chip and the URL carries the canonical form.
    expect(getByRole('dialog').textContent).toContain('sender: bob')
    expect(decodeURIComponent(window.location.search)).toContain('sender:bob')
    await waitFor(() => {
      expect(getByRole('dialog').textContent).toContain('No matches')
    })
  })

  it('submits a field-only sender search as a sender parameter, not q text', async () => {
    const seen: URLSearchParams[] = []
    server.use(
      searchHandler({ '': { results: [], total: 0, next_cursor: null } }, seen),
    )
    history.replaceState(null, '', '/?search=')
    const { getByRole, getByLabelText } = render(
      <App services={testServices()} />,
    )

    const input = getByLabelText('Search query')
    fireEvent.input(input, { target: { value: 'sender:bob' } })
    fireEvent.click(getByRole('button', { name: 'Search' }))

    await waitFor(() => {
      expect(seen).toHaveLength(1)
    })
    expect(seen[0].has('q')).toBe(false)
    expect(seen[0].get('sender')).toBe('bob')
    expect(decodeURIComponent(window.location.search)).toContain('sender:bob')
  })

  it('removing a chip re-runs without that filter', async () => {
    const seen: URLSearchParams[] = []
    server.use(
      searchHandler({ '': { results: [], total: 0, next_cursor: null } }, seen),
    )
    history.replaceState(
      null,
      '',
      `/?search=${encodeURIComponent('all:true sender:bob deploy')}`,
    )
    const { getByRole } = render(<App services={testServices()} />)
    await waitFor(() => expect(seen).toHaveLength(1))

    fireEvent.click(getByRole('button', { name: 'Remove filter: sender: bob' }))
    await waitFor(() => expect(seen).toHaveLength(2))
    expect(seen[1].has('sender')).toBe(false)
    expect(seen[1].get('q')).toBe('deploy')
  })

  it('pages with the Load more button', async () => {
    server.use(
      searchHandler({
        '': {
          results: [hit('$1', 'deploy one')],
          total: 2,
          next_cursor: 'c1',
        },
        c1: {
          results: [hit('$2', 'deploy two')],
          total: 2,
          next_cursor: null,
        },
      }),
    )
    history.replaceState(
      null,
      '',
      `/?search=${encodeURIComponent('all:true deploy')}`,
    )
    const { getByRole, container } = render(<App services={testServices()} />)

    await waitFor(() => {
      expect(getByRole('button', { name: 'Load more results' })).toBeTruthy()
    })
    fireEvent.click(getByRole('button', { name: 'Load more results' }))
    await waitFor(() => {
      expect(container.querySelectorAll('a.search-hit')).toHaveLength(2)
    })
    expect(getByRole('dialog').textContent).not.toContain('Load more results')
  })

  it('renders the unavailable state on a 503', async () => {
    server.use(
      http.get(`${TEST_BASE_URL}/v1/search`, () =>
        HttpResponse.json(
          { error: { code: 'unavailable', message: 'disabled' } },
          { status: 503 },
        ),
      ),
    )
    history.replaceState(
      null,
      '',
      `/?search=${encodeURIComponent('all:true x')}`,
    )
    const { getByRole } = render(<App services={testServices()} />)
    await waitFor(() => {
      expect(getByRole('dialog').textContent).toContain(
        'Search is not enabled on this server.',
      )
    })
  })

  it('blocks the submit on an unresolvable token instead of dropping it', async () => {
    // No /v1/search handler: a request here would trip the unhandled-request
    // gate. Typing a room: that resolves to nothing (the live-check bug: the
    // filter silently vanished and the search ran unscoped) must surface an
    // error and keep the box's text for correction.
    history.replaceState(null, '', '/?search=')
    const { getByRole, getByLabelText } = render(
      <App services={testServices()} />,
    )
    const input = getByLabelText('Search query') as HTMLInputElement
    fireEvent.input(input, { target: { value: 'room:nowhere deploy' } })
    fireEvent.click(getByRole('button', { name: 'Search' }))

    await waitFor(() => {
      expect(getByRole('alert').textContent).toContain('nowhere')
    })
    expect(input.value).toBe('room:nowhere deploy')
    expect(window.location.search).toBe('?search=')
  })

  it('shows a parse error instead of searching', async () => {
    // No search handler registered: a request would fail the unhandled-
    // request gate, which is the assertion.
    history.replaceState(
      null,
      '',
      `/?search=${encodeURIComponent('all:true after:nonsense x')}`,
    )
    const { getByRole } = render(<App services={testServices()} />)
    await waitFor(() => {
      expect(getByRole('alert').textContent).toContain('unrecognized date')
    })
  })
})
