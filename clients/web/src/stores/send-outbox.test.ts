import { signal } from '@preact/signals'
import { expect, test } from 'vitest'
import { createApiClient } from '../api/client'
import { createMediaService, type MediaService } from '../media/media-service'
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

async function sendingTimeline(
  fetch: typeof globalThis.fetch,
  upload?: MediaService['upload'],
) {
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
    open: () => {
      const timeline = createTimelineStore(
        api,
        upload === undefined ? media : { ...media, upload },
        entry.accountId,
        entry.roomId,
        undefined,
        undefined,
        outbox,
      )
      timeline.watchOutboxGrant()
      return timeline
    },
  }
}

function ownText(eventId: string, body = 'hello'): EventDto {
  return {
    account_id: entry.accountId,
    room_id: entry.roomId,
    event_id: eventId,
    sender: '@me:hs',
    origin_ts: Date.now(),
    arrival_order: 1,
    type: 'm.room.message',
    body,
    content: { msgtype: 'm.text', body },
  } as unknown as EventDto
}

test('a tentative live match in history cannot retire an unconfirmed send', async () => {
  let rejectPost!: (error: Error) => void
  let requested!: () => void
  const posting = new Promise<void>((resolve) => {
    requested = resolve
  })
  const pending = new Promise<Response>((_, reject) => {
    rejectPost = reject
  })
  const other = ownText('$other')
  const previous = {
    ...ownText('$previous', 'earlier message'),
    origin_ts: other.origin_ts - 3000,
    arrival_order: 0,
  }
  const { outbox, open } = await sendingTimeline(async (input) => {
    const request = new Request(input)
    const url = new URL(request.url)
    if (url.pathname.endsWith('/capabilities'))
      return Response.json({ data: { message_send_receipts: true } })
    if (url.pathname.endsWith('/timeline'))
      return Response.json({
        data: {
          events: url.searchParams.has('at_ts')
            ? [previous]
            : [other, previous],
          next_cursor: null,
        },
      })
    if (request.method === 'GET')
      return Response.json(
        { error: { code: 'send_outcome_unconfirmed' } },
        { status: 409 },
      )
    requested()
    return pending
  })
  const timeline = open()
  await timeline.jumpTo(previous.origin_ts)
  expect(timeline.atEnd.value).toBe(false)
  const sending = timeline.send('hello', { senderId: '@me:hs' })
  await posting
  timeline.ingestLive(other)
  expect(timeline.events.value.at(-1)?.localEcho?.arrived?.event_id).toBe(
    '$other',
  )

  rejectPost(new Error('response lost'))
  expect(await sending).toBe(false)
  const local = timeline.events.value.find(
    ({ localEcho }) => localEcho !== undefined,
  )
  expect(local?.localEcho?.status).toBe('unknown')
  await timeline.loadLatest()
  expect(timeline.events.value.map(({ event_id }) => event_id)).toEqual([
    '$previous',
    '$other',
    local?.event_id,
  ])
  expect(timeline.events.value.at(-1)?.localEcho?.arrived).toBeUndefined()
  expect(
    await outbox.read(entry.accountId, entry.roomId, undefined),
  ).toHaveLength(1)
  timeline.dispose()
})

test.each([
  'before the POST settles',
  'after the POST settles and before the event arrives',
  'after the event arrives',
] as const)(
  'a live event settles an interrupted send when recovery is turned off %s',
  async (when) => {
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
    if (when === 'before the POST settles') await outbox.setEnabled(false)
    unreachable(new Error('response lost'))
    expect(await sending).toBe(false)
    expect(timeline.events.value[0].localEcho?.status).toBe('unknown')
    const event = ownText('$sent')
    if (when === 'after the event arrives') {
      timeline.ingestLive(event)
      expect(timeline.events.value).toHaveLength(2)
    }
    if (when !== 'before the POST settles') {
      expect(
        timeline.events.value.some(
          (row) => row.localEcho?.outboxTicket !== undefined,
        ),
      ).toBe(true)
      await outbox.setEnabled(false)
    }
    expect(timeline.events.value[0].localEcho?.outboxTicket).toBeUndefined()
    expect(timeline.events.value[0].localEcho?.checkReceipt).toBeUndefined()
    if (when !== 'after the event arrives') timeline.ingestLive(event)
    expect(timeline.events.value.map(({ event_id }) => event_id)).toEqual([
      '$sent',
    ])
    timeline.dispose()
  },
)

test('turning off recovery removes rows restored from storage', async () => {
  const { outbox, open } = await sendingTimeline(() =>
    Promise.resolve(
      Response.json(
        { error: { code: 'send_outcome_unconfirmed' } },
        { status: 409 },
      ),
    ),
  )
  await outbox.add([
    { ...entry, threadRoot: undefined, phase: 'unknown', receipt: true },
  ])
  const timeline = open()
  await timeline.refreshOutbox()
  expect(timeline.events.value[0].localEcho?.status).toBe('unknown')
  await outbox.setEnabled(false)
  expect(timeline.events.value).toEqual([])
  timeline.dispose()
})

test('a media retry keeps its original transaction when recovery is enabled', async () => {
  const transactions: string[] = []
  const { outbox, open } = await sendingTimeline(
    async (input) => {
      const request = new Request(input)
      if (request.method === 'GET')
        return Response.json({ error: { code: 'not_found' } }, { status: 404 })
      expect(new URL(request.url).pathname).toMatch(/\/send-media$/)
      const { txn_id } = await request.json()
      transactions.push(txn_id)
      if (transactions.length === 1) throw new Error('response lost')
      const [saved] = await outbox.read(
        entry.accountId,
        entry.roomId,
        undefined,
      )
      expect(saved.entry.id).toBe(txn_id)
      expect(await outbox.isAttemptRunning(txn_id)).toBe(true)
      return Response.json({ data: { event_id: '$sent-file' } })
    },
    () => Promise.resolve({ ok: true, uploadId: 'staged-upload' }),
  )
  await outbox.setEnabled(false)
  const timeline = open()
  const file = new File(['abc'], 'report.txt', { type: 'text/plain' })
  expect(await timeline.sendMedia(file)).toBe(false)
  const [echo] = timeline.events.value
  expect(echo.localEcho?.status).toBe('unknown')
  await outbox.setEnabled(true)
  expect(await timeline.retrySend(echo.event_id)).toBe(true)
  expect(transactions).toEqual([expect.any(String), transactions[0]])
  timeline.dispose()
})

test('a matching file does not settle a saved retry whose upload fails', async () => {
  let finishUpload!: (
    result: Awaited<ReturnType<MediaService['upload']>>,
  ) => void
  let uploadStarted!: () => void
  const uploading = new Promise<void>((resolve) => {
    uploadStarted = resolve
  })
  const uploadRetry = new Promise<Awaited<ReturnType<MediaService['upload']>>>(
    (resolve) => {
      finishUpload = resolve
    },
  )
  let uploads = 0
  const file = new File(['abc'], 'report.txt', { type: 'text/plain' })
  const { outbox, open } = await sendingTimeline(
    async (input) => {
      const request = new Request(input)
      expect(new URL(request.url).pathname).toMatch(/\/send-media$/)
      throw new Error('response lost')
    },
    () => {
      if (++uploads === 1)
        return Promise.resolve({ ok: true, uploadId: 'first-upload' })
      uploadStarted()
      return uploadRetry
    },
  )
  await outbox.setEnabled(false)
  const timeline = open()
  expect(await timeline.sendMedia(file, { senderId: '@me:hs' })).toBe(false)
  const first = timeline.events.value[0]
  expect(first.localEcho?.status).toBe('unknown')
  await outbox.setEnabled(true)
  const retry = timeline.retrySend(first.event_id)
  await uploading
  timeline.ingestLive({
    ...ownText('$other-file', file.name),
    content: {
      msgtype: 'm.file',
      filename: file.name,
      info: { size: file.size },
    },
  } as unknown as EventDto)
  finishUpload({ ok: false, error: { kind: 'network' } })
  expect(await retry).toBe(false)
  expect(
    timeline.events.value.map(({ localEcho }) => localEcho?.status),
  ).toEqual([undefined, 'failed'])
  expect(
    await outbox.read(entry.accountId, entry.roomId, undefined),
  ).toHaveLength(1)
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
