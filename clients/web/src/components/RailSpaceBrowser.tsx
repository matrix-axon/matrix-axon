import { effect, untracked } from '@preact/signals'
import { useLocation } from 'preact-iso'
import { useCallback, useEffect, useRef, useState } from 'preact/hooks'
import { apiErrorMessage } from '../api/client'
import { roomDetailsChange, timelineEvent } from '../api/frames'
import { localRoomHref } from '../matrix-to'
import { useServices } from '../services'
import { useShortcuts } from '../shortcuts'
import { roomTitle, type RoomDto } from '../stores/room-list'
import {
  appendPage,
  HIERARCHY_PAGE,
  listFromPage,
  rereadLimit,
  type HierarchyList,
} from '../stores/space-hierarchy'
import { BodyPortal } from './BodyPortal'
import { useLinkedRoomEntry } from './linked-room-entry'
import { spaceChildDisplay } from './room-details-format'
import { SpaceBrowsePanel } from './SpaceBrowsePanel'
import { useModalFocus } from './use-modal-focus'

interface DirectRead {
  controller: AbortController
  list: HierarchyList | null
  reading: boolean
  dirty: boolean
}

interface RailSpaceBrowserProps {
  space: RoomDto
  opener: HTMLButtonElement
  onClose: () => void
}

/** Open one space without replacing the currently displayed room. */
export function RailSpaceBrowser(props: RailSpaceBrowserProps) {
  return (
    <BodyPortal>
      <RailSpaceBrowserContent {...props} />
    </BodyPortal>
  )
}

function RailSpaceBrowserContent({
  space,
  opener,
  onClose,
}: RailSpaceBrowserProps) {
  const location = useLocation()
  const { api, rooms, invites, live, railSpaceBrowse: browse } = useServices()
  const { account_id: accountId, room_id: roomId } = space
  const title = roomTitle(space, rooms.titles.value)
  const [direct, setDirect] = useState<HierarchyList | null>(null)
  const [reading, setReading] = useState(false)
  const [readError, setReadError] = useState<{
    message: string
    more: boolean
  } | null>(null)
  const directRead = useRef<DirectRead | null>(null)

  function open(roomId: string) {
    location.route(localRoomHref(accountId, roomId, null))
    onClose()
  }
  const entry = useLinkedRoomEntry(accountId, roomId, browse, open)
  const { containerRef } = useModalFocus<HTMLDivElement>({
    restoreTo: () => opener,
    paused: entry.dialog !== null,
  })
  useShortcuts(
    {
      Escape: (event) => {
        if (entry.dialog !== null) return
        event.preventDefault()
        onClose()
      },
    },
    { whileTyping: true, capture: true },
  )

  const readDirect = useCallback(
    async (request: DirectRead, more = false) => {
      const { signal } = request.controller
      if (request.reading) {
        if (!more) request.dirty = true
        return
      }
      request.reading = true
      setReading(true)
      try {
        do {
          request.dirty = false
          const list = request.list
          if (more && list?.nextCursor == null) break
          setReadError(null)
          try {
            const { data, error } = await api.GET(
              '/v1/accounts/{account_id}/rooms/{room_id}/space/hierarchy',
              {
                params: {
                  path: { account_id: accountId, room_id: roomId },
                  query: {
                    limit: more ? HIERARCHY_PAGE : rereadLimit(list),
                    cursor: more ? (list?.nextCursor ?? undefined) : undefined,
                  },
                },
                signal,
              },
            )
            if (signal.aborted) return
            if (data === undefined) throw new Error(apiErrorMessage(error))
            request.list =
              more && list !== null
                ? appendPage(list, data.data)
                : listFromPage(data.data)
            setDirect(request.list)
          } catch (cause) {
            if (signal.aborted) return
            setReadError({
              message: cause instanceof Error ? cause.message : String(cause),
              more,
            })
          }
          more = false
        } while (request.dirty)
      } finally {
        request.reading = false
        if (!signal.aborted) setReading(false)
      }
    },
    [accountId, api, roomId],
  )

  useEffect(() => {
    const request: DirectRead = {
      controller: new AbortController(),
      list: null,
      reading: false,
      dirty: false,
    }
    directRead.current = request
    browse.start({ accountId, roomId })
    void invites.ensureLoaded()
    // The direct projection supplies routing hints and the older-server view.
    // Refresh the loaded head, within the hierarchy page limit, when the
    // root's links change or the connection may have missed a change.
    // Every read is local, including reconnects and explicit pagination.
    const stopFrames = live.subscribe((frame) => {
      if (frame.accountId !== accountId) return
      const event = timelineEvent(frame)
      const change = roomDetailsChange(frame)
      if (
        (event?.room_id === roomId && event.type === 'm.space.child') ||
        (change?.roomId === roomId && change.sources.has('space_hierarchy'))
      ) {
        void readDirect(request)
      }
    })
    let lastReconnect = live.reconnects.peek()
    const stopReconnects = effect(() => {
      const reconnect = live.reconnects.value
      if (reconnect === lastReconnect) return
      lastReconnect = reconnect
      untracked(() => void readDirect(request))
    })
    void readDirect(request)
    return () => {
      request.controller.abort()
      stopFrames()
      stopReconnects()
      directRead.current = null
      browse.close()
    }
  }, [accountId, roomId, browse, invites, live, readDirect])

  const unsupported = browse.state.value?.unsupported === true
  return (
    <>
      <div
        ref={containerRef}
        class="overlay rail-space-browser"
        role="dialog"
        aria-modal="true"
        aria-label={`Browse ${title}`}
      >
        <div class="overlay-panel" inert={entry.dialog !== null}>
          <div class="overlay-head">
            <h2>{title}</h2>
            <button type="button" class="ghost" onClick={onClose}>
              Close
            </button>
          </div>
          <SpaceBrowsePanel
            accountId={accountId}
            roomId={roomId}
            rootTitle={title}
            browse={browse}
            directChildren={direct?.children}
            standalone
            knockNotice={entry.knockNotice}
            onOpen={open}
            onEntry={(destination, action, opener) =>
              entry.request({ ...destination, action }, opener)
            }
          />
          {unsupported && (
            <section class="room-info-section" aria-label="Direct children">
              {direct !== null && (
                <ul class="room-state-links">
                  {direct.children.map((child) => {
                    const label = spaceChildDisplay(
                      child,
                      direct.discovery,
                    ).name
                    return (
                      <li class="room-state-child" key={child.room_id}>
                        <button
                          type="button"
                          class="ghost"
                          onClick={() =>
                            child.joined ||
                            rooms.rooms
                              .peek()
                              .some(
                                (room) =>
                                  room.account_id === accountId &&
                                  room.room_id === child.room_id,
                              )
                              ? open(child.room_id)
                              : entry.request({
                                  roomId: child.room_id,
                                  label,
                                  via: child.via,
                                  discovered: child.discovered,
                                  previewed: true,
                                })
                          }
                        >
                          {label}
                        </button>
                      </li>
                    )
                  })}
                </ul>
              )}
              {direct?.children.length === 0 && <p>No direct children.</p>}
              {reading && <p role="status">Loading direct children…</p>}
              {readError !== null && (
                <p role="alert">
                  Could not load direct children. {readError.message}
                </p>
              )}
              {entry.directError !== null && (
                <p role="alert">{entry.directError}</p>
              )}
              {(readError !== null || direct?.nextCursor != null) && (
                <button
                  type="button"
                  class="ghost"
                  disabled={reading}
                  onClick={() => {
                    const request = directRead.current
                    if (request !== null)
                      void readDirect(request, readError?.more ?? true)
                  }}
                >
                  {readError === null ? 'Load more direct children' : 'Retry'}
                </button>
              )}
            </section>
          )}
        </div>
      </div>
      {entry.dialog}
    </>
  )
}
