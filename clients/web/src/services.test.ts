import { computed, signal } from '@preact/signals'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { createApiClient } from './api/client'
import { createAttachmentStaging } from './media/attachment-staging'
import { createMediaService } from './media/media-service'
import {
  ACCOUNT_STATE_CHANGED,
  NOTIFICATION_SETTINGS_CHANGED,
  ROOM_DISPLAY_NAME_CHANGED,
  TIMELINE_EVENT,
  UNREAD_COUNTS_CHANGED,
} from './api/frames'
import { memoryStorage } from './test/memory-storage'
import {
  connectCacheReset,
  connectCacheSetting,
  connectEphemeralSenderSessionReset,
  connectLiveInvites,
  connectRoomListCacheFlush,
  connectRoomsSessionReset,
  connectAttachmentReset,
  connectLiveRooms,
  connectLiveThreadUnread,
  connectMessageNotifications,
  NOTIFICATION_HANDLED_KEY,
  type NotificationResume,
  type NotificationVisibility,
  connectReadMarkers,
  connectTimelineCacheLive,
  connectTimelineCacheReset,
  connectUnreadCounts,
  connectUpdateChecks,
  isRoomRoute,
} from './services'
import {
  createThreadUnreadStore,
  type ActiveThread,
} from './stores/thread-unread'
import type { LiveFrame } from './api/frames'
import type { AccountsStore } from './stores/accounts'
import { roomKey, userIdDisplay, type RoomDto } from './stores/room-list'
import type { RoomsStore } from './stores/rooms'
import { setPerfEnabled } from './perf'
import { createMemoryCacheStore } from './stores/cache-store'
import { createDeviceStateStore } from './stores/device-state'
import {
  createEphemeralSender,
  RECEIPT_DEBOUNCE_MS,
  RECEIPT_RETRY_DELAYS_MS,
} from './stores/ephemeral-sender'
import {
  createLiveConnection,
  INITIAL_BACKOFF_MS,
} from './stores/live-connection'
import type { InvitesStore } from './stores/invites'
import { createTimelineStoreCache } from './stores/timeline-cache'
import { createUpdateChecker } from './stores/update-check'
import { FakeWebSocket } from './test/fake-socket'
import { browserPlatform } from './platform'
import { createServices } from './services'
import { testServices } from './test/services'

const ACCT = '11111111-1111-1111-1111-111111111111'
const ROOM = '!room:server'

function readMarkerHarness() {
  let socket: FakeWebSocket | undefined
  const live = createLiveConnection({
    socketFactory: () => {
      socket = new FakeWebSocket()
      return socket.asWebSocket()
    },
  })
  const api = createApiClient(
    {
      getToken: () => 't',
      onAuthFailure: () => {},
      LoginBootstrap: () => null,
    },
    'http://axon.test',
  )
  const deviceState = createDeviceStateStore(api, live, memoryStorage())
  const { stub, unreadCounts } = roomsStub()
  connectReadMarkers(live, deviceState, stub)
  live.start()
  return { live, deviceState, unreadCounts, socket: () => socket! }
}

const readMarkerFrame = (deviceId: string, entries: Record<string, unknown>) =>
  JSON.stringify({
    type: 'device_state.changed',
    account_id: ACCT,
    payload: {
      device_id: deviceId,
      namespace: 'read_markers',
      entries,
      updated_at: '2026-01-01T00:00:00Z',
    },
  })

describe('isRoomRoute', () => {
  it('matches a room and nothing else', () => {
    expect(isRoomRoute('/acct/rooms/!ops%3Ahs')).toBe(true)
    expect(isRoomRoute('/acct/rooms/!ops:hs/')).toBe(true)
    expect(isRoomRoute('/')).toBe(false)
    expect(isRoomRoute('/rooms/discover')).toBe(false)
    expect(isRoomRoute('/settings')).toBe(false)
    expect(isRoomRoute('/acct/rooms/!ops:hs/extra')).toBe(false)
  })
})

describe('connectReadMarkers', () => {
  it('clears unread when a sibling device reads a room', () => {
    const { unreadCounts, socket } = readMarkerHarness()
    socket().emitMessage(
      readMarkerFrame('sibling', { [ROOM]: { event_id: '$e', origin_ts: 1 } }),
    )
    expect(unreadCounts).toEqual([[ACCT, ROOM, 0, 0]])
  })

  it('ignores our own read-marker echo', () => {
    const { unreadCounts, deviceState, socket } = readMarkerHarness()
    socket().emitMessage(
      readMarkerFrame(deviceState.deviceId, {
        [ROOM]: { event_id: '$e', origin_ts: 1 },
      }),
    )
    expect(unreadCounts).toHaveLength(0)
  })

  it('ignores drafts frames', () => {
    const { unreadCounts, socket } = readMarkerHarness()
    socket().emitMessage(
      JSON.stringify({
        type: 'device_state.changed',
        account_id: ACCT,
        payload: {
          device_id: 'sibling',
          namespace: 'drafts',
          entries: { [ROOM]: { text: 'hi' } },
          updated_at: '2026-01-01T00:00:00Z',
        },
      }),
    )
    expect(unreadCounts).toHaveLength(0)
  })
})

function roomsStub() {
  const noted: [string, string, number][] = []
  const unreadCounts: (
    [string, string, number, number] | [string, string, number, number, number]
  )[] = []
  const displayNames: [string, string, string][] = []
  const liveEvents: unknown[] = []
  let refreshes = 0
  let changeRefreshes = 0
  const empty = signal<never[]>([])
  const stub = {
    rooms: computed(() => empty.value),
    listedRooms: computed(() => empty.value),
    unreadKeys: computed(() => new Set<string>()),
    activityKeys: computed(() => new Set<string>()),
    unreadTotal: computed(() => 0),
    loading: computed(() => false),
    stale: computed(() => false),
    confirmed: computed(() => false),
    error: signal<string | null>(null),
    titles: computed(() => new Map<string, string>()),
    dmAvatar: () => null,
    hydrateDmAvatar: () => () => {},
    refresh: () => {
      refreshes += 1
      return Promise.resolve()
    },
    refreshAfterChange: () => {
      changeRefreshes += 1
      return Promise.resolve()
    },
    ensureLoaded: () => {
      refreshes += 1
      return Promise.resolve()
    },
    resetSession: () => {},
    leaveRoom: () => Promise.resolve({ ok: true as const }),
    forgetRoom: () => Promise.resolve({ ok: true as const }),
    pendingMembership: () => null,
    setRoomName: () => Promise.resolve({ ok: true as const }),
    setRoomTopic: () => Promise.resolve({ ok: true as const }),
    setRoomAvatar: () => Promise.resolve({ ok: true as const }),
    removeRoomAvatar: () => Promise.resolve({ ok: true as const }),
    setDirect: () => Promise.resolve({ ok: true as const }),
    joinRoom: () => Promise.resolve({ ok: true as const, roomId: ROOM }),
    knockRoom: () => Promise.resolve({ ok: true as const, roomId: ROOM }),
    createRoom: () => Promise.resolve({ ok: true as const, roomId: ROOM }),
    createDm: () => Promise.resolve({ ok: true as const, roomId: ROOM }),
    isStartingDm: () => false,
    preview: () => undefined,
    unreadCount: () => 0,
    unreadMessageCount: () => 0,
    senderDisplay: (...ids: string[]) => ids[2] ?? '',
    hydratePreview: () => {},
    holdPreviews: () => () => {},
    noteActivity: (accountId: string, roomId: string, ts: number) => {
      noted.push([accountId, roomId, ts])
    },
    noteTimelineEvent: (event: unknown) => {
      liveEvents.push(event)
      if (
        typeof event === 'object' &&
        event !== null &&
        'account_id' in event &&
        'room_id' in event &&
        'origin_ts' in event
      ) {
        noted.push([
          (event as { account_id: string }).account_id,
          (event as { room_id: string }).room_id,
          (event as { origin_ts: number }).origin_ts,
        ])
      }
    },
    clearUnreadCounts: () => () => {},
    noteUnreadCounts: (
      accountId: string,
      roomId: string,
      notificationCount: number,
      highlightCount: number,
      messageCount?: number,
    ) => {
      // Recorded only when passed, so a mark-read call stays a 4-tuple.
      unreadCounts.push(
        messageCount === undefined
          ? [accountId, roomId, notificationCount, highlightCount]
          : [
              accountId,
              roomId,
              notificationCount,
              highlightCount,
              messageCount,
            ],
      )
    },
    noteDisplayName: (accountId: string, roomId: string, name: string) => {
      displayNames.push([accountId, roomId, name])
    },
    flushCacheWrite: () => {},
    peekRooms: () => empty.value,
    assignRoomTags: () => 0,
    restoreRoomTags: () => false,
    applyAccountData: () => {},
  }
  return {
    stub,
    noted,
    unreadCounts,
    displayNames,
    liveEvents,
    refreshCount: () => refreshes,
    changeRefreshCount: () => changeRefreshes,
  }
}

describe('connectUnreadCounts', () => {
  it('feeds server count frames into the rooms store', () => {
    let socket: FakeWebSocket | undefined
    const live = createLiveConnection({
      socketFactory: () => {
        socket = new FakeWebSocket()
        return socket.asWebSocket()
      },
    })
    const { stub, unreadCounts } = roomsStub()
    connectUnreadCounts(live, stub)
    live.start()

    socket!.emitMessage(
      JSON.stringify({
        type: UNREAD_COUNTS_CHANGED,
        account_id: ACCT,
        payload: {
          room_id: ROOM,
          notification_count: 3,
          highlight_count: 1,
        },
      }),
    )
    // A server without the message count (issue #1310) reads as zero.
    expect(unreadCounts).toEqual([[ACCT, ROOM, 3, 1, 0]])

    socket!.emitMessage(
      JSON.stringify({
        type: UNREAD_COUNTS_CHANGED,
        account_id: ACCT,
        payload: {
          room_id: ROOM,
          notification_count: 0,
          highlight_count: 0,
          unread_message_count: 5,
        },
      }),
    )
    expect(unreadCounts.at(-1)).toEqual([ACCT, ROOM, 0, 0, 5])

    socket!.emitMessage(
      JSON.stringify({
        type: UNREAD_COUNTS_CHANGED,
        account_id: ACCT,
        payload: { room_id: ROOM, notification_count: -1, highlight_count: 0 },
      }),
    )
    expect(unreadCounts).toHaveLength(2)
  })
})

describe('connectLiveRooms', () => {
  it('feeds timeline frames into noteActivity and ignores other kinds', () => {
    let socket: FakeWebSocket | undefined
    const live = createLiveConnection({
      socketFactory: () => {
        socket = new FakeWebSocket()
        return socket.asWebSocket()
      },
    })
    const { stub, noted, liveEvents } = roomsStub()
    connectLiveRooms(live, stub)
    live.start()

    socket!.emitMessage(
      JSON.stringify({
        type: TIMELINE_EVENT,
        account_id: ACCT,
        payload: {
          event_id: '$e',
          account_id: ACCT,
          room_id: ROOM,
          origin_ts: 123,
          arrival_order: 123,
        },
      }),
    )
    expect(noted).toEqual([[ACCT, ROOM, 123]])
    expect(liveEvents).toHaveLength(1)

    socket!.emitMessage(
      JSON.stringify({
        type: 'device_state.changed',
        account_id: ACCT,
        payload: {},
      }),
    )
    expect(noted).toHaveLength(1)
  })

  it('feeds display-name frames into noteDisplayName (ADR 0118)', () => {
    let socket: FakeWebSocket | undefined
    const live = createLiveConnection({
      socketFactory: () => {
        socket = new FakeWebSocket()
        return socket.asWebSocket()
      },
    })
    const { stub, displayNames, liveEvents } = roomsStub()
    connectLiveRooms(live, stub)
    live.start()

    socket!.emitMessage(
      JSON.stringify({
        type: ROOM_DISPLAY_NAME_CHANGED,
        account_id: ACCT,
        payload: { room_id: ROOM, display_name: 'Alice, Bob' },
      }),
    )
    expect(displayNames).toEqual([[ACCT, ROOM, 'Alice, Bob']])
    expect(liveEvents).toHaveLength(0)

    // Malformed payloads are dropped, never applied as a blank title.
    for (const payload of [
      { room_id: ROOM, display_name: null },
      { room_id: ROOM },
      { display_name: 'x' },
    ]) {
      socket!.emitMessage(
        JSON.stringify({
          type: ROOM_DISPLAY_NAME_CHANGED,
          account_id: ACCT,
          payload,
        }),
      )
    }
    expect(displayNames).toHaveLength(1)
  })

  it.each([
    [
      'notification_settings.changed (ADR 0145 § 5)',
      NOTIFICATION_SETTINGS_CHANGED,
    ],
    ['account.state_changed (ADR 0154)', ACCOUNT_STATE_CHANGED],
  ])('re-reads the list on %s', (_name, type) => {
    let socket: FakeWebSocket | undefined
    const live = createLiveConnection({
      socketFactory: () => {
        socket = new FakeWebSocket()
        return socket.asWebSocket()
      },
    })
    const { stub, changeRefreshCount, refreshCount, liveEvents } = roomsStub()
    connectLiveRooms(live, stub)
    live.start()

    socket!.emitMessage(
      JSON.stringify({
        type,
        account_id: ACCT,
        payload: {},
      }),
    )
    // A read that starts after the frame, never the plain refresh that could
    // settle for a read already in flight.
    expect(changeRefreshCount()).toBe(1)
    expect(refreshCount()).toBe(0)
    expect(liveEvents).toHaveLength(0)
  })

  it('re-reads the invites when an account signs in or out (ADR 0154)', () => {
    let socket: FakeWebSocket | undefined
    const live = createLiveConnection({
      socketFactory: () => {
        socket = new FakeWebSocket()
        return socket.asWebSocket()
      },
    })
    const refresh = vi.fn(() => Promise.resolve())
    connectLiveInvites(live, { refresh } as unknown as InvitesStore)
    live.start()

    for (const type of [NOTIFICATION_SETTINGS_CHANGED, ACCOUNT_STATE_CHANGED]) {
      socket!.emitMessage(
        JSON.stringify({ type, account_id: ACCT, payload: {} }),
      )
    }
    expect(refresh).toHaveBeenCalledTimes(1)
  })

  it('re-reads the list on reconnect, not on the first connect (WCR-08)', () => {
    vi.useFakeTimers()
    const sockets: FakeWebSocket[] = []
    const live = createLiveConnection({
      socketFactory: () => {
        const s = new FakeWebSocket()
        sockets.push(s)
        return s.asWebSocket()
      },
    })
    const { stub, refreshCount } = roomsStub()
    connectLiveRooms(live, stub)
    live.start()

    sockets[0].emitOpen()
    expect(refreshCount()).toBe(0) // first connect is not a reconnect

    sockets[0].emitClose()
    vi.advanceTimersByTime(1000) // initial backoff
    sockets[1].emitOpen()
    expect(refreshCount()).toBe(1)
    vi.useRealTimers()
  })
})

function threadUnreadHarness(
  now: () => number,
  canAutoRead = () => true,
  listed: readonly Partial<RoomDto>[] = [],
) {
  let socket: FakeWebSocket | undefined
  const live = createLiveConnection({
    socketFactory: () => {
      socket = new FakeWebSocket()
      return socket.asWebSocket()
    },
  })
  const threadUnread = createThreadUnreadStore()
  const accounts = {
    accounts: computed(() => [{ account_id: ACCT, user_id: '@me:server' }]),
  } as unknown as AccountsStore
  const { stub } = roomsStub()
  const activeThread = signal<ActiveThread | null>(null)
  connectLiveThreadUnread(
    live,
    { ...stub, rooms: computed(() => listed as RoomDto[]) },
    accounts,
    threadUnread,
    activeThread,
    canAutoRead,
    now,
  )
  live.start()
  socket!.emitOpen()
  return { threadUnread, activeThread, socket: () => socket! }
}

const threadReplyFrame = (originTs: number) =>
  JSON.stringify({
    type: TIMELINE_EVENT,
    account_id: ACCT,
    payload: {
      event_id: `$reply-${originTs}`,
      account_id: ACCT,
      room_id: ROOM,
      sender: '@alice:server',
      origin_ts: originTs,
      arrival_order: originTs,
      relates_to: { rel_type: 'm.thread', event_id: '$root' },
      body: 'a reply',
    },
  })

describe('connectLiveThreadUnread', () => {
  // A homeserver-stamped `origin_ts`, so the harness clock is fixed near it.
  const T0 = 1_700_000_000_000

  it('badges a thread for a reply stamped after the connection opened', () => {
    const { threadUnread, socket } = threadUnreadHarness(() => T0)
    socket().emitMessage(threadReplyFrame(T0 + 1000))
    expect(threadUnread.count.value).toBe(1)
  })

  it('does not badge a thread in a hidden pack room (ADR 0156)', () => {
    const inRoom = (room_type: string | null) => {
      const { threadUnread, socket } = threadUnreadHarness(
        () => T0,
        () => true,
        [{ account_id: ACCT, room_id: ROOM, name: 'Packs', room_type }],
      )
      socket().emitMessage(threadReplyFrame(T0 + 1000))
      return threadUnread.count.value
    }
    expect(inRoom('com.beeper.image_pack')).toBe(0)
    expect(inRoom(null)).toBe(1)
  })

  it('keeps a reply inside the clock-skew slack window', () => {
    const { threadUnread, socket } = threadUnreadHarness(() => T0)
    socket().emitMessage(threadReplyFrame(T0 - 60_000))
    expect(threadUnread.count.value).toBe(1)
  })

  it('drops a dormant-room reply replayed on a gappy resync', () => {
    const { threadUnread, socket } = threadUnreadHarness(() => T0)
    socket().emitMessage(threadReplyFrame(T0 - 365 * 24 * 60 * 60_000))
    expect(threadUnread.count.value).toBe(0)
  })

  it('only suppresses badges for the open thread while automatic reads are allowed', () => {
    let active = true
    const { threadUnread, activeThread, socket } = threadUnreadHarness(
      () => T0,
      () => active,
    )
    activeThread.value = { accountId: ACCT, roomId: ROOM, rootEventId: '$root' }

    socket().emitMessage(threadReplyFrame(T0 + 1000))
    expect(threadUnread.count.value).toBe(0)
    active = false
    socket().emitMessage(threadReplyFrame(T0 + 2000))
    expect(threadUnread.entries.value).toMatchObject([
      { rootEventId: '$root', latestEventId: `$reply-${T0 + 2000}` },
    ])
  })
})

function messageNotificationHarness(options?: {
  now?: () => number
  isFocused?: () => boolean
  activeRoom?: string | null
  permission?: 'granted' | 'denied' | 'default'
  roomName?: string | null
  enabled?: boolean
  senderName?: string
  notificationCount?: number
  highlightCount?: number
  resume?: NotificationResume
  visibility?: NotificationVisibility
}) {
  let socket: FakeWebSocket | undefined
  const live = createLiveConnection({
    socketFactory: () => {
      socket = new FakeWebSocket()
      return socket.asWebSocket()
    },
  })
  const accounts = {
    accounts: computed(() => [{ account_id: ACCT, user_id: '@me:server' }]),
  } as unknown as AccountsStore
  const rooms = {
    rooms: computed(() => [
      {
        account_id: ACCT,
        room_id: ROOM,
        name: options?.roomName === undefined ? 'Ops' : options.roomName,
        account_user_id: '@me:server',
        notification_count: options?.notificationCount,
        highlight_count: options?.highlightCount,
      },
    ]),
    titles: computed(() => new Map<string, string>()),
    senderDisplay: (accountId: string, roomId: string, userId: string) =>
      options?.senderName ?? userIdDisplay(userId || accountId || roomId),
  } as unknown as RoomsStore
  const notify = vi.fn(() => Promise.resolve())
  connectMessageNotifications(
    live,
    rooms,
    accounts,
    signal(options?.activeRoom ?? null),
    {
      notificationPermission: () =>
        Promise.resolve(options?.permission ?? 'granted'),
      notify,
    },
    () => options?.enabled !== false,
    options?.now,
    options?.isFocused,
    options?.resume,
    options?.visibility,
  )
  live.start()
  socket!.emitOpen()
  return { notify, socket: () => socket! }
}

const messageFrame = (originTs: number, patch: Record<string, unknown> = {}) =>
  JSON.stringify({
    type: TIMELINE_EVENT,
    account_id: ACCT,
    payload: {
      event_id: `$m-${originTs}`,
      account_id: ACCT,
      room_id: ROOM,
      sender: '@alice:server',
      origin_ts: originTs,
      arrival_order: originTs,
      type: 'm.room.message',
      body: 'hello',
      redacted: false,
      relates_to: null,
      ...patch,
    },
  })

const countFrame = (notification: number, highlight = 0) =>
  JSON.stringify({
    type: UNREAD_COUNTS_CHANGED,
    account_id: ACCT,
    payload: {
      room_id: ROOM,
      notification_count: notification,
      highlight_count: highlight,
    },
  })

async function flushNotifications(): Promise<void> {
  await Promise.resolve()
  await Promise.resolve()
}

const postedNotice = (
  originTs: number,
  patch: Record<string, unknown> = {},
) => ({
  title: 'Ops',
  body: '@alice: hello',
  accountId: ACCT,
  roomId: ROOM,
  eventId: `$m-${originTs}`,
  threadRootId: null,
  ...patch,
})

describe('connectMessageNotifications', () => {
  const T0 = 1_700_000_000_000

  describe('notify while on screen', () => {
    it('posts nothing while visible and focused when the setting is off', async () => {
      const { notify, socket } = messageNotificationHarness({
        now: () => T0,
        isFocused: () => true,
        visibility: { notifyWhileVisible: () => false, isVisible: () => true },
      })
      socket().emitMessage(messageFrame(T0 + 1000))
      socket().emitMessage(countFrame(1))
      // The other pairing order: the count rise arrives first.
      socket().emitMessage(countFrame(2))
      socket().emitMessage(messageFrame(T0 + 2000))
      await flushNotifications()
      expect(notify).not.toHaveBeenCalled()
    })

    it('posts while the page is hidden when the setting is off', async () => {
      const { notify, socket } = messageNotificationHarness({
        now: () => T0,
        visibility: { notifyWhileVisible: () => false, isVisible: () => false },
      })
      socket().emitMessage(messageFrame(T0 + 1000))
      socket().emitMessage(countFrame(1))
      await flushNotifications()
      expect(notify).toHaveBeenCalledWith(postedNotice(T0 + 1000))
    })

    it('posts while the page is visible when the setting is on', async () => {
      const { notify, socket } = messageNotificationHarness({
        now: () => T0,
        isFocused: () => true,
        visibility: { notifyWhileVisible: () => true, isVisible: () => true },
      })
      socket().emitMessage(messageFrame(T0 + 1000))
      socket().emitMessage(countFrame(1))
      await flushNotifications()
      expect(notify).toHaveBeenCalledWith(postedNotice(T0 + 1000))
    })

    it('reads the setting and visibility when it posts', async () => {
      let quiet = true
      let visible = true
      const { notify, socket } = messageNotificationHarness({
        now: () => T0,
        isFocused: () => true,
        visibility: {
          notifyWhileVisible: () => !quiet,
          isVisible: () => visible,
        },
      })
      socket().emitMessage(messageFrame(T0 + 1000))
      socket().emitMessage(countFrame(1))
      await flushNotifications()
      expect(notify).not.toHaveBeenCalled()
      visible = false
      socket().emitMessage(messageFrame(T0 + 2000))
      socket().emitMessage(countFrame(2))
      await flushNotifications()
      expect(notify).toHaveBeenLastCalledWith(postedNotice(T0 + 2000))
      visible = true
      quiet = false
      socket().emitMessage(messageFrame(T0 + 3000))
      socket().emitMessage(countFrame(3))
      await flushNotifications()
      expect(notify).toHaveBeenLastCalledWith(postedNotice(T0 + 3000))
      expect(notify).toHaveBeenCalledTimes(2)
    })

    it('does not post a skipped message when a replay arrives while hidden', async () => {
      let visible = true
      const { notify, socket } = messageNotificationHarness({
        now: () => T0,
        isFocused: () => true,
        visibility: {
          notifyWhileVisible: () => false,
          isVisible: () => visible,
        },
      })
      socket().emitMessage(messageFrame(T0 + 1000))
      socket().emitMessage(countFrame(1))
      await flushNotifications()
      visible = false
      socket().emitMessage(messageFrame(T0 + 1000))
      socket().emitMessage(countFrame(2))
      await flushNotifications()
      expect(notify).not.toHaveBeenCalled()
    })

    it('posts while visible but not focused when the setting is off', async () => {
      // A window behind another app, on another workspace, or beside the
      // focused app in split screen. X11 and Wayland both keep these visible.
      const { notify, socket } = messageNotificationHarness({
        now: () => T0,
        isFocused: () => false,
        visibility: { notifyWhileVisible: () => false, isVisible: () => true },
      })
      socket().emitMessage(messageFrame(T0 + 1000))
      socket().emitMessage(countFrame(1))
      await flushNotifications()
      expect(notify).toHaveBeenCalledWith(postedNotice(T0 + 1000))
    })

    it('reads document visibility when no reader is injected', async () => {
      const state = vi
        .spyOn(document, 'visibilityState', 'get')
        .mockReturnValue('visible')
      try {
        const { notify, socket } = messageNotificationHarness({
          now: () => T0,
          isFocused: () => true,
          visibility: { notifyWhileVisible: () => false },
        })
        socket().emitMessage(messageFrame(T0 + 1000))
        socket().emitMessage(countFrame(1))
        await flushNotifications()
        expect(notify).not.toHaveBeenCalled()
        state.mockReturnValue('hidden')
        socket().emitMessage(messageFrame(T0 + 2000))
        socket().emitMessage(countFrame(2))
        await flushNotifications()
        expect(notify).toHaveBeenCalledWith(postedNotice(T0 + 2000))
      } finally {
        state.mockRestore()
      }
    })
  })

  it('notifies once the room unread count rises', async () => {
    const { notify, socket } = messageNotificationHarness({ now: () => T0 })
    socket().emitMessage(messageFrame(T0 + 1000))
    await flushNotifications()
    expect(notify).not.toHaveBeenCalled()
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    expect(notify).toHaveBeenCalledWith(postedNotice(T0 + 1000))
  })

  it('posts a message that arrives after the count rise', async () => {
    const { notify, socket } = messageNotificationHarness({ now: () => T0 })
    socket().emitMessage(countFrame(1))
    socket().emitMessage(messageFrame(T0 + 1000))
    await flushNotifications()
    expect(notify).toHaveBeenCalledWith(postedNotice(T0 + 1000))
  })

  it('does not notify when the unread count stays put', async () => {
    const { notify, socket } = messageNotificationHarness({ now: () => T0 })
    socket().emitMessage(messageFrame(T0 + 1000))
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    socket().emitMessage(messageFrame(T0 + 2000))
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    expect(notify).toHaveBeenCalledTimes(1)
  })

  it('notifies when only the highlight count rises', async () => {
    const { notify, socket } = messageNotificationHarness({ now: () => T0 })
    socket().emitMessage(messageFrame(T0 + 1000))
    socket().emitMessage(countFrame(0, 1))
    await flushNotifications()
    expect(notify).toHaveBeenCalledOnce()
  })

  it('does not notify the same event again', async () => {
    const { notify, socket } = messageNotificationHarness({ now: () => T0 })
    socket().emitMessage(messageFrame(T0 + 1000))
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    socket().emitMessage(messageFrame(T0 + 1000))
    socket().emitMessage(countFrame(2))
    await flushNotifications()
    expect(notify).toHaveBeenCalledTimes(1)
  })

  it('drops a dormant-room message replayed on a gappy resync', async () => {
    const { notify, socket } = messageNotificationHarness({ now: () => T0 })
    socket().emitMessage(messageFrame(T0 - 365 * 24 * 60 * 60_000))
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    expect(notify).not.toHaveBeenCalled()
  })

  it('does not renotify history when the socket reconnects', async () => {
    vi.useFakeTimers()
    try {
      let clock = T0
      const { notify, socket } = messageNotificationHarness({
        now: () => clock,
      })
      socket().emitMessage(messageFrame(T0 + 1000))
      socket().emitMessage(countFrame(1))
      await flushNotifications()
      expect(notify).toHaveBeenCalledTimes(1)

      clock = T0 + 60 * 60_000
      socket().emitClose()
      await vi.advanceTimersByTimeAsync(INITIAL_BACKOFF_MS)
      socket().emitOpen()

      // Stamped after the first connect, but well before the new cutoff.
      socket().emitMessage(
        messageFrame(T0 + 10 * 60_000, { event_id: '$during-gap-old' }),
      )
      // Already handled this session, so the new stamp does not matter.
      socket().emitMessage(
        messageFrame(clock + 1000, { event_id: `$m-${T0 + 1000}` }),
      )
      await flushNotifications()
      expect(notify).toHaveBeenCalledTimes(1)

      // Missed while the socket was down: inside the slack, before the
      // reconnect, and not in the seen set. The count frame was not replayed.
      const gapTs = clock - 60_000
      socket().emitMessage(
        messageFrame(gapTs, { event_id: '$gap', notifies: true }),
      )
      await flushNotifications()
      expect(notify).toHaveBeenCalledTimes(2)
      expect(notify).toHaveBeenLastCalledWith(
        postedNotice(gapTs, { eventId: '$gap' }),
      )

      // Stamped after the reconnect, so the socket was up and this waits
      // for a rise. The bypass does not stay on for the rest of the session.
      socket().emitMessage(
        messageFrame(clock + 2000, { event_id: '$live', notifies: true }),
      )
      await flushNotifications()
      expect(notify).toHaveBeenCalledTimes(2)
      socket().emitMessage(countFrame(2))
      await flushNotifications()
      expect(notify).toHaveBeenCalledTimes(3)
      expect(notify).toHaveBeenLastCalledWith(
        postedNotice(clock + 2000, { eventId: '$live' }),
      )
    } finally {
      vi.useRealTimers()
    }
  })

  it('skips a slack post whose id was already handled', async () => {
    vi.useFakeTimers()
    try {
      let clock = T0
      const storage = memoryStorage({
        [NOTIFICATION_HANDLED_KEY]: JSON.stringify(['$gap']),
      })
      const { notify, socket } = messageNotificationHarness({
        now: () => clock,
        resume: { storage },
      })
      clock = T0 + 60 * 60_000
      socket().emitClose()
      await vi.advanceTimersByTimeAsync(INITIAL_BACKOFF_MS)
      socket().emitOpen()
      socket().emitMessage(
        messageFrame(clock - 60_000, { event_id: '$gap', notifies: true }),
      )
      await flushNotifications()
      expect(notify).not.toHaveBeenCalled()
    } finally {
      vi.useRealTimers()
    }
  })

  it('holds slack posts until the delivered-notification read finishes', async () => {
    vi.useFakeTimers()
    try {
      let clock = T0
      let resolveIds: (ids: readonly string[]) => void = () => {}
      const read = new Promise<readonly string[]>((resolve) => {
        resolveIds = resolve
      })
      const { notify, socket } = messageNotificationHarness({
        now: () => clock,
        resume: { readDeliveredEventIds: () => read },
      })
      clock = T0 + 60 * 60_000
      socket().emitClose()
      await vi.advanceTimersByTimeAsync(INITIAL_BACKOFF_MS)
      socket().emitOpen()
      socket().emitMessage(
        messageFrame(clock - 60_000, { event_id: '$gap', notifies: true }),
      )
      await flushNotifications()
      expect(notify).not.toHaveBeenCalled()
      resolveIds(['$gap'])
      await flushNotifications()
      expect(notify).not.toHaveBeenCalled()
    } finally {
      vi.useRealTimers()
    }
  })

  it('does not treat the room-list count as a new rise', async () => {
    const { notify, socket } = messageNotificationHarness({
      now: () => T0,
      notificationCount: 5,
    })
    socket().emitMessage(messageFrame(T0 + 1000))
    socket().emitMessage(countFrame(5))
    await flushNotifications()
    socket().emitMessage(countFrame(3))
    await flushNotifications()
    expect(notify).not.toHaveBeenCalled()

    socket().emitMessage(messageFrame(T0 + 2000))
    socket().emitMessage(countFrame(6))
    await flushNotifications()
    expect(notify).toHaveBeenCalledTimes(1)
    expect(notify).toHaveBeenLastCalledWith(postedNotice(T0 + 2000))
  })

  it('still pairs an event and a count a few seconds apart', async () => {
    let clock = T0
    const { notify, socket } = messageNotificationHarness({ now: () => clock })
    socket().emitMessage(messageFrame(T0 + 1000))
    clock = T0 + 5_000
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    expect(notify).toHaveBeenCalledTimes(1)
  })

  it('does not post a notice the count missed, and keeps the rise', async () => {
    let clock = T0
    const { notify, socket } = messageNotificationHarness({ now: () => clock })
    socket().emitMessage(messageFrame(T0 + 1000))
    clock = T0 + 5_001
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    expect(notify).not.toHaveBeenCalled()

    socket().emitMessage(messageFrame(T0 + 6_000))
    await flushNotifications()
    expect(notify).toHaveBeenCalledTimes(1)
    expect(notify).toHaveBeenLastCalledWith(postedNotice(T0 + 6_000))
  })

  it('posts two back-to-back messages in order, one rise each', async () => {
    const { notify, socket } = messageNotificationHarness({ now: () => T0 })
    socket().emitMessage(
      messageFrame(T0 + 1000, { event_id: '$a', body: 'one' }),
    )
    socket().emitMessage(
      messageFrame(T0 + 1001, { event_id: '$b', body: 'two' }),
    )
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    expect(notify).toHaveBeenCalledTimes(1)
    expect(notify).toHaveBeenLastCalledWith(
      postedNotice(T0 + 1000, { eventId: '$a', body: '@alice: one' }),
    )

    socket().emitMessage(countFrame(2))
    await flushNotifications()
    expect(notify).toHaveBeenCalledTimes(2)
    expect(notify).toHaveBeenLastCalledWith(
      postedNotice(T0 + 1001, { eventId: '$b', body: '@alice: two' }),
    )

    socket().emitMessage(messageFrame(T0 + 1002, { event_id: '$c' }))
    await flushNotifications()
    expect(notify).toHaveBeenCalledTimes(2)
  })

  it('does not let a stale count rise claim a later message', async () => {
    let clock = T0
    const { notify, socket } = messageNotificationHarness({ now: () => clock })
    socket().emitMessage(countFrame(1))
    clock = T0 + 5_001
    socket().emitMessage(messageFrame(T0 + 6_000))
    await flushNotifications()
    expect(notify).not.toHaveBeenCalled()

    socket().emitMessage(countFrame(2))
    await flushNotifications()
    expect(notify).toHaveBeenCalledTimes(1)
    expect(notify).toHaveBeenLastCalledWith(postedNotice(T0 + 6_000))
  })

  // An account on "mentions and keywords" (#1716).
  describe('the push-rule answer on the frame', () => {
    const plain = (ts: number) =>
      messageFrame(ts, { event_id: '$plain', notifies: false })
    const mention = (ts: number) =>
      messageFrame(ts, { event_id: '$mention', notifies: true })
    const postedMention = (ts: number) =>
      postedNotice(ts, { eventId: '$mention' })

    beforeEach(() => {
      vi.useFakeTimers()
    })
    afterEach(() => {
      vi.useRealTimers()
    })

    async function reconnect(socket: () => FakeWebSocket) {
      socket().emitClose()
      await vi.advanceTimersByTimeAsync(INITIAL_BACKOFF_MS)
      socket().emitOpen()
    }

    it('never posts a message that matched no rule', async () => {
      const { notify, socket } = messageNotificationHarness({ now: () => T0 })
      socket().emitMessage(plain(T0 + 1000))
      socket().emitMessage(countFrame(1))
      await flushNotifications()
      expect(notify).not.toHaveBeenCalled()
    })

    it('posts the mention when an ordinary message came just before it', async () => {
      const { notify, socket } = messageNotificationHarness({ now: () => T0 })
      socket().emitMessage(plain(T0 + 1000))
      socket().emitMessage(mention(T0 + 1001))
      // The first frame counts the ordinary message, and moves neither count.
      socket().emitMessage(countFrame(0))
      socket().emitMessage(countFrame(1, 1))
      await flushNotifications()
      expect(notify).toHaveBeenCalledExactlyOnceWith(postedMention(T0 + 1001))
    })

    it('keeps a rise for the mention when an ordinary message is counted next', async () => {
      const { notify, socket } = messageNotificationHarness({ now: () => T0 })
      socket().emitMessage(countFrame(1, 1))
      socket().emitMessage(countFrame(1, 1))
      socket().emitMessage(plain(T0 + 1000))
      socket().emitMessage(mention(T0 + 1001))
      await flushNotifications()
      expect(notify).toHaveBeenCalledExactlyOnceWith(postedMention(T0 + 1001))
    })

    it('drops a waiting mention once the room is read', async () => {
      const { notify, socket } = messageNotificationHarness({
        now: () => T0,
        notificationCount: 2,
      })
      socket().emitMessage(mention(T0 + 1000))
      socket().emitMessage(countFrame(0))
      socket().emitMessage(countFrame(1))
      await flushNotifications()
      expect(notify).not.toHaveBeenCalled()
    })

    it('posts only the mention of two messages a drop hid', async () => {
      const { notify, socket } = messageNotificationHarness({ now: () => T0 })
      await reconnect(socket)
      socket().emitMessage(plain(T0 - 2000))
      socket().emitMessage(mention(T0 - 1000))
      await flushNotifications()
      expect(notify).toHaveBeenCalledExactlyOnceWith(postedMention(T0 - 1000))
    })

    it('posts a mention below the count seen before a drop', async () => {
      const { notify, socket } = messageNotificationHarness({ now: () => T0 })
      socket().emitMessage(countFrame(3))
      // Read on another device while the socket was down.
      await reconnect(socket)
      socket().emitMessage(mention(T0 + 1000))
      socket().emitMessage(countFrame(1))
      await flushNotifications()
      expect(notify).toHaveBeenCalledExactlyOnceWith(postedMention(T0 + 1000))
    })

    // The list is read again after a reconnect, before or after these frames.
    it.each([
      ['is too high because the room was read during the drop', 3, []],
      ['already counts the mention', 1, []],
      ['is too high and an ordinary message is counted first', 3, [0]],
    ])(
      'posts a mention after a reconnect when the list row %s',
      async (_name, notificationCount, earlier) => {
        for (const countFirst of [false, true]) {
          const { notify, socket } = messageNotificationHarness({
            now: () => T0,
            notificationCount,
          })
          socket().emitMessage(countFrame(0))
          await reconnect(socket)
          const event = mention(T0 + 1000)
          const counts = [...earlier, 1].map((count) => countFrame(count))
          for (const frame of countFirst
            ? [...counts, event]
            : [event, ...counts]) {
            socket().emitMessage(frame)
          }
          await flushNotifications()
          expect(notify).toHaveBeenCalledExactlyOnceWith(
            postedMention(T0 + 1000),
          )
        }
      },
    )

    it('posts no ordinary message for a count above zero after a reconnect', async () => {
      const { notify, socket } = messageNotificationHarness({
        now: () => T0,
        notificationCount: 1,
      })
      await reconnect(socket)
      socket().emitMessage(countFrame(1))
      socket().emitMessage(plain(T0 + 1000))
      socket().emitMessage(countFrame(1))
      await flushNotifications()
      expect(notify).not.toHaveBeenCalled()
    })

    it.each([
      ['a message a drop hid', T0 - 1000, [countFrame(0)]],
      // A mention during the drop raised the count. An ordinary message sends
      // the frame that shows it, before or after its own frame.
      ['a rise from during the drop', T0 + 1000, [countFrame(1, 1)]],
    ])(
      'does not post %s when the server sends no answer',
      async (_name, ts, counts) => {
        for (const countFirst of [false, true]) {
          let clock = T0
          const { notify, socket } = messageNotificationHarness({
            now: () => clock,
          })
          socket().emitMessage(countFrame(0))
          await reconnect(socket)
          const frames = [messageFrame(ts), ...counts]
          for (const frame of countFirst ? frames.reverse() : frames) {
            socket().emitMessage(frame)
          }
          await flushNotifications()
          expect(notify).not.toHaveBeenCalled()

          // The room's counts are known again, so the next rise posts.
          clock = T0 + 9000
          socket().emitMessage(messageFrame(T0 + 9000))
          socket().emitMessage(countFrame(2, 2))
          await flushNotifications()
          expect(notify).toHaveBeenCalledExactlyOnceWith(
            postedNotice(T0 + 9000),
          )
        }
      },
    )
  })

  it("drops the account's own send", async () => {
    const { notify, socket } = messageNotificationHarness({ now: () => T0 })
    socket().emitMessage(messageFrame(T0 + 1000, { sender: '@me:server' }))
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    expect(notify).not.toHaveBeenCalled()
  })

  it('drops a message in the focused room', async () => {
    const { notify, socket } = messageNotificationHarness({
      now: () => T0,
      activeRoom: roomKey({ account_id: ACCT, room_id: ROOM }),
      isFocused: () => true,
    })
    socket().emitMessage(messageFrame(T0 + 1000))
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    expect(notify).not.toHaveBeenCalled()
  })

  it('does not notify a focused message again after the window blurs', async () => {
    let focused = true
    const { notify, socket } = messageNotificationHarness({
      now: () => T0,
      activeRoom: roomKey({ account_id: ACCT, room_id: ROOM }),
      isFocused: () => focused,
    })
    socket().emitMessage(messageFrame(T0 + 1000))
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    focused = false
    socket().emitMessage(messageFrame(T0 + 1000))
    socket().emitMessage(countFrame(2))
    await flushNotifications()
    expect(notify).not.toHaveBeenCalled()
  })

  it('notifies for the open room when the window is not focused', async () => {
    const { notify, socket } = messageNotificationHarness({
      now: () => T0,
      activeRoom: roomKey({ account_id: ACCT, room_id: ROOM }),
      isFocused: () => false,
    })
    socket().emitMessage(messageFrame(T0 + 1000))
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    expect(notify).toHaveBeenCalledWith(postedNotice(T0 + 1000))
  })

  it('drops an edit, a redaction, a reaction, and a blank body', async () => {
    const { notify, socket } = messageNotificationHarness({ now: () => T0 })
    socket().emitMessage(
      messageFrame(T0 + 1000, {
        relates_to: { rel_type: 'm.replace', event_id: '$old' },
      }),
    )
    socket().emitMessage(messageFrame(T0 + 1001, { redacted: true }))
    socket().emitMessage(messageFrame(T0 + 1002, { type: 'm.reaction' }))
    socket().emitMessage(messageFrame(T0 + 1003, { body: '   ' }))
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    expect(notify).not.toHaveBeenCalled()
  })

  it('opens a thread reply on the thread, and uses the roster name', async () => {
    const { notify, socket } = messageNotificationHarness({
      now: () => T0,
      senderName: 'Ada',
    })
    socket().emitMessage(
      messageFrame(T0 + 1000, {
        body: '[Bob](https://matrix.to/#/@bob:server) hi',
        relates_to: { rel_type: 'm.thread', event_id: '$root' },
      }),
    )
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    expect(notify).toHaveBeenCalledWith(
      postedNotice(T0 + 1000, {
        body: 'Ada: Bob hi',
        threadRootId: '$root',
      }),
    )
  })

  it('does not notify when permission is not granted', async () => {
    const { notify, socket } = messageNotificationHarness({
      now: () => T0,
      permission: 'default',
    })
    socket().emitMessage(messageFrame(T0 + 1000))
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    expect(notify).not.toHaveBeenCalled()
  })

  it('stays quiet until message notifications are turned on', async () => {
    const { notify, socket } = messageNotificationHarness({
      now: () => T0,
      enabled: false,
    })
    socket().emitMessage(messageFrame(T0 + 1000))
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    expect(notify).not.toHaveBeenCalled()
  })

  it('uses a plain title when the room has no name', async () => {
    const { notify, socket } = messageNotificationHarness({
      now: () => T0,
      roomName: null,
    })
    socket().emitMessage(messageFrame(T0 + 1000))
    socket().emitMessage(countFrame(1))
    await flushNotifications()
    expect(notify).toHaveBeenCalledWith(
      postedNotice(T0 + 1000, { title: 'New message' }),
    )
  })
})

describe('connectUpdateChecks', () => {
  // A deploy restarts the process the socket runs through, so a reconnect is
  // the earliest evidence that the build may have changed — seconds, without
  // polling. The first connect is not evidence of anything.
  it('checks for a new build on reconnect, not on the first connect', () => {
    vi.useFakeTimers()
    try {
      const sockets: FakeWebSocket[] = []
      const live = createLiveConnection({
        socketFactory: () => {
          const s = new FakeWebSocket()
          sockets.push(s)
          return s.asWebSocket()
        },
      })
      let checks = 0
      const updates = createUpdateChecker({
        currentVersion: 'build-a',
        fetchManifest: () => {
          checks += 1
          return Promise.resolve(null)
        },
      })
      connectUpdateChecks(live, updates)
      live.start()

      sockets[0].emitOpen()
      expect(checks).toBe(0)

      sockets[0].emitClose()
      vi.advanceTimersByTime(1000) // initial backoff
      sockets[1].emitOpen()
      expect(checks).toBe(1)
    } finally {
      vi.useRealTimers()
    }
  })
})

describe('connectTimelineCacheReset', () => {
  /** Only the two members the connector touches; the rest of the graph is irrelevant. */
  function harness(signedIn: boolean) {
    const flag = signal(signedIn)
    let clears = 0
    const dispose = connectTimelineCacheReset(
      { signedIn: computed(() => flag.value) } as Parameters<
        typeof connectTimelineCacheReset
      >[0],
      {
        acquire: () => {
          throw new Error('unused')
        },
        hold: () => {
          throw new Error('unused')
        },
        ingestLive: () => {
          throw new Error('unused')
        },
        forgetAccount: () => {
          throw new Error('unused')
        },
        holdsPoll: () => false,
        applyPoll: () => {},
        clear: () => {
          clears += 1
        },
        hasUnsentWork: false,
        size: 0,
      },
    )
    return { flag, clears: () => clears, dispose }
  }

  it('wipes the warm stores when the session ends', () => {
    const { flag, clears, dispose } = harness(true)
    expect(clears()).toBe(0)

    flag.value = false

    // The service graph outlives a sign-out, so without this a signed-out tab
    // keeps every warm room's messages in memory (ADR 0085 phase 1).
    expect(clears()).toBe(1)
    dispose()
  })

  it('starts from a clean cache when the app boots signed out', () => {
    const { clears, dispose } = harness(false)

    expect(clears()).toBe(1)
    dispose()
  })

  it('settles the flush when signing out with an unsent send staged', async () => {
    // The wipe runs *inside* the reactive flush, and disposing a store that
    // holds a local echo writes a signal. That is only safe while the wipe is
    // idempotent: `clear()` empties the map, so the effect's next pass in the
    // same flush writes nothing. Make it write every pass and @preact/signals
    // gives up after 100 iterations with "Cycle detected" — the flush never
    // reaches a fixed point. Nothing else in this suite has an echo staged at
    // sign-out, which is the only case where the wipe writes at all.
    const auth = {
      getToken: () => 'tok-test',
      onAuthFailure: () => {},
      LoginBootstrap: () => null,
    }
    const api = createApiClient(auth, 'http://axon.test')
    const timelines = createTimelineStoreCache(
      api,
      createMediaService({ auth, baseUrl: 'http://axon.test' }),
    )
    const store = timelines.acquire(ACCT, ROOM)
    const send = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response('', { status: 502 }))
    expect(await store.send('unsent draft')).toBe(false)
    expect(store.events.peek()).toHaveLength(1)
    send.mockRestore()

    const flag = signal(true)
    const dispose = connectTimelineCacheReset(
      { signedIn: computed(() => flag.value) } as Parameters<
        typeof connectTimelineCacheReset
      >[0],
      timelines,
    )

    expect(() => {
      flag.value = false
    }).not.toThrow()
    expect(timelines.size).toBe(0)
    dispose()
  })
})

describe('connectTimelineCacheLive', () => {
  it('routes timeline frames to the warm-store cache, and nothing else', () => {
    let listener: (frame: LiveFrame) => void = () => {}
    const ingested: string[] = []
    const dispose = connectTimelineCacheLive(
      {
        subscribe: (l: (frame: LiveFrame) => void) => {
          listener = l
          return () => {}
        },
      } as unknown as Parameters<typeof connectTimelineCacheLive>[0],
      {
        acquire: () => {
          throw new Error('unused')
        },
        hold: () => {
          throw new Error('unused')
        },
        ingestLive: (event) => {
          ingested.push(event.event_id)
        },
        forgetAccount: () => {
          throw new Error('unused')
        },
        holdsPoll: () => false,
        applyPoll: () => {},
        clear: () => {},
        hasUnsentWork: false,
        size: 0,
      },
    )

    listener({
      type: 'timeline.event',
      accountId: ACCT,
      payload: { event_id: '$1', account_id: ACCT, room_id: ROOM },
    })
    listener({ type: 'device_state.changed', accountId: ACCT, payload: {} })

    expect(ingested).toEqual(['$1'])
    dispose()
  })
})

describe('connectCacheReset', () => {
  function harness(signedIn: boolean) {
    const flag = signal(signedIn)
    const cache = createMemoryCacheStore()
    const dispose = connectCacheReset(
      { signedIn: computed(() => flag.value) } as Parameters<
        typeof connectCacheReset
      >[0],
      cache,
    )
    return { flag, cache, dispose }
  }

  it('wipes every area on sign-out, not only the account that left', async () => {
    const { flag, cache, dispose } = harness(true)
    await cache.write('rooms', 'reader-one', ['a'])
    await cache.write('rooms', 'reader-two', ['b'])
    await cache.write('timelines', 'reader-one', ['c'])

    flag.value = false
    await Promise.resolve()

    expect(await cache.keys('rooms')).toEqual([])
    expect(await cache.keys('timelines')).toEqual([])
    dispose()
  })

  it('drops a cache left behind by an evicted session on a signed-out boot', async () => {
    const cache = createMemoryCacheStore()
    await cache.write('rooms', 'leftover', ['a'])
    const dispose = connectCacheReset(
      { signedIn: computed(() => false) } as Parameters<
        typeof connectCacheReset
      >[0],
      cache,
    )
    await Promise.resolve()

    expect(await cache.keys('rooms')).toEqual([])
    dispose()
  })
})

describe('connectRoomListCacheFlush', () => {
  it('flushes the coalesced room-list write when the page is hidden or unloads', () => {
    const flushCacheWrite = vi.fn()
    const disconnect = connectRoomListCacheFlush({ flushCacheWrite })
    document.dispatchEvent(new Event('visibilitychange'))
    expect(flushCacheWrite).toHaveBeenCalledTimes(1)
    window.dispatchEvent(new Event('pagehide'))
    expect(flushCacheWrite).toHaveBeenCalledTimes(2)

    disconnect()
    document.dispatchEvent(new Event('visibilitychange'))
    window.dispatchEvent(new Event('pagehide'))
    expect(flushCacheWrite).toHaveBeenCalledTimes(2)
  })
})

describe('connectCacheSetting', () => {
  it('erases what is on disk when the setting is turned off', async () => {
    const cacheRoomList = signal(true)
    const cache = createMemoryCacheStore()
    await cache.write('rooms', 'reader', ['a'])
    const dispose = connectCacheSetting(
      { cacheRoomList } as Parameters<typeof connectCacheSetting>[0],
      cache,
    )
    expect(await cache.keys('rooms')).toEqual(['reader'])

    cacheRoomList.value = false
    await Promise.resolve()

    expect(await cache.keys('rooms')).toEqual([])
    dispose()
  })
})

describe('instrumentation at graph construction (ADR 0085 boot summary)', () => {
  afterEach(() => {
    setPerfEnabled(false)
    performance.clearMarks()
  })

  it('records the cache-read marks when perf is on from Settings', () => {
    // The failure this pins is invisible: `App` applies the stored preference
    // in an effect, which runs long after `createServices` has built the rooms
    // store and marked its cache read, so those marks were dropped and the
    // boot summary reported `read=null`. `?perf=1` masked it entirely — it
    // latches inside `perfEnabled()` before any store exists, which is exactly
    // the configuration the e2e lane uses.
    performance.clearMarks()
    testServices({
      storage: memoryStorage({
        'axon.token': 'tok-test',
        'axon.settings': JSON.stringify({ version: 1, perfMarks: true }),
      }),
    })

    const names = performance.getEntriesByType('mark').map((mark) => mark.name)
    expect(names).toContain('axon:rooms:cache:read:start')
  })

  it('stays silent when the preference is off', () => {
    performance.clearMarks()
    testServices({
      storage: memoryStorage({
        'axon.token': 'tok-test',
        'axon.settings': JSON.stringify({ version: 1, perfMarks: false }),
      }),
    })

    const names = performance.getEntriesByType('mark').map((mark) => mark.name)
    expect(names).not.toContain('axon:rooms:cache:read:start')
  })
})

describe('connectEphemeralSenderSessionReset', () => {
  it('resets the sender when the session ends, and not before', () => {
    const flag = signal(true)
    let resets = 0
    const dispose = connectEphemeralSenderSessionReset(
      { signedIn: computed(() => flag.value) } as Parameters<
        typeof connectEphemeralSenderSessionReset
      >[0],
      {
        noteRead: () => {},
        noteTyping: () => {},
        stopTyping: () => {},
        resetSession: () => (resets += 1),
      },
    )
    expect(resets).toBe(0)

    flag.value = false
    expect(resets).toBe(1)
    dispose()
  })

  // The review's reproduction, end to end: a receipt fails transiently, the
  // user signs out during its backoff and signs straight back in. Without the
  // reset, the retry fires while signed out, goes out with no credentials, and
  // its 401 — arriving after the new sign-in — discards the new token.
  it('keeps a stale retry from discarding the token of the next session', async () => {
    vi.useFakeTimers()
    const token = signal<string | null>('tok-old')
    const sent: (string | null)[] = []
    // A holder, not a `let`: TypeScript narrows a closure-assigned `let` to `null`.
    const held: { answerUnauthorized: (() => void) | null } = {
      answerUnauthorized: null,
    }
    const api = createApiClient(
      {
        getToken: () => token.value,
        onAuthFailure: () => {
          token.value = null
        },
        LoginBootstrap: () => null,
      },
      'http://axon.test',
      {
        fetch: (input) => {
          const auth = (input as Request).headers.get('authorization')
          sent.push(auth)
          if (auth === null) {
            // Held, so the 401 lands after the user has signed in again.
            return new Promise<Response>((resolve) => {
              held.answerUnauthorized = () =>
                resolve(new Response('{}', { status: 401 }))
            })
          }
          return Promise.resolve(new Response('{}', { status: 502 }))
        },
      },
      0,
    )
    const sender = createEphemeralSender(api)
    const dispose = connectEphemeralSenderSessionReset(
      { signedIn: computed(() => token.value !== null) } as Parameters<
        typeof connectEphemeralSenderSessionReset
      >[0],
      sender,
    )

    sender.noteRead('acct', '!room:hs', '$a', 100)
    await vi.advanceTimersByTimeAsync(RECEIPT_DEBOUNCE_MS)
    expect(sent).toEqual(['Bearer tok-old'])

    token.value = null // sign out, mid-backoff
    await vi.advanceTimersByTimeAsync(RECEIPT_RETRY_DELAYS_MS[0])
    token.value = 'tok-new' // sign in again
    held.answerUnauthorized?.()
    await vi.advanceTimersByTimeAsync(0)

    expect(sent).toEqual(['Bearer tok-old'])
    expect(token.value).toBe('tok-new')
    dispose()
    vi.useRealTimers()
  })
})

describe('connectRoomsSessionReset', () => {
  function harness(signedIn: boolean) {
    const flag = signal(signedIn)
    let resets = 0
    const { stub } = roomsStub()
    const dispose = connectRoomsSessionReset(
      { signedIn: computed(() => flag.value) } as Parameters<
        typeof connectRoomsSessionReset
      >[0],
      { ...stub, resetSession: () => (resets += 1) },
    )
    return { flag, resets: () => resets, dispose }
  }

  it('abandons the room list when the session ends', () => {
    const { flag, resets, dispose } = harness(true)
    expect(resets()).toBe(0)

    flag.value = false

    // Without this the next reader inherits the previous one's rows, and a
    // request still in flight under the old token is applied — and cached —
    // under the new reader's identity.
    expect(resets()).toBe(1)
    dispose()
  })

  it('does not throw when it runs against an already-clean store', () => {
    // Driven from an effect, so it must be idempotent: an unconditional signal
    // write here would not settle the flush ("Cycle detected").
    const flag = signal(true)
    const services = testServices()
    const dispose = connectRoomsSessionReset(
      { signedIn: computed(() => flag.value) } as Parameters<
        typeof connectRoomsSessionReset
      >[0],
      services.rooms,
    )

    expect(() => {
      flag.value = false
    }).not.toThrow()
    expect(services.rooms.rooms.value).toEqual([])
    dispose()
  })

  it('clears the persisted room-title cache on sign-out', () => {
    // The whole user-visible path: Sign out -> `clearToken` -> `signedIn` ->
    // this effect -> `resetSession`. For a DM the cached title is the other
    // person's display name, and it must not survive the session (#115).
    const storage = memoryStorage({
      'axon.token': 'tok-test',
      'axon.room_titles.v1': JSON.stringify({
        version: 1,
        titles: [['acct/!dm:hs', 'Bob']],
      }),
    })
    const services = testServices({ storage })
    expect(services.auth.signedIn.value).toBe(true)
    expect(storage.getItem('axon.room_titles.v1')).not.toBeNull()

    services.auth.clearToken()

    expect(services.auth.signedIn.value).toBe(false)
    expect(storage.getItem('axon.room_titles.v1')).toBeNull()
    // Sign-out is targeted: unrelated device-local state survives.
    expect(storage.getItem('axon.device_id')).not.toBeNull()
  })
})

describe('connectAttachmentReset', () => {
  it('drops staged files when the session ends', async () => {
    // The user's own files, held in memory with live object urls, in a graph
    // that outlives a sign-out (issue #89). Before retention they died with the
    // composer's unmount and needed nothing said.
    const flag = signal(true)
    let cleared = 0
    const dispose = connectAttachmentReset(
      { signedIn: computed(() => flag.value) } as Parameters<
        typeof connectAttachmentReset
      >[0],
      {
        clearAll: () => {
          cleared += 1
        },
      } as unknown as Parameters<typeof connectAttachmentReset>[1],
    )

    flag.value = false

    expect(cleared).toBe(1)
    dispose()
  })

  it('settles the flush when signing out with files staged', () => {
    // The wipe runs inside the reactive flush, so it must be idempotent:
    // `clearAll()` bumps the staging revision, and a bump that fires even when
    // there was nothing to drop re-triggers this effect, which wipes and bumps
    // again. That flush never reaches a fixed point and @preact/signals aborts
    // it after 100 iterations with "Cycle detected" — which is what an
    // unconditional bump here actually did, in every test that renders the
    // signed-in shell. Staging real files is what makes the wipe write at all.
    const staging = createAttachmentStaging()
    staging.stage('scope', [new File(['x'], 'a.txt', { type: 'text/plain' })])
    expect(staging.batch('scope').items).toHaveLength(1)

    const flag = signal(true)
    const dispose = connectAttachmentReset(
      { signedIn: computed(() => flag.value) } as Parameters<
        typeof connectAttachmentReset
      >[0],
      staging,
    )

    expect(() => {
      flag.value = false
    }).not.toThrow()
    expect(staging.batch('scope').items).toHaveLength(0)
    dispose()
  })
})

it('retains the outbox grant until sign-out commits', async () => {
  const storage = memoryStorage()
  storage.setItem('axon.token', 'remembered-token')
  storage.setItem('axon.token.reader', 'reader')
  const grantKey = 'axon.send-outbox.grant'
  const server = 'https://axon.example.com'
  const grant = JSON.stringify({ id: 'grant', reader: 'reader', server })
  storage.setItem(grantKey, grant)
  const { auth, outbox } = createServices(storage, memoryStorage(), {
    ...browserPlatform(),
    defaultApiBaseUrl: server,
    fetch: async () => Response.json({ data: {} }),
  })
  expect(outbox?.enabled.value).toBe(true)

  const stop = auth.onBeforeSignOut(async () => {
    throw new Error('Could not unregister push notifications')
  })
  expect(await auth.clearToken()).toBe(false)
  expect(auth.signedIn.value).toBe(true)
  expect(storage.getItem(grantKey)).toBe(grant)
  expect(outbox?.enabled.value).toBe(true)

  stop()
  await auth.clearToken()
  expect(auth.signedIn.value).toBe(false)
  expect(storage.getItem(grantKey)).toBeNull()
})

describe('removing one account', () => {
  it("drops that account's warm rooms and borrowed names, and no other's", async () => {
    const OTHER = '6b53f7f0-0000-4000-8000-000000000009'
    const services = createServices(memoryStorage(), memoryStorage(), {
      ...browserPlatform(),
      defaultApiBaseUrl: 'https://axon.example.com',
      // The logout answers, and the accounts refresh after it finds no one.
      fetch: (() =>
        Promise.resolve(
          new Response(JSON.stringify({ data: [] }), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          }),
        )) as unknown as typeof globalThis.fetch,
    })
    const { memberDirectory, memberStores, threadStores, timelines } = services
    for (const account of [ACCT, OTHER]) {
      memberDirectory.record(
        account,
        [
          {
            user_id: '@alice:server',
            membership: 'join',
            display_name: 'Alice',
          } as Parameters<typeof memberDirectory.record>[1][number],
        ],
        memberDirectory.epoch(account),
      )
      memberStores.acquire(account, ROOM)
      threadStores.acquire(account, ROOM)
      timelines.acquire(account, ROOM)
    }

    // Accounts → Log out: the session itself stays signed in.
    expect(await services.accounts.logout(ACCT)).toBe(true)

    expect(memberDirectory.lookup(ACCT, '@alice:server')).toBeUndefined()
    expect(memberDirectory.lookup(OTHER, '@alice:server')).toBeDefined()
    expect(memberStores.size).toBe(1)
    expect(threadStores.size).toBe(1)
    expect(timelines.size).toBe(1)
  })
})

describe('OAuth client identity from the platform', () => {
  it('takes the client id and callback from the same place', async () => {
    // The bug this exists for: the shell overrode the redirect URI but kept
    // the build-time `axon-web` client id, and the server allow-lists URIs
    // *per client id* — so the pair was unregistered and every sign-in died
    // at `/v1/oauth/authorize`, which names which half was wrong (#399).
    // Half-configuring is the whole failure mode, so assert both together.
    const navigated: string[] = []
    const services = createServices(memoryStorage(), memoryStorage(), {
      ...browserPlatform(),
      defaultApiBaseUrl: 'https://axon.example.com',
      oauthClient: {
        clientId: 'axon-desktop',
        redirectUri: 'org.matrixaxon.axon:/oauth/callback',
      },
      openExternal: (url) => {
        navigated.push(url)
        return Promise.resolve()
      },
      fetch: (() =>
        Promise.resolve(
          new Response(JSON.stringify({ data: [{ provider: 'google' }] }), {
            status: 200,
            headers: { 'content-type': 'application/json' },
          }),
        )) as unknown as typeof globalThis.fetch,
    })

    // `startSignIn` refuses a provider the list does not name, so discovery
    // has to have run — which is also how a packaged build learns it.
    await services.auth.oauth.discoverProviders()
    await services.auth.oauth.startSignIn('google')

    // `startSignIn` rejects for an unknown provider before navigating, so an
    // empty list here would make this vacuous.
    expect(navigated).toHaveLength(1)
    const authorize = new URL(navigated[0])
    expect(authorize.searchParams.get('client_id')).toBe('axon-desktop')
    expect(authorize.searchParams.get('redirect_uri')).toBe(
      'org.matrixaxon.axon:/oauth/callback',
    )
  })
})
