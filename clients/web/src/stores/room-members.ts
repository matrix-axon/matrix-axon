import { effect, signal, type ReadonlySignal } from '@preact/signals'
import { apiErrorMessage, type ApiClient } from '../api/client'
import { roomDetailsChange } from '../api/frames'
import type { components } from '../api/schema'
import type { LiveConnection } from './live-connection'
import { roomDetailsKey } from './room-details'

type MemberPage = components['schemas']['MemberPage']
type PageMember = components['schemas']['PageMember']

const PAGE_SIZE = 50
const BULK_PAGE_SIZE = 500
const SEARCH_DELAY_MS = 250
const CHANGE_DELAY_MS = 150

type Read = 'refresh' | 'more' | 'all'
type Timer = ReturnType<typeof setTimeout>

interface RoomTarget {
  accountId: string
  roomId: string
}

interface MemberSession extends RoomTarget {
  key: string
  request?: AbortController
  searchTimer?: Timer
  changeTimer?: Timer
  refreshPending: boolean
}

interface MemberListState {
  key: string | null
  filter: string
  page: MemberPage | null
  loading: Read | null
  error: string | null
}

function emptyMemberList(key: string | null): MemberListState {
  return { key, filter: '', page: null, loading: null, error: null }
}

/**
 * Room Information owns this cursor walk. The legacy member store still
 * supplies names, avatars and mentions to the timeline. A refresh replays
 * the open pages from page one so it can see removals and changed sort keys.
 */
export function createRoomMembersStore(api: ApiClient, live: LiveConnection) {
  const state = signal(emptyMemberList(null))
  let session: MemberSession | null = null

  function cancel(owner: MemberSession) {
    clearTimeout(owner.searchTimer)
    clearTimeout(owner.changeTimer)
    owner.searchTimer = undefined
    owner.changeTimer = undefined
    owner.request?.abort()
    owner.request = undefined
    owner.refreshPending = false
  }

  async function read(owner: MemberSession, mode: Read) {
    const previous = state.peek()
    const append = mode !== 'refresh'
    const batchSize = mode === 'more' ? PAGE_SIZE : BULK_PAGE_SIZE
    // Refresh the open slice even if it mixed small and bulk pages. The server
    // scopes the cursor to the filters, so the limit can change mid-walk.
    const retained = previous.page?.members.length ?? 0
    const request = new AbortController()
    owner.request = request
    state.value = { ...previous, loading: mode, error: null }

    const applied = () => session === owner && owner.request === request
    const members = new Map<string, PageMember>()
    if (append && previous.page !== null) {
      for (const member of previous.page.members)
        members.set(member.user_id, member)
    }
    let cursor = append ? previous.page?.next_cursor : null
    const cursors = new Set<string>()
    let restarted = false
    const q = previous.filter.trim()
    const publish = (page: MemberPage) => {
      state.value = {
        ...state.peek(),
        page: { ...page, members: [...members.values()] },
      }
    }

    try {
      while (true) {
        if (cursor != null) {
          if (cursors.has(cursor))
            throw new Error('The server repeated a member page.')
          cursors.add(cursor)
        }
        const limit = append
          ? batchSize
          : Math.min(batchSize, retained - members.size || PAGE_SIZE)
        const { data, error, response } = await api.GET(
          '/v1/accounts/{account_id}/rooms/{room_id}/members/page',
          {
            params: {
              path: { account_id: owner.accountId, room_id: owner.roomId },
              query: {
                q: q || undefined,
                limit,
                cursor: cursor ?? undefined,
              },
            },
            signal: request.signal,
          },
        )
        if (!applied()) return
        if (data === undefined) {
          // An oversized sort key can disappear while its cursor is held,
          // including between pages of a refresh replay.
          if (cursor != null && response.status === 400) {
            if (append) {
              owner.refreshPending = true
              return
            }
            if (!restarted) {
              restarted = true
              cursor = null
              cursors.clear()
              members.clear()
              continue
            }
          }
          state.value = { ...state.peek(), error: apiErrorMessage(error) }
          return
        }
        const page = data.data
        for (const member of page.members) members.set(member.user_id, member)
        cursor = page.next_cursor
        const finished =
          cursor == null ||
          mode === 'more' ||
          (!append && members.size >= retained)
        // Publish each explicitly requested page for progress and cancellation.
        // A refresh replaces the previous slice only when the replay finishes.
        if (append || finished) publish(page)
        if (finished) break
      }
    } catch (cause) {
      if (applied()) {
        state.value = {
          ...state.peek(),
          error: cause instanceof Error ? cause.message : String(cause),
        }
      }
    } finally {
      if (applied()) {
        finish(owner)
      }
    }
  }

  function finish(owner: MemberSession) {
    owner.request = undefined
    if (owner.refreshPending) {
      owner.refreshPending = false
      void read(owner, 'refresh')
    } else {
      state.value = { ...state.peek(), loading: null }
    }
  }

  function refresh(owner: MemberSession) {
    if (owner.searchTimer !== undefined) return
    clearTimeout(owner.changeTimer)
    owner.changeTimer = undefined
    if (owner.request !== undefined) owner.refreshPending = true
    else void read(owner, 'refresh')
  }

  live.subscribe((frame) => {
    const owner = session
    if (owner === null || frame.accountId !== owner.accountId) return
    const change = roomDetailsChange(frame)
    if (
      change?.roomId !== owner.roomId ||
      !change.sources.has('members') ||
      owner.changeTimer !== undefined ||
      owner.searchTimer !== undefined
    ) {
      return
    }
    owner.changeTimer = setTimeout(() => refresh(owner), CHANGE_DELAY_MS)
  })

  // As with Room Details, the service lives for the page's lifetime. Opening
  // a panel after an earlier reconnect still makes only one initial read.
  let seenReconnects = live.reconnects.peek()
  effect(() => {
    const reconnects = live.reconnects.value
    if (seenReconnects === reconnects) return
    seenReconnects = reconnects
    if (session !== null) refresh(session)
  })

  function show(target: RoomTarget | null) {
    const key =
      target === null ? null : roomDetailsKey(target.accountId, target.roomId)
    if ((session?.key ?? null) === key) return
    if (session !== null) cancel(session)
    session = null
    state.value = emptyMemberList(key)
    if (target === null || key === null) return
    session = { ...target, key, refreshPending: false }
    void read(session, 'refresh')
  }

  function append(key: string, mode: 'all' | 'more') {
    const previous = state.peek()
    if (
      session?.key === key &&
      previous.loading === null &&
      previous.page?.next_cursor != null
    ) {
      void read(session, mode)
    }
  }

  return {
    state: state as ReadonlySignal<MemberListState>,
    show,
    setFilter(key: string, filter: string) {
      const owner = session
      if (owner?.key !== key) return
      const previous = state.peek()
      if (previous.filter.trim() === filter.trim()) {
        state.value = { ...previous, filter }
        return
      }
      cancel(owner)
      state.value = { ...emptyMemberList(key), filter, loading: 'refresh' }
      owner.searchTimer = setTimeout(() => {
        owner.searchTimer = undefined
        void read(owner, 'refresh')
      }, SEARCH_DELAY_MS)
    },
    refresh(key: string) {
      if (session?.key === key) refresh(session)
    },
    loadMore: (key: string) => append(key, 'more'),
    loadAll: (key: string) => append(key, 'all'),
    stopLoadingAll(key: string) {
      const owner = session
      if (owner?.key !== key || state.peek().loading !== 'all') return
      owner.request?.abort()
      finish(owner)
    },
  }
}

export type RoomMembersStore = ReturnType<typeof createRoomMembersStore>
