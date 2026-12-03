import { useMemo, useRef, useState } from 'preact/hooks'
import { useServices } from '../services'
import type { InviteDto } from '../stores/invites'
import { roomTitle } from '../stores/room-list'
import {
  browseExpiry,
  type BrowseLink,
  type SpaceBrowseStore,
} from '../stores/space-browse'
import {
  crawlPaused,
  crawlRetryable,
  type SpaceHierarchyChildDto,
} from '../stores/space-hierarchy'
import { compareSiblings } from '../stores/space-graph'
import { crawlProgressShown } from './room-details-format'

export type BrowseEntry =
  | { kind: 'accept'; invite: InviteDto }
  | { kind: 'join' | 'knock'; via: readonly string[] }

// The server returns paths at most this many links from the joined root (ADR 0128).
const MAX_BROWSE_DEPTH = 3

// The server can start returning this optional field before or after this
// client ships. Check the wire value and keep the older direct-child fallback.
function advertisedVia(link: BrowseLink): readonly string[] | undefined {
  const via = 'via' in link ? link.via : undefined
  if (
    Array.isArray(via) &&
    via.length > 0 &&
    via.every((server) => typeof server === 'string' && server.length > 0)
  ) {
    return via
  }
  return undefined
}

export interface BrowseDestination {
  roomId: string
  label: string
  discovered: BrowseLink['discovered']
}

export function SpaceBrowsePanel({
  accountId,
  roomId,
  rootTitle,
  browse,
  directChildren,
  standalone = false,
  knockNotice,
  onOpen,
  onEntry,
}: {
  accountId: string
  roomId: string
  rootTitle: string
  browse: SpaceBrowseStore
  directChildren?: readonly SpaceHierarchyChildDto[]
  standalone?: boolean
  knockNotice: string | null
  onOpen: (roomId: string) => void
  onEntry: (
    destination: BrowseDestination,
    action: BrowseEntry,
    opener: HTMLButtonElement,
  ) => void
}) {
  const { rooms, invites } = useServices()
  const stored = browse.state.value
  const view =
    stored?.target.accountId === accountId && stored.target.roomId === roomId
      ? stored
      : null
  const [path, setPath] = useState<readonly string[]>([])
  const moveFocus = useRef(false)

  const focusOnNavigation = (node: HTMLElement | null) => {
    if (node === null || !moveFocus.current) return
    moveFocus.current = false
    node.focus()
  }

  function navigate(next: readonly string[]) {
    moveFocus.current = true
    setPath(next)
  }
  const catalog = rooms.rooms.value
  const titles = rooms.titles.value
  const inviteList = invites.invites.value
  const joinedRooms = useMemo(() => {
    return new Map(
      catalog
        .filter((room) => room.account_id === accountId)
        .map((room) => [room.room_id, room]),
    )
  }, [accountId, catalog])
  const invitedRooms = useMemo(() => {
    return new Map(
      inviteList
        .filter((invite) => invite.account_id === accountId)
        .map((invite) => [invite.room_id, invite]),
    )
  }, [accountId, inviteList])
  const links = view?.links
  const branches = useMemo(() => {
    const children = new Map<string, BrowseLink[]>()
    for (const link of links ?? []) {
      const siblings = children.get(link.parent_room_id) ?? []
      siblings.push(link)
      children.set(link.parent_room_id, siblings)
    }
    for (const siblings of children.values()) siblings.sort(compareSiblings)
    return children
  }, [links])

  function start() {
    if (view === null) moveFocus.current = true
    browse.start({ accountId, roomId })
    void invites.ensureLoaded()
  }

  if (view === null) {
    if (standalone) return <p role="status">Starting nested browse…</p>
    return (
      <section class="room-info-section" aria-label="Nested space browser">
        <button
          type="button"
          class="ghost"
          onClick={start}
          ref={focusOnNavigation}
        >
          Browse subspaces
        </button>
      </section>
    )
  }

  if (view.unsupported) {
    return (
      <p class="muted" role="status">
        Nested browsing is unavailable on this Axon server.
      </p>
    )
  }

  function describe(link: BrowseLink): BrowseDestination {
    const child = joinedRooms.get(link.child_room_id)
    const invite = invitedRooms.get(link.child_room_id)
    return {
      roomId: link.child_room_id,
      label:
        (child === undefined ? null : roomTitle(child, titles)) ||
        invite?.name ||
        link.discovered?.name ||
        link.discovered?.canonical_alias ||
        link.child_room_id,
      discovered: link.discovered,
    }
  }

  function isSpace(link: BrowseLink) {
    return (
      (joinedRooms.get(link.child_room_id)?.room_type ??
        link.discovered?.room_type) === 'm.space' ||
      branches.has(link.child_room_id)
    )
  }

  // A frame can remove a link, so keep only the part of the breadcrumb still
  // attached to this root. The path also prevents back-links from trapping us.
  const trail = [{ roomId, label: rootTitle }]
  for (const child of path) {
    const link = branches
      .get(trail[trail.length - 1].roomId)
      ?.find((link) => link.child_room_id === child)
    if (link === undefined || !isSpace(link)) break
    trail.push(describe(link))
  }
  const current = trail[trail.length - 1].roomId
  const children = (branches.get(current) ?? []).filter(
    (link) => !trail.some((step) => step.roomId === link.child_room_id),
  )
  const discovery = view.discovery
  const expiry = browseExpiry(discovery)
  const expired = expiry !== null && expiry <= view.now
  const acquiring =
    discovery?.state === 'queued' || discovery?.state === 'running'
  const retryAt = discovery?.next_attempt_at ?? 0
  const waiting = retryAt > view.now
  const paused = discovery !== null && crawlPaused(discovery)
  const retryable = discovery !== null && crawlRetryable(discovery)
  const canRequest =
    expired || paused || retryable || discovery?.outcome === null
  const formatTime = (ts: number) => new Date(ts).toLocaleString()
  let status = null
  if (
    view.busy === 'start' ||
    (discovery === null && view.busy === 'refresh')
  ) {
    status = 'Starting nested browse…'
  } else if (expired && !acquiring) {
    status = 'Browse results expired.'
  } else if (paused) {
    status = 'Browse paused.'
  } else if (retryable) {
    status = waiting
      ? `Couldn't look up rooms. Try again after ${formatTime(retryAt)}.`
      : "Couldn't look up rooms. You can retry the browse."
  } else if (discovery !== null) {
    status = crawlProgressShown(discovery, formatTime)
  }

  return (
    <section class="room-info-section" aria-label="Nested space browser">
      <div class="space-browse-actions">
        {canRequest && !acquiring && view.error === null && (
          <button
            type="button"
            class="ghost"
            disabled={view.busy !== null || waiting}
            onClick={start}
          >
            {paused && !expired ? 'Resume browse' : 'Browse again'}
          </button>
        )}
        {!standalone && (
          <button
            type="button"
            class="ghost"
            onClick={() => {
              navigate([])
              browse.close()
            }}
          >
            Close browse
          </button>
        )}
      </div>
      {status !== null && (
        <p class="muted" role="status">
          {status}
        </p>
      )}
      {knockNotice !== null && <p role="status">{knockNotice}</p>}
      {view.error !== null && (
        <div class="room-state-children-status" role="alert">
          <p class="error">
            Could not load nested browse results. {view.error.message}
          </p>
          <button type="button" class="ghost" onClick={browse.retry}>
            Retry browse
          </button>
        </div>
      )}
      <nav aria-label="Space path">
        <ol class="space-browse-trail">
          {trail.map((step, index) => (
            <li key={step.roomId}>
              {index === trail.length - 1 ? (
                <span aria-current="page" tabIndex={-1} ref={focusOnNavigation}>
                  {step.label}
                </span>
              ) : (
                <button
                  type="button"
                  class="ghost"
                  onClick={() => navigate(path.slice(0, index))}
                >
                  {step.label}
                </button>
              )}
            </li>
          ))}
        </ol>
      </nav>
      {children.length > 0 ? (
        <ul class="room-state-links">
          {children.map((link) => {
            const destination = describe(link)
            const nested = isSpace(link)
            const depthLimited = nested && trail.length >= MAX_BROWSE_DEPTH
            const joined = link.joined || joinedRooms.has(destination.roomId)
            const invite = joined
              ? undefined
              : invitedRooms.get(destination.roomId)
            const joinRule = link.discovered?.join_rule
            const canJoin =
              joinRule == null ||
              ['public', 'restricted', 'knock_restricted'].includes(joinRule)
            const canKnock =
              joinRule === 'knock' || joinRule === 'knock_restricted'
            const canBrowse = nested && !depthLimited
            const inviteRequired =
              !joined && invite === undefined && !canJoin && !canKnock
            const via =
              advertisedVia(link) ??
              (current === roomId
                ? directChildren?.find(
                    (child) => child.room_id === destination.roomId,
                  )?.via
                : undefined) ??
              []
            return (
              <li key={destination.roomId} class="space-browse-child">
                <div class="space-browse-name">
                  <div>{destination.label}</div>
                  {(inviteRequired || depthLimited) && (
                    <small class="muted">
                      {inviteRequired && 'Invite required'}
                      {inviteRequired && depthLimited && ' · '}
                      {depthLimited && 'Browse depth limit reached'}
                    </small>
                  )}
                </div>
                {(canBrowse || !inviteRequired) && (
                  <div class="space-browse-actions">
                    {canBrowse && (
                      <button
                        type="button"
                        class="ghost"
                        aria-label={`Browse ${destination.label}`}
                        onClick={() =>
                          navigate([
                            ...trail.slice(1).map((step) => step.roomId),
                            destination.roomId,
                          ])
                        }
                      >
                        Browse
                      </button>
                    )}
                    {joined ? (
                      <button
                        type="button"
                        class="ghost"
                        aria-label={`Open ${destination.label}`}
                        onClick={() => onOpen(destination.roomId)}
                      >
                        Open
                      </button>
                    ) : invite !== undefined ? (
                      <button
                        type="button"
                        class="ghost"
                        aria-label={`Accept invite to ${destination.label}`}
                        onClick={(event) =>
                          onEntry(
                            destination,
                            { kind: 'accept', invite },
                            event.currentTarget,
                          )
                        }
                      >
                        Accept invite
                      </button>
                    ) : (
                      <>
                        {canJoin && (
                          <button
                            type="button"
                            class="ghost"
                            aria-label={`Join ${destination.label}`}
                            onClick={(event) =>
                              onEntry(
                                destination,
                                { kind: 'join', via },
                                event.currentTarget,
                              )
                            }
                          >
                            Join
                          </button>
                        )}
                        {canKnock && (
                          <button
                            type="button"
                            class="ghost"
                            aria-label={`Knock on ${destination.label}`}
                            onClick={(event) =>
                              onEntry(
                                destination,
                                { kind: 'knock', via },
                                event.currentTarget,
                              )
                            }
                          >
                            Knock
                          </button>
                        )}
                      </>
                    )}
                  </div>
                )}
              </li>
            )
          })}
        </ul>
      ) : (
        discovery !== null &&
        !acquiring &&
        !expired &&
        view.busy === null &&
        view.error === null && (
          <p class="muted">
            {view.nextCursor === null
              ? 'No rooms were returned for this branch.'
              : 'No rooms for this branch in the loaded results.'}
          </p>
        )
      )}
      {view.nextCursor !== null && (
        <button
          type="button"
          class="ghost room-state-load-more"
          disabled={view.busy !== null}
          onClick={browse.loadMore}
        >
          {view.busy === 'more' ? 'Loading…' : 'Load more browse results'}
        </button>
      )}
    </section>
  )
}
