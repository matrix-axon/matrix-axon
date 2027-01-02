import { createMemberDirectory } from '../stores/member-directory'
import { createMembersStoreCache } from '../stores/members'
import { createThreadsStoreCache } from '../stores/threads'
import { signal } from '@preact/signals'
import { createServerCapabilities } from '../stores/capabilities'
import { createApiClient } from '../api/client'
import { createCompositeAuthProvider } from '../auth/composite'
import type { OAuthProviderConfig } from '../auth/oauth'
import type { CacheStore } from '../stores/cache-store'
import { browserPlatform, type Platform } from '../platform'
import {
  connectCacheReset,
  connectCacheSetting,
  connectRoomsSessionReset,
  connectMatrixOAuthQrSessionReset,
  connectEphemeralSenderSessionReset,
  connectMarkReadSessionReset,
  connectInvitesSessionReset,
  connectLiveInvites,
  connectLiveVerification,
  connectVerificationSessionReset,
  connectLiveRooms,
  connectLiveThreadUnread,
  connectEphemeralPassthrough,
  connectReadMarkers,
  connectAttachmentReset,
  connectLinkPreviewCacheReset,
  connectLinkedEventCacheReset,
  connectThreadReadMarkers,
  connectRoomCachesReset,
  forgetAccountCaches,
  connectTimelineCacheLive,
  connectTimelineCacheReset,
  connectPolls,
  connectUnreadCounts,
  connectUpdateChecks,
  type AppServices,
} from '../services'
import { setPerfEnabled } from '../perf'
import { createAccountsStore } from '../stores/accounts'
import { createMatrixOAuthBrowserStore } from '../stores/matrix-oauth-browser'
import {
  createMatrixOAuthQrGrantStore,
  createMatrixOAuthQrStore,
} from '../stores/matrix-oauth-qr'
import { createDeviceStateStore } from '../stores/device-state'
import { createEphemeralStore } from '../stores/ephemeral'
import { createEphemeralSender } from '../stores/ephemeral-sender'
import { createMarkReadStore } from '../stores/mark-read'
import { createMediaService } from '../media/media-service'
import { createStreamTickets } from '../media/stream-ticket'
import { createLiveConnection } from '../stores/live-connection'
import { createFavouriteStore } from '../stores/favourites'
import { createMessageGestureStore } from '../stores/message-gestures'
import { createSpaceOrderStore } from '../stores/space-order'
import { cacheNamespace, createMemoryCacheStore } from '../stores/cache-store'
import { createTelemetryStore } from '../stores/telemetry'
import { createRoomListCache } from '../stores/room-list-cache'
import { createInvitesStore } from '../stores/invites'
import { createVerificationStore } from '../stores/verification'
import { createRoomsStore } from '../stores/rooms'
import { createSearchStore } from '../stores/search'
import { createSettingsStore } from '../stores/settings'
import { createLinkPreviewCache } from '../composer-link-previews'
import { createLinkedEventCache } from '../linked-events'
import { createRoomDetailsStore } from '../stores/room-details'
import { createNotificationDefaultsStore } from '../stores/notification-defaults'
import { createImagePacksStore } from '../stores/image-packs'
import { createRoomNotificationModeStore } from '../stores/room-notification-mode'
import { createRoomMembersStore } from '../stores/room-members'
import { createSpaceBrowseStore } from '../stores/space-browse'
import { createSpacesStore } from '../stores/spaces'
import {
  createThreadUnreadStore,
  type ActiveThread,
} from '../stores/thread-unread'
import { createPollsStore } from '../stores/polls'
import { createNewPollsStore } from '../stores/new-polls'
import { createRedactPowerStore } from '../stores/redact-power'
import { createTimelineStoreCache } from '../stores/timeline-cache'
import {
  createUpdateChecker,
  type VersionManifest,
} from '../stores/update-check'
import { createAttachmentStaging } from '../media/attachment-staging'
import { createBrowserQrAdapter, type BrowserQrAdapter } from '../qr/browser-qr'
import { FakeWebSocket } from './fake-socket'
import { memoryStorage } from './memory-storage'

/** msw handlers in component tests register against this origin. */
export const TEST_BASE_URL = 'http://axon.test'

/** Deactivated-shaped `AccountDto.backup` (ADR 0098). Typed fixtures need it. */
export const UNKNOWN_BACKUP = {
  exists_on_server: null,
  this_device_uploading: false,
  backup_state: 'unknown',
  recovery_state: 'unknown',
} as const

/**
 * The real service graph over an in-memory storage and the msw base URL —
 * what `createServices` builds in production, minus the browser globals.
 */
export function testServices(
  options: {
    token?: string | null
    oauthProviders?: readonly OAuthProviderConfig[]
    pendingStorage?: Storage
    storage?: Storage
    /**
     * A pre-seeded durable cache (ADR 0085 phase 2). Defaults to an empty
     * in-memory adapter, so every graph exercises the real cache path with no
     * `fake-indexeddb` and no jsdom IDB quirks.
     */
    cache?: CacheStore
    /**
     * What the origin reports as its build. Defaults to learning nothing, so
     * no test sees an update — or a reload — it did not ask for.
     */
    versionManifest?: () => Promise<VersionManifest | null>
    /** The build the bundle claims to be, for update comparisons. */
    currentVersion?: string
    /** Injectable browser boundary for QR page interaction tests. */
    qr?: BrowserQrAdapter
    /**
     * Wall clock for hidden durations and the thread-unread store's
     * `reconcileSummary` recency window. Defaults to `Date.now`.
     */
    now?: () => number
    mobile?: boolean
    /**
     * Overrides on the platform seam, for the surfaces that behave differently
     * in the packaged shell. Defaults to the browser platform, so every
     * existing test keeps the behavior it was written against.
     */
    platform?: Partial<Platform>
    /** The OAuth hand-off, as a shell injects it; absent, sign-in navigates. */
    navigate?: (url: string) => void | Promise<void>
  } = {},
): AppServices & { sockets: FakeWebSocket[] } {
  const storage =
    options.storage ??
    memoryStorage(
      options.token === null
        ? {}
        : { 'axon.token': options.token ?? 'tok-test' },
    )
  const auth = createCompositeAuthProvider({
    providers: options.oauthProviders ?? [],
    baseUrl: TEST_BASE_URL,
    storage,
    // Isolate the session tier too: without this, session-mode token writes
    // (rememberMe=false) land in jsdom's real shared `window.sessionStorage`
    // and leak signed-in state across tests.
    sessionStorage: memoryStorage(),
    pendingStorage: options.pendingStorage ?? memoryStorage(),
    appleSignIn: options.platform?.appleSignIn,
    navigate: options.navigate,
  })
  const api = createApiClient(auth, TEST_BASE_URL)
  const media = createMediaService({ auth, baseUrl: TEST_BASE_URL })
  // Not asked at sign-in here, so a test makes no request it did not
  // handle; one that needs an answer calls `refresh` against its handler.
  const capabilities = createServerCapabilities(api)
  const polls = createPollsStore(api)
  const timelines = createTimelineStoreCache(
    api,
    media,
    undefined,
    capabilities,
    undefined,
    polls,
  )
  const memberDirectory = createMemberDirectory()
  const memberStores = createMembersStoreCache(api, memberDirectory)
  const threadStores = createThreadsStoreCache(api)
  const attachments = createAttachmentStaging()
  const settings = createSettingsStore(storage)
  // Mirrors `createServices`: instrumentation on before the stores that mark.
  if (settings.perfMarks.peek()) {
    setPerfEnabled(true)
  }
  const accounts = createAccountsStore(api, async (accountId) => {
    forgetAccountCaches(accountId, {
      timelines,
      memberStores,
      memberDirectory,
      threadStores,
    })
  })
  const matrixOAuthQr = createMatrixOAuthQrStore(api, accounts, {
    storage: options.pendingStorage ?? memoryStorage(),
    // Interaction tests finish inside Testing Library's 1s waitFor. The
    // production 1s poll races that window once the service graph does any
    // extra mount work (verification store). e2e covers live polling.
    pollDelayMs: 30_000,
  })
  const matrixOAuthQrGrant = createMatrixOAuthQrGrantStore(api, {
    storage: options.pendingStorage ?? memoryStorage(),
  })
  const matrixOAuthBrowser = createMatrixOAuthBrowserStore(api, accounts, {
    storage: options.pendingStorage ?? memoryStorage(),
    // As for QR above: interaction tests drive polls themselves.
    pollDelayMs: 30_000,
  })
  const qr = options.qr ?? createBrowserQrAdapter()
  const cache = options.cache ?? createMemoryCacheStore()
  const telemetry = createTelemetryStore({
    cache,
    enabled: () => false,
  })
  const rooms = createRoomsStore(
    api,
    storage,
    createRoomListCache({
      cache,
      namespace: () =>
        Promise.resolve(auth.getToken()).then(
          (token) => cacheNamespace(TEST_BASE_URL, token),
          () => null,
        ),
      enabled: () => settings.cacheRoomList.peek(),
    }),
    {
      memberDirectory,
    },
  )
  const search = createSearchStore(api)
  const threadUnread = createThreadUnreadStore(
    options.now ?? (() => Date.now()),
    rooms.isHiddenRoom,
  )
  const ephemeral = createEphemeralStore()
  const ephemeralSender = createEphemeralSender(api)
  // An inert socket: `start()` builds one but nothing drives its handshake, so
  // no frames flow unless a test reaches for the fake and emits them. jsdom has
  // no real `WebSocket`, so this keeps the graph constructible everywhere.
  // Created sockets are collected on `sockets` so a test can drive frames:
  // `services.live.start(); services.sockets[0].emitOpen(); …emitMessage(…)`.
  const sockets: FakeWebSocket[] = []
  const live = createLiveConnection({
    mobile: options.mobile,
    now: options.now,
    socketFactory: () => {
      const socket = new FakeWebSocket()
      sockets.push(socket)
      return socket.asWebSocket()
    },
  })
  const activeRoom = signal<string | null>(null)
  const activeThread = signal<ActiveThread | null>(null)
  const readActivity = {
    resumes: signal(0),
    canAutoRead: () => true,
    recordInteraction: () => {},
    connect: () => () => {},
  }
  const composerFocus = signal(0)
  const deviceState = createDeviceStateStore(api, live, storage)
  const markRead = createMarkReadStore({
    api,
    rooms,
    deviceState,
    threadUnread,
  })
  const messageGestures = createMessageGestureStore(
    api,
    live,
    deviceState.deviceId,
  )
  // Constructed, not started. `connectFavouriteSession` is what arms the
  // one-shot pin migration, and calling it here would PUT from every harness
  // that happens to hold a local pin. Same for space order: `hydrate` is the
  // production start, and a GET from the shared graph would 404 in tests that
  // never touch the rail.
  const favourites = createFavouriteStore({
    api,
    live,
    rooms,
    settings,
    accounts,
  })
  const spaceOrder = createSpaceOrderStore(
    api,
    live,
    deviceState.deviceId,
    settings,
  )
  // Component tests opt in by calling `hydrate` (Settings does this itself).
  // Auto-hydrating every shared harness would add an unrelated preference GET
  // to hundreds of MSW tests that are deliberately scoped to another route.
  const spaces = createSpacesStore(
    api,
    rooms,
    live,
    settings.roomAccountFilter,
    accounts,
    settings.expandedSpacePaths,
  )
  const roomDetails = createRoomDetailsStore(api, live)
  const roomNotificationMode = createRoomNotificationModeStore(api, live)
  const notificationDefaults = createNotificationDefaultsStore(api, live)
  const imagePacks = createImagePacksStore(api, live)
  const updates = createUpdateChecker({
    currentVersion: options.currentVersion ?? 'test-build',
    fetchManifest: options.versionManifest ?? (() => Promise.resolve(null)),
  })
  const invites = createInvitesStore(api, rooms)
  const verification = createVerificationStore(api)
  connectUnreadCounts(live, rooms)
  connectLiveRooms(live, rooms)
  connectLiveInvites(live, invites)
  connectInvitesSessionReset(auth, invites)
  connectEphemeralSenderSessionReset(auth, ephemeralSender)
  connectMarkReadSessionReset(auth, markRead)
  connectLiveVerification(live, verification, accounts)
  connectVerificationSessionReset(auth, verification)
  // `() => 0`: the replay gate is off in the shared harness so a test can emit a
  // `timeline.event` frame with any `origin_ts` and see it badge. Tests that
  // exercise the gate build their own graph (`services.test.ts`).
  connectLiveThreadUnread(
    live,
    rooms,
    accounts,
    threadUnread,
    activeThread,
    readActivity.canAutoRead,
    () => 0,
  )
  connectEphemeralPassthrough(live, ephemeral)
  connectReadMarkers(live, deviceState, rooms)
  connectThreadReadMarkers(live, threadUnread, deviceState)
  connectTimelineCacheLive(live, timelines)
  connectTimelineCacheReset(auth, timelines)
  const newPolls = createNewPollsStore(api)
  const redactPower = createRedactPowerStore(api, live)
  connectPolls(auth, live, { polls, newPolls, redactPower }, timelines)
  connectRoomCachesReset(auth, { memberStores, memberDirectory, threadStores })
  connectCacheReset(auth, cache)
  connectRoomsSessionReset(auth, rooms, spaces)
  connectMatrixOAuthQrSessionReset(
    auth,
    matrixOAuthQr,
    matrixOAuthQrGrant,
    matrixOAuthBrowser,
  )
  connectCacheSetting(settings, cache)
  connectUpdateChecks(live, updates)
  connectAttachmentReset(auth, attachments)
  const linkPreviews = createLinkPreviewCache()
  connectLinkPreviewCacheReset(auth, linkPreviews)
  const linkedEvents = createLinkedEventCache(api)
  connectLinkedEventCacheReset(auth, linkedEvents)
  return {
    auth,
    api,
    media,
    streamTickets: createStreamTickets({
      api,
      baseUrl: TEST_BASE_URL,
      platform: { ...browserPlatform(), ...options.platform },
    }),
    updates,
    timelines,
    polls,
    newPolls,
    redactPower,
    memberStores,
    memberDirectory,
    threadStores,
    cache,
    telemetry,
    attachments,
    linkPreviews,
    capabilities,
    linkedEvents,
    settings,
    encryptionRecovery: signal(null),
    timelineMediaExpanded: signal(true),
    accounts,
    matrixOAuthQr,
    matrixOAuthQrGrant,
    matrixOAuthBrowser,
    qr,
    rooms,
    invites,
    verification,
    spaces,
    roomDetails,
    roomNotificationMode,
    notificationDefaults,
    imagePacks,
    roomMembers: createRoomMembersStore(api, live),
    railSpaceBrowse: createSpaceBrowseStore(api, live),
    search,
    threadUnread,
    live,
    deviceState,
    messageGestures,
    favourites,
    spaceOrder,
    ephemeral,
    ephemeralSender,
    markRead,
    activeRoom,
    activeThread,
    readActivity,
    composerFocus,
    platform: { ...browserPlatform(), ...options.platform },
    remotePushError: signal(null),
    sockets,
  }
}
