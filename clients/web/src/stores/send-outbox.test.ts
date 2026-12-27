import { signal } from '@preact/signals'
import { expect, test } from 'vitest'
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
