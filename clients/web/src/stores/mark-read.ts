import type { ApiClient } from '../api/client'
import {
  THREAD_READ_MARKERS_NAMESPACE,
  type DeviceStateStore,
} from './device-state'
import { roomKey, type RoomDto } from './room-list'
import type { RoomsStore } from './rooms'
import type { ThreadUnreadEntry, ThreadUnreadStore } from './thread-unread'
import type { ThreadSummaryDto } from './threads'

/** Rooms per `POST /v1/rooms/read`: the server's cap. */
export const MARK_READ_BATCH_ROOMS = 100

/** The longest one room's receipt is held back for its thread list. */
export const THREAD_READ_WAIT_MS = 5_000

/** What marking a set of rooms read came to. */
export interface MarkReadOutcome {
  marked: number
  /** Rooms whose badges are back, or were never sent. */
  failed: number
  /** The server has no `POST /v1/rooms/read` (it is older than ADR 0153). */
  unsupported: boolean
}

/**
 * What marking one room read came to. `threads_failed` is a room marked read
 * whose thread list or thread markers could not be read, so a thread may still
 * look unread here.
 */
export type MarkRoomReadResult =
  'read' | 'threads_failed' | 'failed' | 'unsupported'

/**
 * Marks rooms read that the user cleared without opening them (ADR 0153): the
 * room list's button and each row's menu, and "Mark all as read" in Settings.
 *
 * The homeserver's receipt is what makes a clear last (#105), and the server
 * picks the event it names. This store does the rest: it clears the badges at
 * once, puts back those of a room that failed, and moves Axon's own read
 * markers for the rooms that succeeded.
 */
export interface MarkReadStore {
  /**
   * Whether the room has anything unread, notifying or not. That includes an
   * unread thread this client lists: a room can have one with its counts at
   * zero, for example after the user posted in the room (#1671).
   */
  isUnread(room: RoomDto): boolean
  /**
   * Mark the unread ones of `rooms` read. A receipt cannot be taken back, so
   * the caller has asked the user first, unless they turned that question off
   * (`settings.confirmMarkShownRead`). Never rejects. `null` when the session
   * ended before it finished.
   */
  markRoomsRead(rooms: readonly RoomDto[]): Promise<MarkReadOutcome | null>
  /**
   * Mark everything in one room read, its threads included, for the user who
   * picked "Mark read" on it. Sent even when nothing here looks unread: the
   * unread threads this client knows of are only some of them. A call for a
   * room already being marked joins it. Never rejects. `null` when the session
   * ended before it finished.
   */
  markRoomRead(room: RoomDto): Promise<MarkRoomReadResult | null>
  /** The Axon session ended: send nothing more under the next one. */
  resetSession(): void
}

/** What to tell the user about an outcome. */
export function markReadMessage(outcome: MarkReadOutcome): {
  text: string
  failed: boolean
} {
  const { marked, failed, unsupported } = outcome
  if (unsupported) {
    return {
      text: 'This Axon server is too old to mark rooms as read. Update it and try again.',
      failed: true,
    }
  }
  if (marked === 0 && failed === 0) {
    // Read elsewhere while the question was open, so nothing was sent.
    return { text: 'Those rooms are already read.', failed: false }
  }
  if (failed === 0) {
    return { text: `Marked ${roomCount(marked)} as read`, failed: false }
  }
  return {
    text:
      marked === 0
        ? `Could not mark ${roomCount(failed)} as read. Try again.`
        : `Marked ${roomCount(marked)} as read, but ${failed} failed. Try again.`,
    failed: true,
  }
}

/** What to tell the user about one room's outcome. */
export function markRoomReadMessage(
  result: MarkRoomReadResult,
  title: string,
): { text: string; failed: boolean } {
  switch (result) {
    case 'read':
      return { text: `Marked ${title} as read`, failed: false }
    case 'threads_failed':
      return {
        text: `${title}: marked as read, but its threads may still show as unread. Try again.`,
        failed: true,
      }
    case 'failed':
      return {
        text: `${title}: could not mark as read. Try again.`,
        failed: true,
      }
    case 'unsupported':
      return markReadMessage({ marked: 0, failed: 1, unsupported: true })
  }
}

export function roomCount(count: number): string {
  return count === 1 ? '1 room' : `${count} rooms`
}

export function createMarkReadStore({
  api,
  rooms,
  deviceState,
  threadUnread,
  threadReadWaitMs = THREAD_READ_WAIT_MS,
}: {
  api: ApiClient
  rooms: RoomsStore
  deviceState: DeviceStateStore
  threadUnread: ThreadUnreadStore
  threadReadWaitMs?: number
}): MarkReadStore {
  let session = new AbortController()
  /** The rooms `markRoomRead` is busy with, by `roomKey`. */
  const marking = new Map<string, Promise<MarkRoomReadResult | null>>()

  function hasUnreadCounts(room: RoomDto): boolean {
    const key = roomKey(room)
    return rooms.unreadCount(key) > 0 || rooms.unreadMessageCount(key) > 0
  }

  function isUnread(room: RoomDto): boolean {
    return (
      hasUnreadCounts(room) ||
      threadUnread.hasUnreadInRoom(room.account_id, room.room_id)
    )
  }

  /**
   * One batch's keys that the server marked read, or why there are none.
   * `failed` is a request with no usable answer, so the next would fare no
   * better; a room that failed on its own is just not in the set.
   */
  async function send(
    batch: readonly RoomDto[],
    signal: AbortSignal,
  ): Promise<ReadonlySet<string> | 'failed' | 'unsupported'> {
    try {
      const { data, response } = await api.POST('/v1/rooms/read', {
        body: {
          rooms: batch.map(({ account_id, room_id }) => ({
            account_id,
            room_id,
          })),
        },
        signal,
      })
      if (data === undefined) {
        // An older server answers an unknown POST with 404, or 405 when its
        // bundled web client's GET-only fallback catches the path.
        return response.status === 404 || response.status === 405
          ? 'unsupported'
          : 'failed'
      }
      return new Set(
        data.data
          .filter((result) => typeof result.event_id === 'string')
          .map((result) => roomKey(result)),
      )
    } catch {
      return 'failed'
    }
  }

  /**
   * Move Axon's own read positions to match: the "new messages" line, and the
   * unread threads this client knows of, which the room's receipt covered.
   * Both stores keep a failed write and send it later.
   *
   * Both arguments are as of when the request was sent. The receipt may not
   * cover a message that arrived since then, and nobody has seen it: the room's
   * marker stays before it, and a thread with a newer reply stays unread.
   */
  function advanceMarkers(
    marked: readonly RoomDto[],
    threads: readonly ThreadUnreadEntry[],
  ): void {
    advanceListedThreads(marked, threads)
    advanceRoomMarkers(marked)
  }

  function advanceListedThreads(
    marked: readonly RoomDto[],
    threads: readonly ThreadUnreadEntry[],
  ): void {
    const keys = new Set(marked.map(roomKey))
    const latest = new Set(
      threadUnread.entries.peek().map((thread) => thread.latestEventId),
    )
    for (const thread of threads) {
      const { accountId, roomId, rootEventId, latestEventId, latestTs } = thread
      if (
        keys.has(roomKey({ account_id: accountId, room_id: roomId })) &&
        latest.has(latestEventId)
      ) {
        deviceState.advanceThreadReadMarker(
          accountId,
          roomId,
          rootEventId,
          latestEventId,
          latestTs,
        )
        threadUnread.markThreadRead(accountId, roomId, rootEventId)
      }
    }
  }

  function advanceRoomMarkers(marked: readonly RoomDto[]): void {
    for (const accountId of new Set(marked.map((room) => room.account_id))) {
      void deviceState.markRoomSummariesRead(accountId, marked).catch(() => {})
    }
  }

  async function markRoomsRead(
    requested: readonly RoomDto[],
  ): Promise<MarkReadOutcome | null> {
    const { signal } = session
    const unread = requested.filter(isUnread)
    // Only the rooms with counts, for the reason in `sendRoomRead`.
    const restore = rooms.clearUnreadCounts(unread.filter(hasUnreadCounts))
    const outcome = { marked: 0, failed: 0, unsupported: false }
    for (let at = 0; at < unread.length; at += MARK_READ_BATCH_ROOMS) {
      // Copies: the store patches the newest room's row in place when a message
      // arrives (`noteActivityRoom`).
      const batch = unread
        .slice(at, at + MARK_READ_BATCH_ROOMS)
        .map((room) => ({ ...room }))
      const threads = threadUnread.entries.peek()
      const answer = await send(batch, signal)
      if (signal.aborted) {
        return null
      }
      if (answer === 'failed' || answer === 'unsupported') {
        const rest = unread.slice(at)
        restore(rest)
        outcome.failed += rest.length
        outcome.unsupported = answer === 'unsupported'
        break
      }
      const marked = batch.filter((room) => answer.has(roomKey(room)))
      const failed = batch.filter((room) => !answer.has(roomKey(room)))
      advanceMarkers(marked, threads)
      restore(failed)
      outcome.marked += marked.length
      outcome.failed += failed.length
    }
    return outcome
  }

  /** The room's threads, or `null` when they could not be read in time. */
  async function roomThreads(
    { account_id, room_id }: RoomDto,
    signal: AbortSignal,
  ): Promise<readonly ThreadSummaryDto[] | null> {
    try {
      const { data } = await api.GET(
        '/v1/accounts/{account_id}/rooms/{room_id}/threads',
        {
          params: { path: { account_id, room_id } },
          signal: AbortSignal.any([
            signal,
            AbortSignal.timeout(threadReadWaitMs),
          ]),
        },
      )
      return data?.data ?? null
    } catch {
      return null
    }
  }

  /**
   * Move every thread's marker to its latest reply. A thread with no entry in
   * `threadUnread` still needs this: opening the room compares its latest reply
   * against its own marker, and would show it as unread again.
   *
   * `threads` was read before the receipt was sent, so the receipt covers every
   * reply in it. A thread whose unread entry names a reply that is neither in
   * `threads` nor in `sent` (the entries at the time of the click) has one that
   * arrived since, which nobody has seen, so it is left.
   */
  function advanceThreadMarkers(
    { account_id: accountId, room_id: roomId }: RoomDto,
    threads: readonly ThreadSummaryDto[],
    sent: readonly ThreadUnreadEntry[],
  ): void {
    const covered = new Set([
      ...sent.map((thread) => thread.latestEventId),
      ...threads.map((thread) => thread.latest_reply_event_id),
    ])
    const arrived = new Set(
      threadUnread.entries
        .peek()
        .filter(
          (thread) =>
            thread.accountId === accountId &&
            thread.roomId === roomId &&
            !covered.has(thread.latestEventId),
        )
        .map((thread) => thread.rootEventId),
    )
    for (const thread of threads) {
      const { root_event_id: rootEventId } = thread
      const latestEventId = thread.latest_reply_event_id ?? null
      const latestTs = thread.latest_reply_ts ?? null
      if (
        latestEventId === null ||
        latestTs === null ||
        arrived.has(rootEventId)
      ) {
        continue
      }
      deviceState.advanceThreadReadMarker(
        accountId,
        roomId,
        rootEventId,
        latestEventId,
        latestTs,
      )
      threadUnread.markThreadRead(accountId, roomId, rootEventId)
    }
  }

  async function sendRoomRead(
    requested: RoomDto,
  ): Promise<MarkRoomReadResult | null> {
    const { signal } = session
    // A copy, as in `markRoomsRead`.
    const room = { ...requested }
    // Nothing to clear is nothing to put back. A clear of zero counts would
    // also stop a request already in flight from restoring its badge.
    const restore = hasUnreadCounts(requested)
      ? rooms.clearUnreadCounts([requested])
      : () => {}
    const sent = threadUnread.entries.peek()
    // Before the receipt, so that the receipt covers every reply listed.
    const threads = await roomThreads(room, signal)
    if (signal.aborted) {
      return null
    }
    const answer = await send([room], signal)
    if (signal.aborted) {
      return null
    }
    if (typeof answer === 'string' || !answer.has(roomKey(room))) {
      restore([room])
      return answer === 'unsupported' ? 'unsupported' : 'failed'
    }
    advanceRoomMarkers([room])
    // The forward-only guard of a thread marker needs what other devices wrote.
    const hydrated = await deviceState.hydrateOrRetry(
      room.account_id,
      THREAD_READ_MARKERS_NAMESPACE,
    )
    if (signal.aborted) {
      return null
    }
    if (!hydrated) {
      return 'threads_failed'
    }
    advanceListedThreads([room], sent)
    if (threads === null) {
      return 'threads_failed'
    }
    advanceThreadMarkers(room, threads, sent)
    return 'read'
  }

  function markRoomRead(room: RoomDto): Promise<MarkRoomReadResult | null> {
    const key = roomKey(room)
    const running = marking.get(key)
    if (running !== undefined) {
      return running
    }
    const next = sendRoomRead(room).finally(() => {
      if (marking.get(key) === next) {
        marking.delete(key)
      }
    })
    marking.set(key, next)
    return next
  }

  return {
    isUnread,
    markRoomsRead,
    markRoomRead,
    resetSession() {
      session.abort()
      session = new AbortController()
      marking.clear()
    },
  }
}
