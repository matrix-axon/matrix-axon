import { useLocation } from 'preact-iso'
import { useCallback, useEffect, useRef, useState } from 'preact/hooks'
import { apiErrorMessage } from '../api/client'
import { localRoomHref } from '../matrix-to'
import { useServices } from '../services'
import { useShortcuts } from '../shortcuts'
import { roomTitle, type RoomDto } from '../stores/room-list'
import {
  appendPage,
  HIERARCHY_PAGE,
  listFromPage,
  type HierarchyList,
} from '../stores/space-hierarchy'
import { BodyPortal } from './BodyPortal'
import { useLinkedRoomEntry } from './linked-room-entry'
import { spaceChildDisplay } from './room-details-format'
import { SpaceBrowsePanel } from './SpaceBrowsePanel'
import { useModalFocus } from './use-modal-focus'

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
  const { api, rooms, invites, railSpaceBrowse: browse } = useServices()
  const { account_id: accountId, room_id: roomId } = space
  const title = roomTitle(space, rooms.titles.value)
  const [direct, setDirect] = useState<HierarchyList | null>(null)
  const [reading, setReading] = useState(false)
  const [readError, setReadError] = useState<string | null>(null)
  const controller = useRef<AbortController | null>(null)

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
    async (signal: AbortSignal, cursor?: string) => {
      setReading(true)
      setReadError(null)
      try {
        const { data, error } = await api.GET(
          '/v1/accounts/{account_id}/rooms/{room_id}/space/hierarchy',
          {
            params: {
              path: { account_id: accountId, room_id: roomId },
              query: { limit: HIERARCHY_PAGE, cursor },
            },
            signal,
          },
        )
        if (signal.aborted) return
        if (data === undefined) throw new Error(apiErrorMessage(error))
        setDirect((list) =>
          list === null || cursor === undefined
            ? listFromPage(data.data)
            : appendPage(list, data.data),
        )
      } catch (cause) {
        if (!signal.aborted) {
          setReadError(cause instanceof Error ? cause.message : String(cause))
        }
      } finally {
        if (!signal.aborted) setReading(false)
      }
    },
    [accountId, api, roomId],
  )

  useEffect(() => {
    const request = new AbortController()
    controller.current = request
    browse.start({ accountId, roomId })
    void invites.ensureLoaded()
    // The direct projection supplies routing hints and the older-server view.
    // This read stays local, as the rail only starts one explicit nested browse.
    void readDirect(request.signal)
    return () => {
      request.abort()
      controller.current = null
      browse.close()
    }
  }, [accountId, roomId, browse, invites, readDirect])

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
                <p role="alert">Could not load direct children. {readError}</p>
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
                    const signal = controller.current?.signal
                    if (signal !== undefined)
                      void readDirect(signal, direct?.nextCursor ?? undefined)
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
