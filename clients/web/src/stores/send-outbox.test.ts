import { signal } from '@preact/signals'
import { expect, test } from 'vitest'
import { createApiClient } from '../api/client'
import { createMediaService } from '../media/media-service'
import { createTimelineStore, type EventDto } from './timeline'
import { memoryStorage } from '../test/memory-storage'
import {
  createSendOutbox,
  type OutboxEntry,
  type OutboxStorage,
} from './send-outbox'

function testDatabase() {
  let saved: unknown
  let hold: Promise<void> | undefined
  const db: OutboxStorage = {
    async transact(change) {
      const wait = hold
      hold = undefined
      await wait
      const { value, save } = change(saved as Parameters<typeof change>[0])
      if (save !== undefined) saved = save ?? undefined
      return value
    },
  }
  return {
    db,
    contents: () => saved,
    holdNext() {
      return new Promise<() => void>((resolve) => {
        hold = new Promise<void>((release) => resolve(release))
      })
    },
  }
}

const entry: OutboxEntry = {
  id: 'client-txn',
  attempt: 'attempt',
  kind: 'text',
  accountId: 'account',
  roomId: '!room:hs',
  threadRoot: '$thread',
  replyTo: '$reply',
  createdAt: 1,
  body: 'Plain body',
  formattedBody: '<strong>Plain body</strong>',
  phase: 'ready',
}

test('a second timeline can read the original reply in its thread scope', async () => {
  const { db } = testDatabase()
  const storage = memoryStorage()
  const auth = {
    outboxReader: signal('reader'),
    ownsOutboxReader: (value: string) => value === 'reader',
  }
  const outbox = createSendOutbox(db, storage, auth, 'server')
  expect(outbox.enabled.value).toBe(false)
  await outbox.setEnabled(true)
  const [ticket] = await outbox.add([entry])
  const reopened = createSendOutbox(db, storage, auth, 'server')
  expect(await reopened.read('account', '!room:hs', undefined)).toEqual([])
  expect(await reopened.read('account', '!room:hs', '$thread')).toEqual([
    { ticket, entry },
  ])
  expect(await reopened.read('another-account', '!room:hs', '$thread')).toEqual(
    [],
  )
})

test('closed storage permission fences a transaction delayed in another tab', async () => {
  const database = testDatabase()
  const storage = memoryStorage()
  const auth = {
    outboxReader: signal('reader'),
    ownsOutboxReader: (value: string) => value === 'reader',
  }
  const first = createSendOutbox(database.db, storage, auth, 'server')
  await first.setEnabled(true)
  const [ticket] = await first.add([entry])
  const other = createSendOutbox(database.db, storage, auth, 'server')
  const release = await database.holdNext()
  const pending = other.replace(ticket, (saved) => ({
    ...saved,
    phase: 'sent',
  }))
  await first.disable()
  release()
  expect(await pending).toBe(false)
  expect(database.contents()).toBeUndefined()
})

test.each(['text', 'file'] as const)(
  'the timeline retires a recovered %s only on transaction confirmation',
  async (kind) => {
    const { db } = testDatabase()
    const auth = {
      outboxReader: signal('reader'),
      ownsOutboxReader: (reader: string) => reader === 'reader',
      getToken: () => 'test-token',
      onAuthFailure: () => {},
      LoginBootstrap: () => null,
    }
    const outbox = createSendOutbox(
      db,
      memoryStorage(),
      auth,
      'https://axon.test',
    )
    await outbox.setEnabled(true)
    const fields = {
      ...entry,
      threadRoot: undefined,
      replyTo: undefined,
      senderId: '@me:hs',
      phase: 'dispatching' as const,
    }
    await outbox.add(
      kind === 'file'
        ? [{ ...fields, kind, filename: 'report.txt', caption: entry.body }]
        : [{ ...fields, kind, receipt: true }],
    )

    const event = {
      account_id: entry.accountId,
      room_id: entry.roomId,
      event_id: '$confirmed',
      sender: '@me:hs',
      origin_ts: Date.now(),
      arrival_order: 1,
      type: 'm.room.message',
      body: entry.body,
      content:
        kind === 'file'
          ? { msgtype: 'm.file', filename: 'report.txt', body: entry.body }
          : { msgtype: 'm.text', body: entry.body },
    } as unknown as EventDto
    let confirmed = false
    const route = kind === 'file' ? 'send-media/status' : 'send-status'
    const expectedPath = `/v1/accounts/${entry.accountId}/rooms/${encodeURIComponent(entry.roomId)}/${route}/${entry.id}`
    const requests: string[] = []
    const api = createApiClient(auth, 'https://axon.test', {
      fetch: (request) => {
        requests.push(new URL(new Request(request).url).pathname)
        return Promise.resolve(
          confirmed
            ? Response.json({ data: { event_id: event.event_id } })
            : Response.json(
                { error: { code: 'send_outcome_unconfirmed' } },
                { status: 409 },
              ),
        )
      },
    })
    const media = createMediaService({ auth, baseUrl: 'https://axon.test' })
    const timeline = createTimelineStore(
      api,
      media,
      entry.accountId,
      entry.roomId,
      undefined,
      undefined,
      outbox,
    )
    await timeline.refreshOutbox()
    timeline.ingestLive(event)
    expect(timeline.events.value).toHaveLength(2)
    expect(await timeline.retrySend(`local:${entry.id}`)).toBe(false)
    confirmed = true
    await timeline.refreshOutbox()
    expect(timeline.events.value.map((row) => row.event_id)).toEqual([
      event.event_id,
    ])
    expect(await outbox.read(entry.accountId, entry.roomId, undefined)).toEqual(
      [],
    )
    expect(requests.map(decodeURIComponent)).toEqual(
      [expectedPath, expectedPath].map(decodeURIComponent),
    )
    timeline.dispose()
  },
)

test('a receipt check cannot restore another send discarded while it waits', async () => {
  const { db } = testDatabase()
  const auth = {
    outboxReader: signal('reader'),
    ownsOutboxReader: (reader: string) => reader === 'reader',
    getToken: () => 'test-token',
    onAuthFailure: () => {},
    LoginBootstrap: () => null,
  }
  const baseUrl = 'https://axon.test'
  const outbox = createSendOutbox(db, memoryStorage(), auth, baseUrl)
  await outbox.setEnabled(true)
  const [, discarded] = await outbox.add([
    { ...entry, threadRoot: undefined, phase: 'dispatching', receipt: true },
    {
      ...entry,
      id: 'discarded-txn',
      threadRoot: undefined,
      kind: 'file',
      filename: 'discarded.txt',
    },
  ])

  let finishCheck!: (response: Response) => void
  const response = new Promise<Response>((resolve) => {
    finishCheck = resolve
  })
  let beginCheck!: () => void
  const checking = new Promise<void>((resolve) => {
    beginCheck = resolve
  })
  const api = createApiClient(auth, baseUrl, {
    fetch: () => {
      beginCheck()
      return response
    },
  })
  const timeline = createTimelineStore(
    api,
    createMediaService({ auth, baseUrl }),
    entry.accountId,
    entry.roomId,
    undefined,
    undefined,
    outbox,
  )
  const refreshing = timeline.refreshOutbox()
  await checking
  await outbox.remove(discarded)
  finishCheck(
    Response.json(
      { error: { code: 'send_outcome_unconfirmed' } },
      { status: 409 },
    ),
  )
  await refreshing
  expect(timeline.events.value.map((row) => row.event_id)).toEqual([
    `local:${entry.id}`,
  ])
  timeline.dispose()
})

async function sendingTimeline(fetch: typeof globalThis.fetch) {
  const baseUrl = 'https://axon.test'
  const { db } = testDatabase()
  const auth = {
    outboxReader: signal('reader'),
    ownsOutboxReader: (reader: string) => reader === 'reader',
    getToken: () => 'test-token',
    onAuthFailure: () => {},
    LoginBootstrap: () => null,
  }
  const outbox = createSendOutbox(db, memoryStorage(), auth, baseUrl)
  const api = createApiClient(auth, baseUrl, { fetch })
  const media = createMediaService({ auth, baseUrl })
  await outbox.setEnabled(true)
  return {
    outbox,
    open: () =>
      createTimelineStore(
        api,
        media,
        entry.accountId,
        entry.roomId,
        undefined,
        undefined,
        outbox,
      ),
  }
}

test('a live event can settle an interrupted send after recovery is turned off', async () => {
  let unreachable!: (error: Error) => void
  let requested!: () => void
  const posting = new Promise<void>((resolve) => {
    requested = resolve
  })
  const pending = new Promise<Response>((_, reject) => {
    unreachable = reject
  })
  const { outbox, open } = await sendingTimeline((input) => {
    const request = new Request(input)
    if (request.url.endsWith('/v1/capabilities'))
      return Promise.resolve(
        Response.json({ data: { message_send_receipts: true } }),
      )
    expect(request.method).toBe('POST')
    requested()
    return pending
  })
  const timeline = open()
  const sending = timeline.send('hello', { senderId: '@me:hs' })
  await posting
  await outbox.setEnabled(false)
  unreachable(new Error('response lost'))
  expect(await sending).toBe(false)
  expect(timeline.events.value[0].localEcho?.outboxTicket).toBeUndefined()
  timeline.ingestLive({
    account_id: entry.accountId,
    room_id: entry.roomId,
    event_id: '$sent',
    sender: '@me:hs',
    origin_ts: Date.now(),
    arrival_order: 1,
    type: 'm.room.message',
    body: 'hello',
    content: { msgtype: 'm.text', body: 'hello' },
  } as unknown as EventDto)
  expect(timeline.events.value.map(({ event_id }) => event_id)).toEqual([
    '$sent',
  ])
  timeline.dispose()
})

test('a restored preview refusal stays cleared across the next restart', async () => {
  const payloads: unknown[] = []
  const { outbox, open } = await sendingTimeline(async (input) => {
    const request = new Request(input)
    if (request.method === 'GET')
      return Response.json({ error: { code: 'not_found' } }, { status: 404 })
    const { message } = await request.json()
    payloads.push(message.url_previews)
    if (payloads.length === 1)
      return Response.json(
        { error: { code: 'preview_too_large' } },
        { status: 413 },
      )
    return Response.json({ data: { event_id: '$sent' } })
  })
  const previews = [{ matched_url: 'https://example.test/' }]
  await outbox.add([
    {
      ...entry,
      threadRoot: undefined,
      phase: 'failed',
      receipt: true,
      previews,
    },
  ])

  const first = open()
  await first.refreshOutbox()
  expect(await first.retrySend(`local:${entry.id}`)).toBe(false)
  first.dispose()
  const second = open()
  await second.refreshOutbox()
  expect(await second.retrySend(`local:${entry.id}`)).toBe(true)
  expect(payloads).toEqual([previews, []])
  second.dispose()
})
