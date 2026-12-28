import type { components } from '../api/schema'
import { computed, effect, signal } from '@preact/signals'
import type { CompositeAuthProvider } from '../auth/composite'
import type { PreviewInput } from '../incoming-share/contract'
import { randomId } from '../random-id'

export type OutboxPhase =
  'ready' | 'dispatching' | 'failed' | 'unknown' | 'sent'

interface OutboxFields {
  id: string
  attempt: string
  accountId: string
  roomId: string
  threadRoot?: string
  replyTo?: string
  senderId?: string
  body: string
  formattedBody?: string | null
  previews?: PreviewInput[]
  createdAt: number
  phase: OutboxPhase
  receipt?: boolean
  eventId?: string
}

export type OutboxEntry = OutboxFields &
  (
    | { kind: 'text' }
    | {
        kind: 'sticker'
        sticker: Pick<
          components['schemas']['SendStickerRequest'],
          'url' | 'info'
        >
      }
    | { kind: 'file'; filename: string; caption?: string }
  )

interface Envelope {
  grant: string
  entries: OutboxEntry[]
}

interface ActiveGrant {
  reader: string
  server: string
  id: string
}

export interface OutboxStorage {
  transact<T>(
    change: (saved: Envelope | undefined) => {
      value: T
      save?: Envelope | null
    },
  ): Promise<T>
}

/** A dedicated database. Cache expiry, upgrades and settings cannot evict user input. */
export function indexedDbOutbox(
  factory: IDBFactory | undefined,
  name: string,
): OutboxStorage {
  let opening: Promise<IDBDatabase> | undefined
  function open() {
    if (opening === undefined) {
      opening = new Promise<IDBDatabase>((resolve, reject) => {
        if (factory === undefined) throw new Error('IndexedDB is unavailable')
        const request = factory.open(name, 1)
        request.onupgradeneeded = () =>
          request.result.createObjectStore('outbox')
        request.onerror = () => reject(request.error)
        request.onblocked = () => reject(new Error('IndexedDB is blocked'))
        request.onsuccess = () => {
          const db = request.result
          db.onversionchange = () => {
            opening = undefined
            db.close()
          }
          resolve(db)
        }
      }).catch((error: unknown) => {
        opening = undefined
        throw error
      })
    }
    return opening
  }

  return {
    async transact(change) {
      const db = await open()
      return new Promise((resolve, reject) => {
        const transaction = db.transaction('outbox', 'readwrite')
        const store = transaction.objectStore('outbox')
        let result: ReturnType<typeof change> | undefined
        transaction.oncomplete = () => resolve(result!.value)
        transaction.onabort = () =>
          reject(transaction.error ?? new Error('Outbox transaction aborted'))
        const read = store.get('v1')
        read.onsuccess = () => {
          try {
            result = change(read.result as Envelope | undefined)
            if (result.save === null) store.delete('v1')
            else if (result.save !== undefined) store.put(result.save, 'v1')
          } catch (error) {
            reject(error)
            transaction.abort()
          }
        }
      })
    },
  }
}

const GRANT_KEY = 'axon.send-outbox.grant'
const ENTRY_LIMIT = 100
const BYTE_LIMIT = 4 * 1024 * 1024

export interface OutboxTicket {
  grant: string
  reader: string
  id: string
  attempt: string
}

export type SendOutbox = ReturnType<typeof createSendOutbox>

export function createSendOutbox(
  db: OutboxStorage,
  storage: Storage,
  auth: Pick<CompositeAuthProvider, 'outboxReader' | 'ownsOutboxReader'>,
  server: string,
  settleAuth?: () => Promise<void>,
) {
  const grantId = signal<string | undefined>(undefined)
  const enabled = computed(() => grantId.value !== undefined)
  const changes = signal(0)
  const activeAttempts = new Set<string>()
  const locks = globalThis.navigator?.locks
  const attemptLock = (id: string) => `axon.send-outbox.attempt:${id}`
  let previousReader = auth.outboxReader.peek()
  let purgeRequired = false

  function grant(): ActiveGrant | null {
    try {
      const value = JSON.parse(
        storage.getItem(GRANT_KEY) ?? 'null',
      ) as Partial<ActiveGrant> | null
      if (
        value !== null &&
        typeof value.reader === 'string' &&
        typeof value.server === 'string' &&
        typeof value.id === 'string'
      )
        return { reader: value.reader, server: value.server, id: value.id }
    } catch {
      // An invalid or unavailable grant cannot authorize writes.
    }
    return null
  }

  function active(): ActiveGrant | null {
    const saved = grant()
    return saved !== null &&
      saved.server === server &&
      saved.reader === auth.outboxReader.peek() &&
      auth.ownsOutboxReader(saved.reader)
      ? saved
      : null
  }

  function purgeInactive(): Promise<void> {
    return db.transact((saved) => ({
      value: undefined,
      ...(saved !== undefined && saved.grant !== grant()?.id && { save: null }),
    }))
  }

  function disable(): Promise<void> {
    // Remove permission before opening a transaction. Other tabs check it
    // inside their write transaction, so a late callback cannot recreate data.
    if (grant()?.reader === previousReader) {
      storage.removeItem(GRANT_KEY)
      purgeRequired = true
    }
    grantId.value = undefined
    return purgeRequired
      ? purgeInactive().then(() => {
          purgeRequired = false
        })
      : Promise.resolve()
  }

  function syncGrant(): void {
    const saved = grant()
    if (saved !== null && !auth.ownsOutboxReader(saved.reader))
      storage.removeItem(GRANT_KEY)
    const current = active()
    grantId.value = current?.id
    if (current === null) void purgeInactive().catch(() => {})
  }

  effect(() => {
    const reader = auth.outboxReader.value
    if (reader !== previousReader) {
      void disable().catch(() => {})
      previousReader = reader
    }
    syncGrant()
  })
  // The outbox is owned by the service graph, for the document's lifetime.
  globalThis.addEventListener?.('storage', syncGrant)

  function alter<T>(
    id: string,
    unavailable: T,
    change: (entries: OutboxEntry[]) => { value: T; entries?: OutboxEntry[] },
  ): Promise<T> {
    return db.transact((saved) => {
      if (active()?.id !== id) return { value: unavailable }
      const current = saved?.grant === id ? saved.entries : []
      const { value, entries } = change(current)
      if (entries === undefined) return { value }
      if (
        entries.length > ENTRY_LIMIT ||
        new TextEncoder().encode(JSON.stringify(entries)).length > BYTE_LIMIT
      )
        throw new Error('Outbox capacity reached')
      return { value, save: { grant: id, entries } }
    })
  }

  function replace(
    ticket: OutboxTicket,
    change: (entry: OutboxEntry) => OutboxEntry | null | undefined,
  ): Promise<boolean> {
    return alter(ticket.grant, false, (entries) => {
      const previous = entries.find(
        (entry) => entry.id === ticket.id && entry.attempt === ticket.attempt,
      )
      if (previous === undefined) return { value: false }
      const next = change(previous)
      if (next === undefined) return { value: false }
      return {
        value: true,
        entries:
          next === null
            ? entries.filter((entry) => entry !== previous)
            : entries.map((entry) => (entry === previous ? next : entry)),
      }
    })
  }

  // Acquire before saving, including for a job waiting its turn in a batch.
  // The document owns the lock, so closing it makes the entry recoverable.
  async function acquireAttempt(id: string): Promise<(() => void) | null> {
    if (activeAttempts.has(id)) return null
    activeAttempts.add(id)
    if (locks === undefined)
      return () => {
        activeAttempts.delete(id)
      }
    return new Promise((resolve, reject) => {
      void locks
        .request(attemptLock(id), { ifAvailable: true }, (lock) => {
          if (lock === null) {
            activeAttempts.delete(id)
            resolve(null)
            return
          }
          return new Promise<void>((unlock) =>
            resolve(() => {
              activeAttempts.delete(id)
              unlock()
            }),
          )
        })
        .catch((error: unknown) => {
          activeAttempts.delete(id)
          reject(error)
        })
    })
  }

  return {
    enabled,
    onGrantChange: (callback: () => void) => grantId.subscribe(callback),
    changes,
    available: auth.outboxReader,
    async setEnabled(on: boolean): Promise<void> {
      if (!on) return disable()
      const reader = auth.outboxReader.peek()
      if (reader === null || !auth.ownsOutboxReader(reader))
        throw new Error('Recovery needs a remembered sign-in')
      if (active() !== null) return
      // On iOS the newly assigned reader must reach the Keychain too.
      await settleAuth?.()
      // Report storage denial while the user is enabling recovery.
      await db.transact(() => ({ value: undefined }))
      if (auth.outboxReader.peek() !== reader || !auth.ownsOutboxReader(reader))
        throw new Error('The sign-in changed')
      if (active() === null)
        storage.setItem(
          GRANT_KEY,
          JSON.stringify({ reader, server, id: randomId() }),
        )
      await purgeInactive()
      syncGrant()
    },
    disable,
    async forgetAccount(accountId: string) {
      const id = active()?.id
      if (id === undefined) return
      try {
        await alter(id, undefined, (entries) => ({
          value: undefined,
          entries: entries.filter((entry) => entry.accountId !== accountId),
        }))
        changes.value = changes.peek() + 1
      } catch {
        // If selective cleanup fails, revoke all access before attempting a
        // full wipe. A later open can retry deleting the inactive envelope.
        await disable()
      }
    },
    async add(entries: OutboxEntry[]): Promise<OutboxTicket[]> {
      const current = active()
      if (current === null) throw new Error('Outbox permission changed')
      const { id, reader } = current
      const saved = await alter(id, false, (existing) => ({
        value: true,
        entries: [...existing, ...entries],
      }))
      if (!saved) throw new Error('Outbox permission changed')
      changes.value = changes.peek() + 1
      return entries.map((entry) => ({
        grant: id,
        reader,
        id: entry.id,
        attempt: entry.attempt,
      }))
    },
    async read(
      accountId: string,
      roomId: string,
      threadRoot: string | undefined,
    ) {
      const current = active()
      if (current === null) return []
      const { id, reader } = current
      return alter(id, [], (entries) => ({
        value: entries
          .filter(
            (entry) =>
              entry.accountId === accountId &&
              entry.roomId === roomId &&
              entry.threadRoot === threadRoot,
          )
          .map((entry) => ({
            entry,
            ticket: { grant: id, reader, id: entry.id, attempt: entry.attempt },
          })),
      }))
    },
    async readEntry(ticket: OutboxTicket): Promise<OutboxEntry | undefined> {
      return alter<OutboxEntry | undefined>(
        ticket.grant,
        undefined,
        (entries) => ({
          value: entries.find(
            (entry) =>
              entry.id === ticket.id && entry.attempt === ticket.attempt,
          ),
        }),
      )
    },
    acquireAttempt,
    async withAttempt(
      id: string,
      work: () => Promise<boolean>,
    ): Promise<boolean> {
      const release = await acquireAttempt(id)
      if (release === null) return false
      try {
        return await work()
      } finally {
        release()
      }
    },
    async isAttemptRunning(id: string): Promise<boolean> {
      if (activeAttempts.has(id)) return true
      const held = (await locks?.query())?.held
      return held?.some(({ name }) => name === attemptLock(id)) === true
    },
    async threadRoots(accountId: string, roomId: string): Promise<string[]> {
      const id = active()?.id
      if (id === undefined) return []
      return alter(id, [], (entries) => ({
        value: [
          ...new Set(
            entries.flatMap((entry) =>
              entry.accountId === accountId &&
              entry.roomId === roomId &&
              entry.threadRoot !== undefined &&
              entry.phase !== 'sent'
                ? [entry.threadRoot]
                : [],
            ),
          ),
        ],
      }))
    },
    isActive: (ticket: OutboxTicket) => active()?.id === ticket.grant,
    recoveryRevoked: (ticket: OutboxTicket) =>
      active()?.id !== ticket.grant &&
      auth.outboxReader.peek() === ticket.reader &&
      auth.ownsOutboxReader(ticket.reader),
    replace,
    async remove(ticket: OutboxTicket) {
      const removed = await replace(ticket, () => null)
      if (removed) changes.value = changes.peek() + 1
      return removed
    },
  }
}
