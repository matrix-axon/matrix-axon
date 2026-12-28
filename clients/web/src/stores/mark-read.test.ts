import { delay, HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest'
import { TEST_BASE_URL, testServices } from '../test/services'
import {
  createMarkReadStore,
  MARK_READ_BATCH_ROOMS,
  markReadMessage,
} from './mark-read'
import { roomKey, type RoomDto } from './room-list'

const ACCT = '6b53f7f0-0000-4000-8000-000000000001'
const OTHER = '6b53f7f0-0000-4000-8000-000000000002'

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => server.resetHandlers())
afterAll(() => server.close())

type Ref = { account_id: string; room_id: string }

function room(name: string, overrides: Partial<RoomDto> = {}): RoomDto {
  return {
    account_id: ACCT,
    account_user_id: '@me:hs',
    room_id: `!${name}:hs`,
    last_activity_ts: 200,
    last_event_id: `$${name}`,
    notification_count: 2,
    highlight_count: 1,
    unread_message_count: 3,
    is_direct: false,
    ...overrides,
  }
}

const read = (rooms: Ref[]) =>
  HttpResponse.json({
    data: rooms.map(({ account_id, room_id }) => ({
      account_id,
      room_id,
      event_id: '$newest',
    })),
  })

/** Services holding `rows`, and the batches `answer` was asked to mark. */
async function setup(
  rows: RoomDto[],
  answer: (rooms: Ref[], call: number) => Response | Promise<Response>,
) {
  const batches: Ref[][] = []
  let listed = rows
  server.use(
    http.get(`${TEST_BASE_URL}/v1/rooms`, () =>
      HttpResponse.json({ data: listed }),
    ),
    http.get(`${TEST_BASE_URL}/v1/devices/:deviceId/state/:namespace`, () =>
      HttpResponse.json({ data: { entries: {} } }),
    ),
    http.put(`${TEST_BASE_URL}/v1/devices/:deviceId/state/:namespace`, () =>
      HttpResponse.json({ data: { updated_at: '2026-07-20T12:00:00Z' } }),
    ),
    http.post(`${TEST_BASE_URL}/v1/rooms/read`, async ({ request }) => {
      const { rooms } = (await request.json()) as { rooms: Ref[] }
      batches.push(rooms)
      return answer(rooms, batches.length)
    }),
  )
  const services = testServices()
  await services.rooms.refresh()
  return {
    ...services,
    batches,
    list: (next: RoomDto[]) => (listed = next),
    counts: (row: RoomDto) => [
      services.rooms.unreadCount(roomKey(row)),
      services.rooms.unreadMessageCount(roomKey(row)),
    ],
  }
}

describe('markRoomsRead', () => {
  it('sends only the unread rooms, a muted one and each account included', async () => {
    const ops = room('ops')
    const elsewhere = room('ops', { account_id: OTHER })
    const muted = room('muted', { notification_count: 0, highlight_count: 0 })
    const quiet = room('quiet', {
      notification_count: 0,
      highlight_count: 0,
      unread_message_count: 0,
    })
    const rows = [ops, elsewhere, muted, quiet]
    const { markRead, batches, counts, rooms } = await setup(rows, read)

    const marking = markRead.markRoomsRead(rows)
    // Before the server answers.
    expect(rows.map(counts)).toEqual([
      [0, 0],
      [0, 0],
      [0, 0],
      [0, 0],
    ])
    expect(await marking).toEqual({ marked: 3, failed: 0, unsupported: false })

    const refs = [ops, elsewhere, muted].map(({ account_id, room_id }) => ({
      account_id,
      room_id,
    }))
    expect(batches).toEqual([refs])
    expect(rooms.unreadTotal.value).toBe(0)
  })

  it('puts back the badges of the rooms that failed, and moves no marker for them', async () => {
    const [good, bad] = [room('good'), room('bad')]
    const { markRead, counts, deviceState } = await setup([good, bad], () =>
      HttpResponse.json({
        data: [
          { account_id: ACCT, room_id: good.room_id, event_id: '$newest' },
          {
            account_id: ACCT,
            room_id: bad.room_id,
            error: { code: 'gateway_timeout', message: 'slow' },
          },
        ],
      }),
    )

    expect(await markRead.markRoomsRead([good, bad])).toEqual({
      marked: 1,
      failed: 1,
      unsupported: false,
    })

    expect(counts(good)).toEqual([0, 0])
    expect(counts(bad)).toEqual([2, 3])
    expect(deviceState.readMarker(ACCT, good.room_id)?.eventId).toBe('$good')
    expect(deviceState.readMarker(ACCT, bad.room_id)).toBeNull()
  })

  it('keeps a live count that arrived while the request ran', async () => {
    const ops = room('ops')
    const store = await setup([ops], () => {
      store.rooms.noteUnreadCounts(ACCT, ops.room_id, 5, 0, 6)
      return HttpResponse.error()
    })

    expect(await store.markRead.markRoomsRead([ops])).toMatchObject({
      failed: 1,
    })
    expect(store.counts(ops)).toEqual([5, 6])
  })

  it('keeps the count of a list read made while the request ran', async () => {
    const ops = room('ops')
    const store = await setup([ops], async () => {
      // Read on another device in the meantime.
      store.list([{ ...ops, notification_count: 0, unread_message_count: 0 }])
      await store.rooms.refresh()
      return HttpResponse.error()
    })

    expect(await store.markRead.markRoomsRead([ops])).toMatchObject({
      failed: 1,
    })
    expect(store.counts(ops)).toEqual([0, 0])
  })

  it('splits a long list, and stops at a batch that gets no answer', async () => {
    const rows = Array.from(
      { length: 2 * MARK_READ_BATCH_ROOMS + 50 },
      (_, i) => room(`r${i}`),
    )
    const { markRead, batches, counts } = await setup(rows, (rooms, call) =>
      call === 1 ? read(rooms) : new HttpResponse(null, { status: 503 }),
    )

    expect(await markRead.markRoomsRead(rows)).toEqual({
      marked: MARK_READ_BATCH_ROOMS,
      failed: MARK_READ_BATCH_ROOMS + 50,
      unsupported: false,
    })

    expect(batches.map((batch) => batch.length)).toEqual([100, 100])
    expect(counts(rows[99])).toEqual([0, 0])
    expect(counts(rows[100])).toEqual([2, 3])
    expect(counts(rows[249])).toEqual([2, 3])
  })

  it.each([404, 405])('names an older server by its %i', async (status) => {
    const ops = room('ops')
    const { markRead, counts } = await setup(
      [ops],
      () => new HttpResponse(null, { status }),
    )
    const outcome = await markRead.markRoomsRead([ops])
    expect(outcome).toEqual({ marked: 0, failed: 1, unsupported: true })
    expect(counts(ops)).toEqual([2, 3])
  })

  it('clears the unread threads of the rooms it marked, and only those', async () => {
    const [ops, other] = [room('ops'), room('other')]
    const { markRead, threadUnread, deviceState } = await setup(
      [ops, other],
      read,
    )
    for (const { room_id } of [ops, other]) {
      threadUnread.recordLiveEvent(
        {
          account_id: ACCT,
          room_id,
          event_id: '$reply',
          sender: '@bob:hs',
          origin_ts: 300,
          relates_to: { rel_type: 'm.thread', event_id: '$root' },
        } as unknown as Parameters<typeof threadUnread.recordLiveEvent>[0],
        { roomTitle: 'Room' },
      )
    }
    expect(threadUnread.count.value).toBe(2)

    await markRead.markRoomsRead([ops])

    expect(threadUnread.entries.value.map((entry) => entry.roomId)).toEqual([
      other.room_id,
    ])
    expect(
      deviceState.threadReadMarker(ACCT, ops.room_id, '$root')?.eventId,
    ).toBe('$reply')
  })

  it('keeps a thread unread when a reply arrives while the request runs', async () => {
    const ops = room('ops')
    const reply = (event_id: string, root: string, origin_ts: number) =>
      store.threadUnread.recordLiveEvent(
        {
          account_id: ACCT,
          room_id: ops.room_id,
          event_id,
          sender: '@bob:hs',
          origin_ts,
          relates_to: { rel_type: 'm.thread', event_id: root },
        } as unknown as Parameters<
          typeof store.threadUnread.recordLiveEvent
        >[0],
        { roomTitle: 'Room' },
      )
    const store = await setup([ops], (rooms) => {
      reply('$answered-2', '$answered', 400)
      reply('$started-1', '$started', 401)
      return read(rooms)
    })
    reply('$answered-1', '$answered', 300)
    reply('$quiet-1', '$quiet', 301)

    expect(await store.markRead.markRoomsRead([ops])).toMatchObject({
      marked: 1,
    })

    expect(
      store.threadUnread.entries.value.map((entry) => entry.latestEventId),
    ).toEqual(['$started-1', '$answered-2'])
    const marker = (root: string) =>
      store.deviceState.threadReadMarker(ACCT, ops.room_id, root)
    expect(marker('$answered')).toBeNull()
    expect(marker('$started')).toBeNull()
    expect(marker('$quiet')?.eventId).toBe('$quiet-1')
  })

  it('leaves the marker before a message that arrives while the request runs', async () => {
    // The store patches the newest room's row in place, and replaces any other.
    const newest = room('newest', { last_activity_ts: 300 })
    const older = room('older')
    const store = await setup([newest, older], (rooms) => {
      for (const { room_id } of [older, newest]) {
        store.rooms.noteTimelineEvent({
          account_id: ACCT,
          room_id,
          event_id: '$late',
          sender: '@bob:hs',
          type: 'm.room.message',
          state_key: null,
          body: 'late',
          content: { msgtype: 'm.text', body: 'late' },
          origin_ts: room_id === older.room_id ? 250 : 400,
        } as unknown as Parameters<typeof store.rooms.noteTimelineEvent>[0])
      }
      return read(rooms)
    })
    const rows = store.rooms.rooms.peek()

    expect(await store.markRead.markRoomsRead(rows)).toMatchObject({
      marked: 2,
    })

    // Both messages did reach the list.
    expect(store.rooms.rooms.peek().map((row) => row.last_event_id)).toEqual([
      '$late',
      '$late',
    ])
    const marker = (row: RoomDto) =>
      store.deviceState.readMarker(ACCT, row.room_id)
    expect(marker(newest)).toMatchObject({ eventId: '$newest', originTs: 300 })
    expect(marker(older)).toMatchObject({ eventId: '$older', originTs: 200 })
  })

  it('sends a room whose only unread is a listed thread, and spares its counts (#1671)', async () => {
    const quiet = room('ops', {
      notification_count: 0,
      highlight_count: 0,
      unread_message_count: 0,
    })
    const { markRead, threadUnread, rooms, batches, list, counts } =
      await setup([quiet], read)
    threadUnread.recordLiveEvent(
      {
        account_id: ACCT,
        room_id: quiet.room_id,
        event_id: '$reply',
        sender: '@bob:hs',
        origin_ts: 300,
        relates_to: { rel_type: 'm.thread', event_id: '$root' },
      } as unknown as Parameters<typeof threadUnread.recordLiveEvent>[0],
      { roomTitle: 'Ops' },
    )
    expect(markRead.isUnread(quiet)).toBe(true)

    // A list read is out when the user asks. Clearing a count that is already
    // zero would make the count it brings back look outdated, and drop it.
    list([room('ops')])
    const reading = rooms.refresh()
    const outcome = await markRead.markRoomsRead([quiet])
    await reading

    expect(outcome).toEqual({ marked: 1, failed: 0, unsupported: false })
    expect(batches).toHaveLength(1)
    expect(threadUnread.count.value).toBe(0)
    expect(counts(quiet)).toEqual([2, 3])
  })

  it('sends nothing for rooms read elsewhere in the meantime', async () => {
    const ops = room('ops')
    const { markRead, rooms, batches } = await setup([ops], read)
    rooms.noteUnreadCounts(ACCT, ops.room_id, 0, 0, 0)
    const outcome = await markRead.markRoomsRead([ops])
    expect(outcome).toEqual({ marked: 0, failed: 0, unsupported: false })
    expect(batches).toEqual([])
  })

  it('sends no further batch, and moves no marker, once the session ends', async () => {
    const rows = Array.from({ length: MARK_READ_BATCH_ROOMS + 1 }, (_, i) =>
      room(`r${i}`),
    )
    const store = await setup(rows, (rooms) => {
      store.markRead.resetSession()
      return read(rooms)
    })
    expect(await store.markRead.markRoomsRead(rows)).toBeNull()
    expect(store.batches).toHaveLength(1)
    expect(store.deviceState.readMarker(ACCT, rows[0].room_id)).toBeNull()
  })
})

describe('markRoomRead', () => {
  type Thread = {
    root_event_id: string
    reply_count: number
    latest_reply_event_id?: string | null
    latest_reply_ts?: number | null
  }
  const thread = (name: string, latest_reply_ts: number): Thread => ({
    root_event_id: `$${name}`,
    reply_count: 1,
    latest_reply_event_id: `$${name}-reply`,
    latest_reply_ts,
  })
  const threads = (answer: () => Response) =>
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/threads`,
        answer,
      ),
    )
  const listed = (...data: Thread[]) =>
    threads(() => HttpResponse.json({ data }))
  const liveReply = (
    store: Awaited<ReturnType<typeof setup>>,
    root: string,
    event_id: string,
  ) =>
    store.threadUnread.recordLiveEvent(
      {
        account_id: ACCT,
        room_id: '!ops:hs',
        event_id,
        sender: '@bob:hs',
        origin_ts: 400,
        relates_to: { rel_type: 'm.thread', event_id: root },
      } as unknown as Parameters<typeof store.threadUnread.recordLiveEvent>[0],
      { roomTitle: 'Room' },
    )

  it('marks the room and every thread, listed here or not', async () => {
    const ops = room('ops')
    const store = await setup([ops], read)
    listed(thread('live', 400), thread('unseen', 150))
    liveReply(store, '$live', '$live-reply')

    expect(await store.markRead.markRoomRead(ops)).toBe('read')

    expect(store.batches).toEqual([
      [{ account_id: ACCT, room_id: ops.room_id }],
    ])
    expect(store.counts(ops)).toEqual([0, 0])
    expect(store.deviceState.readMarker(ACCT, ops.room_id)?.eventId).toBe(
      '$ops',
    )
    for (const name of ['live', 'unseen']) {
      expect(
        store.deviceState.threadReadMarker(ACCT, ops.room_id, `$${name}`)
          ?.eventId,
      ).toBe(`$${name}-reply`)
    }
    expect(store.threadUnread.count.value).toBe(0)
  })

  it('sends a room whose only unread messages are in threads', async () => {
    const quiet = room('ops', {
      notification_count: 0,
      highlight_count: 0,
      unread_message_count: 0,
    })
    const store = await setup([quiet], read)
    listed()

    expect(await store.markRead.markRoomRead(quiet)).toBe('read')
    expect(store.batches).toHaveLength(1)
  })

  it('leaves a thread unread when a reply arrives after its list was read', async () => {
    const ops = room('ops')
    const store = await setup([ops], (rooms) => {
      liveReply(store, '$late', '$newer-reply')
      return read(rooms)
    })
    listed(thread('late', 150))

    expect(await store.markRead.markRoomRead(ops)).toBe('read')

    expect(store.threadUnread.isUnread(ACCT, ops.room_id, '$late')).toBe(true)
    expect(
      store.deviceState.threadReadMarker(ACCT, ops.room_id, '$late'),
    ).toBeNull()
  })

  it('reads the thread list before it sends the receipt', async () => {
    const order: string[] = []
    const ops = room('ops')
    const store = await setup([ops], (rooms) => {
      order.push('receipt')
      return read(rooms)
    })
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/threads`,
        async () => {
          // Slow, so a receipt sent alongside would get there first.
          await delay(50)
          order.push('threads')
          return HttpResponse.json({ data: [] })
        },
      ),
    )

    await store.markRead.markRoomRead(ops)

    expect(order).toEqual(['threads', 'receipt'])
  })

  it('marks a listed thread that turns up unread while the request runs', async () => {
    const ops = room('ops')
    const store = await setup([ops], (rooms) => {
      // As `reconcileSummary` does for a reply that was already there.
      liveReply(store, '$old', '$old-reply')
      return read(rooms)
    })
    listed(thread('old', 150))

    expect(await store.markRead.markRoomRead(ops)).toBe('read')

    expect(store.threadUnread.count.value).toBe(0)
  })

  it('sends the receipt anyway when the thread list does not answer', async () => {
    const ops = room('ops')
    const store = await setup([ops], read)
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/accounts/:accountId/rooms/:roomId/threads`,
        async () => {
          await delay('infinite')
          return HttpResponse.json({ data: [] })
        },
      ),
    )
    const markRead = createMarkReadStore({ ...store, threadReadWaitMs: 20 })

    expect(await markRead.markRoomRead(ops)).toBe('threads_failed')
    expect(store.batches).toHaveLength(1)
  })

  it('joins a second call for a room, so a failure still restores its badge', async () => {
    const ops = room('ops')
    const store = await setup([ops], () => HttpResponse.error())
    listed()

    const both = await Promise.all([
      store.markRead.markRoomRead(ops),
      store.markRead.markRoomRead(ops),
    ])

    expect(both).toEqual(['failed', 'failed'])
    expect(store.batches).toHaveLength(1)
    expect(store.counts(ops)).toEqual([2, 3])
    // Once it has finished, the next call sends again.
    await store.markRead.markRoomRead(ops)
    expect(store.batches).toHaveLength(2)
  })

  it('keeps the badge when it fails beside a failing bulk clear', async () => {
    const ops = room('ops')
    const store = await setup([ops], () => HttpResponse.error())
    listed()

    await Promise.all([
      store.markRead.markRoomsRead([ops]),
      store.markRead.markRoomRead(ops),
    ])

    expect(store.counts(ops)).toEqual([2, 3])
  })

  it('writes no thread marker while the markers cannot be read', async () => {
    const ops = room('ops')
    const store = await setup([ops], read)
    let reads = 0
    server.use(
      http.get(
        `${TEST_BASE_URL}/v1/devices/:deviceId/state/thread_read_markers`,
        () => {
          reads += 1
          return reads < 3
            ? new HttpResponse(null, { status: 500 })
            : HttpResponse.json({ data: { entries: {} } })
        },
      ),
    )
    listed(thread('unseen', 150))
    const marker = () =>
      store.deviceState.threadReadMarker(ACCT, ops.room_id, '$unseen')

    expect(await store.markRead.markRoomRead(ops)).toBe('threads_failed')
    expect(marker()).toBeNull()
    expect(store.deviceState.readMarker(ACCT, ops.room_id)?.eventId).toBe(
      '$ops',
    )

    // Each later try reads the markers again.
    expect(await store.markRead.markRoomRead(ops)).toBe('threads_failed')
    expect(await store.markRead.markRoomRead(ops)).toBe('read')
    expect(marker()?.eventId).toBe('$unseen-reply')
  })

  it('puts the badge back and moves no marker when the room fails', async () => {
    const ops = room('ops')
    const store = await setup([ops], () =>
      HttpResponse.json({
        data: [
          {
            account_id: ACCT,
            room_id: ops.room_id,
            error: { code: 'gateway_timeout', message: 'slow' },
          },
        ],
      }),
    )
    listed(thread('unseen', 150))

    expect(await store.markRead.markRoomRead(ops)).toBe('failed')

    expect(store.counts(ops)).toEqual([2, 3])
    expect(store.deviceState.readMarker(ACCT, ops.room_id)).toBeNull()
    expect(
      store.deviceState.threadReadMarker(ACCT, ops.room_id, '$unseen'),
    ).toBeNull()
  })

  it('names an older server', async () => {
    const ops = room('ops')
    const store = await setup(
      [ops],
      () => new HttpResponse(null, { status: 404 }),
    )
    listed()
    expect(await store.markRead.markRoomRead(ops)).toBe('unsupported')
    expect(store.counts(ops)).toEqual([2, 3])
  })

  it('says so when the threads could not be read', async () => {
    const ops = room('ops')
    const store = await setup([ops], read)
    threads(() => new HttpResponse(null, { status: 500 }))

    expect(await store.markRead.markRoomRead(ops)).toBe('threads_failed')

    // The room itself is read.
    expect(store.counts(ops)).toEqual([0, 0])
    expect(store.deviceState.readMarker(ACCT, ops.room_id)?.eventId).toBe(
      '$ops',
    )
  })

  it('moves no marker once the session ends', async () => {
    const ops = room('ops')
    const store = await setup([ops], (rooms) => {
      store.markRead.resetSession()
      return read(rooms)
    })
    listed(thread('unseen', 150))

    expect(await store.markRead.markRoomRead(ops)).toBeNull()
    expect(store.deviceState.readMarker(ACCT, ops.room_id)).toBeNull()
  })
})

describe('markReadMessage', () => {
  it.each([
    [{ marked: 1, failed: 0, unsupported: false }, 'Marked 1 room as read'],
    [
      { marked: 0, failed: 0, unsupported: false },
      'Those rooms are already read.',
    ],
    [
      { marked: 0, failed: 2, unsupported: false },
      'Could not mark 2 rooms as read. Try again.',
    ],
    [
      { marked: 3, failed: 1, unsupported: false },
      'Marked 3 rooms as read, but 1 failed. Try again.',
    ],
    [
      { marked: 0, failed: 4, unsupported: true },
      'This Axon server is too old to mark rooms as read. Update it and try again.',
    ],
  ])('%j', (outcome, text) => {
    expect(markReadMessage(outcome)).toEqual({
      text,
      failed: outcome.failed > 0,
    })
  })
})
