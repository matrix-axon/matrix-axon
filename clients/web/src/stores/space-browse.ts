import { effect, signal, untracked } from '@preact/signals'
import { apiErrorMessage, type ApiClient } from '../api/client'
import { roomDetailsChange, timelineEvent } from '../api/frames'
import type { components } from '../api/schema'
import type { LiveConnection } from './live-connection'

export type BrowseLink = components['schemas']['SpaceBrowseLinkDto']
export type SpaceBrowseStore = ReturnType<typeof createSpaceBrowseStore>
type BrowsePage = components['schemas']['SpaceBrowsePageDto']
type Discovery = BrowsePage['discovery']
type Operation = 'start' | 'refresh' | 'more'

interface BrowseTarget {
  accountId: string
  roomId: string
}

interface BrowseError {
  operation: Operation
  message: string
}

const BROWSE_ROUTE = '/v1/accounts/{account_id}/rooms/{room_id}/space/browse'
const PAGE_SIZE = 50
// ADR 0128 decision 12. An in-progress crawl can have links before its
// discovery status reports an expiry, and joined links carry no summary.
const RESULT_TTL_MS = 6 * 60 * 60 * 1000

export function browseExpiry(discovery: Discovery | null): number | null {
  if (discovery === null) return null
  return (
    discovery.expires_at ??
    (discovery.started_at == null ? null : discovery.started_at + RESULT_TTL_MS)
  )
}

class BrowseUnsupported extends Error {}

interface BrowseSession {
  target: BrowseTarget
  controller: AbortController
  rerun: boolean
  pageCount: number
  cursors: Set<string>
  stopWatching: () => void
  clockTimer: ReturnType<typeof setTimeout> | undefined
}

interface BrowseState {
  target: BrowseTarget
  links: readonly BrowseLink[]
  nextCursor: string | null
  discovery: Discovery | null
  busy: Operation | null
  error: BrowseError | null
  unsupported: boolean
  now: number
}

/**
 * An open browse from Room Information or the space rail, scoped to its account and joined root.
 * Only a user action sends POST. Invalidation during a read queues one
 * reread from page one. Replay only pages the user has already loaded.
 */
export function createSpaceBrowseStore(api: ApiClient, live: LiveConnection) {
  const state = signal<BrowseState | null>(null)
  let session: BrowseSession | null = null

  function close(): void {
    const owner = session
    if (owner === null) return
    session = null
    owner.controller.abort()
    owner.stopWatching()
    clearTimeout(owner.clockTimer)
    state.value = null
  }

  function retain(target: BrowseTarget | null): void {
    if (
      session !== null &&
      (session.target.accountId !== target?.accountId ||
        session.target.roomId !== target.roomId)
    ) {
      close()
    }
  }

  function updateClock(owner: BrowseSession): void {
    const current = state.peek()
    if (session !== owner || current === null) return
    const now = Date.now()
    const expiry = browseExpiry(current.discovery)
    const expired = expiry !== null && expiry <= now
    state.value = {
      ...current,
      now,
      links: expired ? [] : current.links,
      nextCursor: expired ? null : current.nextCursor,
    }
    clearTimeout(owner.clockTimer)
    const next = Math.min(
      ...[expiry, current.discovery?.next_attempt_at].filter(
        (deadline): deadline is number => deadline != null && deadline > now,
      ),
    )
    if (Number.isFinite(next)) {
      owner.clockTimer = setTimeout(() => updateClock(owner), next - now)
    }
  }

  async function run(
    owner: BrowseSession,
    operation: Operation,
  ): Promise<void> {
    const current = state.peek()
    if (session !== owner || current === null || current.unsupported) return
    if (current.busy !== null) {
      if (operation === 'refresh') owner.rerun = true
      return
    }
    if (operation === 'more' && current.nextCursor === null) return
    state.value = { ...current, busy: operation, error: null }
    let failedOperation = operation
    const path = {
      account_id: owner.target.accountId,
      room_id: owner.target.roomId,
    }
    const signal = owner.controller.signal
    const readPage = (cursor: string | null, limit = PAGE_SIZE) =>
      api.GET(BROWSE_ROUTE, {
        params: { path, query: { limit, cursor: cursor ?? undefined } },
        signal,
      })
    try {
      if (operation === 'start') {
        const { response, data, error } = await api.POST(BROWSE_ROUTE, {
          params: { path },
          signal,
        })
        if (response.status === 405) throw new BrowseUnsupported()
        if (response.status === 404) {
          // The POST also returns 404 for an ineligible root. The local GET
          // returns an empty page for that root, so it can check route support.
          const probe = await readPage(null, 1)
          if (session !== owner) return
          if (probe.response.status === 404 || probe.response.status === 405)
            throw new BrowseUnsupported()
        }
        if (data === undefined) throw new Error(apiErrorMessage(error))
        failedOperation = 'refresh'
      }

      // An invalidation during POST is covered by the first GET. A frame that
      // lands during a GET or between pages demands a new walk.
      if (session !== owner) return
      owner.rerun = false
      const more = operation === 'more'
      let cursor = more ? current.nextCursor : null
      const cursors = more ? new Set(owner.cursors) : new Set<string>()
      const links = new Map<string, BrowseLink>()
      if (more) {
        for (const link of current.links) links.set(linkKey(link), link)
      }
      const pages = more ? 1 : Math.max(owner.pageCount, 1)
      let pagesRead = 0
      let discovery: Discovery | null = null
      let generationChanged = false
      do {
        const { response, data, error } = await readPage(cursor)
        if (session !== owner) return
        if (
          cursor === null &&
          (response.status === 404 || response.status === 405)
        ) {
          throw new BrowseUnsupported()
        }
        if (data === undefined) throw new Error(apiErrorMessage(error))
        const status = data.data.discovery
        // Pages are keyed by link IDs, so cursors can cross generations.
        // A new generation needs a head read before any links can be appended.
        const previousStatus = more ? current.discovery : discovery
        if (
          previousStatus !== null &&
          (status.started_at !== previousStatus.started_at ||
            (previousStatus.rooms_cached > 0 && status.rooms_cached === 0))
        ) {
          generationChanged = true
          break
        }
        discovery ??= status
        for (const link of data.data.links) links.set(linkKey(link), link)
        cursor = data.data.next_cursor ?? null
        if (cursor !== null) {
          if (cursors.has(cursor))
            throw new Error('Repeated browse page cursor')
          cursors.add(cursor)
        }
        pagesRead += 1
      } while (cursor !== null && pagesRead < pages)

      if (generationChanged) {
        if (more) owner.pageCount += 1
        owner.rerun = true
      } else {
        // Show the completed pages while the queued refresh runs. Invalidation
        // can outpace a walk, so waiting for a quiet walk can hide all results.
        owner.pageCount = more ? owner.pageCount + 1 : pagesRead
        owner.cursors = cursors
        state.value = {
          ...current,
          links: [...links.values()],
          nextCursor: cursor,
          discovery,
          busy: null,
          error: null,
        }
        updateClock(owner)
      }
    } catch (error) {
      if (session !== owner) return
      const unsupported = error instanceof BrowseUnsupported
      const latest = state.peek()
      if (latest === null) return
      state.value = {
        ...latest,
        unsupported,
        error: unsupported
          ? null
          : {
              operation: failedOperation,
              message: error instanceof Error ? error.message : String(error),
            },
      }
    }
    const latest = state.peek()
    if (session !== owner || latest === null) return
    if (latest.busy !== null) state.value = { ...latest, busy: null }
    if (owner.rerun && failedOperation !== 'start') void run(owner, 'refresh')
  }

  function start(target: BrowseTarget): void {
    retain(target)
    if (session !== null) {
      void run(session, 'start')
      return
    }
    const owner: BrowseSession = {
      target,
      controller: new AbortController(),
      rerun: false,
      pageCount: 0,
      cursors: new Set(),
      stopWatching: () => {},
      clockTimer: undefined,
    }
    session = owner
    const stopFrames = live.subscribe((frame) => {
      if (frame.accountId !== target.accountId) return
      const change = roomDetailsChange(frame)
      const event = timelineEvent(frame)
      if (
        change?.sources.has('space_graph') ||
        (change?.roomId === target.roomId &&
          change.sources.has('space_browse')) ||
        (event?.type === 'm.space.child' &&
          (event.room_id === target.roomId ||
            state
              .peek()
              ?.links.some((link) => link.child_room_id === event.room_id)))
      ) {
        void run(owner, 'refresh')
      }
    })
    let lastReconnect = live.reconnects.peek()
    const stopReconnects = effect(() => {
      const reconnect = live.reconnects.value
      if (reconnect === lastReconnect) return
      lastReconnect = reconnect
      untracked(() => void run(owner, 'refresh'))
    })
    const checkClock = () => updateClock(owner)
    document.addEventListener('visibilitychange', checkClock)
    owner.stopWatching = () => {
      stopFrames()
      stopReconnects()
      document.removeEventListener('visibilitychange', checkClock)
    }
    state.value = {
      target,
      links: [],
      nextCursor: null,
      discovery: null,
      busy: null,
      error: null,
      unsupported: false,
      now: Date.now(),
    }
    void run(owner, 'start')
  }

  return {
    state,
    start,
    close,
    retain,
    loadMore: () => {
      if (session !== null) void run(session, 'more')
    },
    retry: () => {
      const operation = state.peek()?.error?.operation
      if (session !== null && operation !== undefined)
        void run(session, operation)
    },
  }
}

function linkKey(link: BrowseLink): string {
  return `${link.parent_room_id}\0${link.child_room_id}`
}
