import type { ApiClient } from '../api/client'
import type { DeviceStateStore } from './device-state'
import { roomKey, type RoomDto } from './room-list'
import type { RoomsStore } from './rooms'
import type { ThreadUnreadEntry, ThreadUnreadStore } from './thread-unread'

/** Rooms per `POST /v1/rooms/read`: the server's cap. */
export const MARK_READ_BATCH_ROOMS = 100

/** What marking a set of rooms read came to. */
export interface MarkReadOutcome {
  marked: number
  /** Rooms whose badges are back, or were never sent. */
  failed: number
  /** The server has no `POST /v1/rooms/read` (it is older than ADR 0153). */
  unsupported: boolean
}

/**
 * Marks rooms read that the user cleared without opening them (ADR 0153): the
 * room list's button, and "Mark all as read" in Settings.
 *
 * The homeserver's receipt is what makes a clear last (#105), and the server
 * picks the event it names. This store does the rest: it clears the badges at
 * once, puts back those of a room that failed, and moves Axon's own read
 * markers for the rooms that succeeded.
 */
export interface MarkReadStore {
  /** Whether the room has anything unread, notifying or not. */
  isUnread(room: RoomDto): boolean
  /**
   * Mark the unread ones of `rooms` read. A receipt cannot be taken back, so
   * the caller has asked the user first, unless they turned that question off
   * (`settings.confirmMarkShownRead`). Never rejects. `null` when the session
   * ended before it finished.
   */
  markRoomsRead(rooms: readonly RoomDto[]): Promise<MarkReadOutcome | null>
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

export function roomCount(count: number): string {
  return count === 1 ? '1 room' : `${count} rooms`
}

export function createMarkReadStore({
  api,
  rooms,
  deviceState,
  threadUnread,
}: {
  api: ApiClient
  rooms: RoomsStore
  deviceState: DeviceStateStore
  threadUnread: ThreadUnreadStore
}): MarkReadStore {
  let session = new AbortController()

  function isUnread(room: RoomDto): boolean {
    const key = roomKey(room)
    return rooms.unreadCount(key) > 0 || rooms.unreadMessageCount(key) > 0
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
    for (const accountId of new Set(marked.map((room) => room.account_id))) {
      void deviceState.markRoomSummariesRead(accountId, marked).catch(() => {})
    }
  }

  async function markRoomsRead(
    requested: readonly RoomDto[],
  ): Promise<MarkReadOutcome | null> {
    const { signal } = session
    const unread = requested.filter(isUnread)
    const restore = rooms.clearUnreadCounts(unread)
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

  return {
    isUnread,
    markRoomsRead,
    resetSession() {
      session.abort()
      session = new AbortController()
    },
  }
}
