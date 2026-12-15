import { effect, signal, type ReadonlySignal } from '@preact/signals'
import { apiErrorMessage, type ApiClient } from '../api/client'
import { roomDetailsChange } from '../api/frames'
import type { components } from '../api/schema'
import type { LiveConnection } from './live-connection'
import { roomDetailsKey } from './room-details'

type MemberPage = components['schemas']['MemberPage']
type PageMember = components['schemas']['PageMember']

const PAGE_SIZE = 50
const SEARCH_DELAY_MS = 250
const CHANGE_DELAY_MS = 150

type Read = 'refresh' | 'more'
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
  pagesLoaded: number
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
    const more = mode === 'more'
    const pages = more ? 1 : Math.max(1, owner.pagesLoaded)
    const request = new AbortController()
    owner.request = request
    state.value = { ...previous, loading: mode, error: null }

    const applied = () => session === owner && owner.request === request
    const members = new Map<string, PageMember>()
    if (more && previous.page !== null) {
      for (const member of previous.page.members)
        members.set(member.user_id, member)
    }
    let cursor = more ? previous.page?.next_cursor : null
    let page: MemberPage | null = null
    let pagesRead = 0
    const q = previous.filter.trim()

    try {
      while (pagesRead < pages) {
        const { data, error, response } = await api.GET(
          '/v1/accounts/{account_id}/rooms/{room_id}/members/page',
          {
            params: {
              path: { account_id: owner.accountId, room_id: owner.roomId },
              query: {
                q: q || undefined,
                limit: PAGE_SIZE,
                cursor: cursor ?? undefined,
              },
            },
            signal: request.signal,
          },
        )
        if (!applied()) return
        if (data === undefined) {
          if (more && response.status === 400) {
            // An oversized sort key can disappear while its cursor is held.
            owner.refreshPending = true
            return
          }
          state.value = { ...state.peek(), error: apiErrorMessage(error) }
          return
        }
        page = data.data
        for (const member of page.members) members.set(member.user_id, member)
        cursor = page.next_cursor
        pagesRead += 1
        if (cursor == null) break
      }

      if (page !== null) {
        owner.pagesLoaded = more ? owner.pagesLoaded + 1 : pagesRead
        state.value = {
          ...state.peek(),
          page: { ...page, members: [...members.values()] },
        }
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
        owner.request = undefined
        if (owner.refreshPending) {
          owner.refreshPending = false
          void read(owner, 'refresh')
        } else {
          state.value = { ...state.peek(), loading: null }
        }
      }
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
    session = { ...target, key, refreshPending: false, pagesLoaded: 0 }
    void read(session, 'refresh')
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
      owner.pagesLoaded = 0
      state.value = { ...emptyMemberList(key), filter, loading: 'refresh' }
      owner.searchTimer = setTimeout(() => {
        owner.searchTimer = undefined
        void read(owner, 'refresh')
      }, SEARCH_DELAY_MS)
    },
    refresh(key: string) {
      if (session?.key === key) refresh(session)
    },
    loadMore(key: string) {
      if (
        session?.key === key &&
        state.peek().loading === null &&
        state.peek().page?.next_cursor != null
      ) {
        void read(session, 'more')
      }
    },
  }
}

export type RoomMembersStore = ReturnType<typeof createRoomMembersStore>
