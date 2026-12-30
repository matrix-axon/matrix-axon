import { computed, signal } from '@preact/signals'
import { useCallback, useEffect, useMemo, useRef } from 'preact/hooks'
import {
  pollChange,
  roomDetailsChange,
  timelineEvent,
  timelineEventDecrypted,
} from '../api/frames'
import { isPollEnd, pollIdOf } from '../polls'
import { useServices } from '../services'
import { redactsEventId, type EventDto } from './timeline'

export interface PinnedMessages {
  events: readonly EventDto[] | null
  error: string | null
}

const LOADING: PinnedMessages = { events: null, error: null }
const MAX_PENDING_EVENT_IDS = 256

/** One snapshot for the active room's header, timeline, and information pane. */
export function usePinnedMessages(
  accountId: string,
  roomId: string,
  enabled: boolean,
  roomInfoOpen: boolean,
) {
  const { api, live } = useServices()
  const room = useMemo(() => {
    const snapshot = signal(LOADING)
    return {
      accountId,
      roomId,
      enabled,
      snapshot,
      hasMessages: computed(() => (snapshot.value.events?.length ?? 0) > 0),
    }
  }, [accountId, roomId, enabled])
  const activeRead = useRef<{ room: typeof room; refresh: () => void } | null>(
    null,
  )
  const refreshAfterDecryption = useCallback(() => {
    const read = activeRead.current
    if (read?.room !== room) return
    const events = room.snapshot.peek().events
    if (
      events === null ||
      events.some((pin) => pin.type === 'm.room.encrypted')
    ) {
      read.refresh()
    }
  }, [room])

  useEffect(() => {
    const { accountId, roomId, enabled, snapshot } = room
    if (!enabled) return
    const controller = new AbortController()
    const { signal } = controller
    let events: readonly EventDto[] | null = null
    let reading = false
    let invalidated = false
    const changedDuringRead = new Set<string>()
    /**
     * What changes this pin: its own event and, for the end of a poll, that
     * poll's result, which says whether the end counts. A pinned start shows
     * only its question, so votes must not read the pins again.
     */
    const shownBy = (pin: EventDto): (string | null)[] =>
      isPollEnd(pin) ? [pin.event_id, `poll ${pollIdOf(pin)}`] : [pin.event_id]
    let anyPinMayHaveChanged = false
    let editedPinMayHaveChanged = false

    const refresh = async () => {
      if (reading) {
        invalidated = true
        return
      }
      reading = true
      do {
        invalidated = false
        changedDuringRead.clear()
        anyPinMayHaveChanged = false
        editedPinMayHaveChanged = false
        const result = await api
          .GET('/v1/accounts/{account_id}/rooms/{room_id}/pinned', {
            params: { path: { account_id: accountId, room_id: roomId } },
            signal,
          })
          .catch(() => null)
        if (signal.aborted) return
        const data = result?.data
        if (data !== undefined) {
          events = data.data
          invalidated ||= events.some(
            (pin) =>
              anyPinMayHaveChanged ||
              shownBy(pin).some(
                (id) => id !== null && changedDuringRead.has(id),
              ) ||
              (editedPinMayHaveChanged && pin.edited),
          )
        }
        if (!invalidated) {
          snapshot.value = {
            events,
            error:
              data === undefined ? 'Could not load pinned messages.' : null,
          }
        }
      } while (invalidated)
      reading = false
    }

    const pinChanged = (eventId: string | null, redaction = false) => {
      // The read includes collapsed edits but does not identify their events.
      // Older room versions may also omit the redaction target in the frame.
      if (
        events?.some(
          (pin) =>
            shownBy(pin).includes(eventId) ||
            (redaction && (eventId === null || pin.edited)),
        )
      ) {
        void refresh()
      } else if (reading) {
        // The read may return a new pin. Compare the update against its result
        // before deciding whether a follow-up read is needed.
        if (
          eventId === null ||
          changedDuringRead.size >= MAX_PENDING_EVENT_IDS
        ) {
          anyPinMayHaveChanged = true
        } else {
          changedDuringRead.add(eventId)
          editedPinMayHaveChanged ||= redaction
        }
      }
    }

    const stopFrames = live.subscribe((frame) => {
      if (frame.accountId !== accountId) return
      const change = roomDetailsChange(frame)
      // The server emits this for both timeline state and supplementary sync.
      if (change?.roomId === roomId && change.sources.has('pinned')) {
        void refresh()
        return
      }
      const poll = pollChange(frame)
      if (poll !== null) {
        if (poll.roomId === roomId) pinChanged(`poll ${poll.eventId}`)
        return
      }
      const decrypted = timelineEventDecrypted(frame)
      if (decrypted?.roomId === roomId) {
        pinChanged(decrypted.eventId)
        return
      }
      const event = timelineEvent(frame)
      if (event?.room_id !== roomId) return
      if (event.type === 'm.room.pinned_events') return
      if (event.type === 'm.room.redaction') {
        pinChanged(redactsEventId(event), true)
        return
      }
      const relation = event.relates_to as
        { rel_type?: unknown; event_id?: unknown } | null | undefined
      if (
        relation?.rel_type === 'm.replace' &&
        typeof relation.event_id === 'string'
      ) {
        pinChanged(relation.event_id)
      } else if (events?.some((pin) => pin.event_id === event.event_id)) {
        void refresh()
      }
    })
    let lastReconnect = live.reconnects.peek()
    const stopReconnects = live.reconnects.subscribe((reconnects) => {
      if (reconnects === lastReconnect) return
      lastReconnect = reconnects
      void refresh()
    })
    void refresh()
    activeRead.current = { room, refresh: () => void refresh() }

    return () => {
      activeRead.current = null
      stopFrames()
      stopReconnects()
      controller.abort()
    }
  }, [api, live, room])
  useEffect(() => {
    if (roomInfoOpen) activeRead.current?.refresh()
  }, [roomInfoOpen])

  return {
    snapshot: room.snapshot,
    hasMessages: room.hasMessages,
    refreshAfterDecryption,
  }
}
