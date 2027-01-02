import {
  createSendOutbox,
  indexedDbOutbox,
  type SendOutbox,
} from './stores/send-outbox'
import { effect, signal, untracked, type Signal } from '@preact/signals'
import {
  connectCapabilities,
  createServerCapabilities,
  type ServerCapabilities,
} from './stores/capabilities'
import { createContext } from 'preact'
import { useContext } from 'preact/hooks'
import { exec } from 'preact-iso/router'
import {
  appCacheDatabaseName,
  appIndexedDb,
  appLocalStorage,
  appSessionStorage,
  currentAppPathname,
} from './app-base'
import { createApiClient, inBackground, type ApiClient } from './api/client'
import {
  ACCOUNT_OWN_IDENTITY_CHANGED,
  ACCOUNT_STATE_CHANGED,
  deviceStateChange,
  ephemeralPassthrough,
  inviteAdded,
  inviteRemoved,
  notificationSettingsChanged,
  pollChange,
  roomDisplayNameChange,
  timelineEvent,
  unreadCountsChange,
  verificationFrame,
  type LiveFrame,
} from './api/frames'
import { openLiveSocket } from './api/ws'
import { setPerfApiBase, setPerfEnabled, setTelemetrySink } from './perf'
import {
  browserPlatform,
  isInstalledDisplay,
  isMobileShell,
  isTauriRuntime,
  type Platform,
} from './platform'
import { markdownToPlainText } from './markdown/markdown'
import {
  messageNotificationBody,
  subscribeNotificationPermission,
  type NotificationPermissionState,
} from './platform/notifications'
import { deletePushRegistration, putPushRegistration } from './push/http'
import { createPushRegistration } from './push/registration'
import { readStoredServerUrl } from './server-url'
import {
  createCompositeAuthProvider,
  type CompositeAuthProvider,
} from './auth/composite'
import { parseOAuthProviders } from './auth/oauth'
import { createAccountsStore, type AccountsStore } from './stores/accounts'
import {
  createMatrixOAuthBrowserStore,
  type MatrixOAuthBrowserStore,
} from './stores/matrix-oauth-browser'
import {
  createMatrixOAuthQrGrantStore,
  createMatrixOAuthQrStore,
  type MatrixOAuthQrGrantStore,
  type MatrixOAuthQrStore,
} from './stores/matrix-oauth-qr'
import { createDeviceStateCache } from './stores/device-state-cache'
import {
  createDeviceStateStore,
  DRAFTS_NAMESPACE,
  parseThreadReadMarker,
  READ_MARKERS_NAMESPACE,
  THREAD_READ_MARKERS_NAMESPACE,
  type DeviceStateStore,
} from './stores/device-state'
import {
  createEphemeralStore,
  walkReceiptContent,
  type EphemeralStore,
} from './stores/ephemeral'
import {
  createEphemeralSender,
  type EphemeralSender,
} from './stores/ephemeral-sender'
import { createMarkReadStore, type MarkReadStore } from './stores/mark-read'
import { createMediaService, type MediaService } from './media/media-service'
import { createStreamTickets, type StreamTickets } from './media/stream-ticket'
import {
  createLiveConnection,
  type LiveConnection,
} from './stores/live-connection'
import {
  createMessageGestureStore,
  type MessageGestureStore,
} from './stores/message-gestures'
import {
  cacheNamespace,
  createIndexedDbCacheStore,
  requestPersistentStorage,
  type CacheStore,
} from './stores/cache-store'
import { roomKey, roomTitle } from './stores/room-list'
import { threadRootId } from './stores/threads'
import { createRoomListCache } from './stores/room-list-cache'
import { createTelemetryStore, type TelemetryStore } from './stores/telemetry'
import { isRoomUnreadEvent, type EventDto } from './stores/timeline'
import { createInvitesStore, type InvitesStore } from './stores/invites'
import {
  createVerificationStore,
  type VerificationStore,
} from './stores/verification'
import { createFavouriteStore, type FavouriteStore } from './stores/favourites'
import {
  countFromRoom,
  createRoomsStore,
  type RoomsStore,
} from './stores/rooms'
import {
  createSpaceOrderStore,
  type SpaceOrderStore,
} from './stores/space-order'
import { createSearchStore, type SearchStore } from './stores/search'
import { createSettingsStore, type SettingsStore } from './stores/settings'
import {
  createLinkPreviewCache,
  type LinkPreviewCache,
} from './composer-link-previews'
import { createLinkedEventCache, type LinkedEventCache } from './linked-events'
import {
  createRoomDetailsStore,
  type RoomDetailsStore,
} from './stores/room-details'
import {
  createNotificationDefaultsStore,
  type NotificationDefaultsStore,
} from './stores/notification-defaults'
import {
  createImagePacksStore,
  type ImagePacksStore,
} from './stores/image-packs'
import {
  createRoomNotificationModeStore,
  type RoomNotificationModeStore,
} from './stores/room-notification-mode'
import {
  createRoomMembersStore,
  type RoomMembersStore,
} from './stores/room-members'
import {
  createSpaceBrowseStore,
  type SpaceBrowseStore,
} from './stores/space-browse'
import { createSpacesStore, type SpacesStore } from './stores/spaces'
import {
  createThreadUnreadStore,
  type ActiveThread,
  type ThreadUnreadStore,
} from './stores/thread-unread'
import {
  createTimelineStoreCache,
  type TimelineStoreCache,
} from './stores/timeline-cache'
import { createPollsStore, type PollsStore } from './stores/polls'
import { createNewPollsStore, type NewPollsStore } from './stores/new-polls'
import {
  createRedactPowerStore,
  type RedactPowerStore,
} from './stores/redact-power'
import {
  createMemberDirectory,
  type MemberDirectory,
} from './stores/member-directory'
import {
  createMembersStoreCache,
  type MembersStoreCache,
} from './stores/members'
import {
  createThreadsStoreCache,
  type ThreadsStoreCache,
} from './stores/threads'
import {
  createUpdateChecker,
  fetchVersionManifest,
  versionManifestPath,
  type UpdateChecker,
} from './stores/update-check'
import { BUILD_INFO } from './build-info'
import {
  createIncomingShareStore,
  type IncomingShareStore,
} from './incoming-share/store'
import { connectIncomingShareSession } from './incoming-share/session'
import {
  createAttachmentStaging,
  type AttachmentStaging,
} from './media/attachment-staging'
import { createBrowserQrAdapter, type BrowserQrAdapter } from './qr/browser-qr'
import { createReadActivity, type ReadActivity } from './read-activity'

/**
 * The app's service graph — auth seam, API client, and stores — built once at
 * startup and provided via context. Tests build the same graph over msw and
 * an in-memory storage; components never construct services themselves.
 */
export interface EncryptionRecoveryTarget {
  accountId: string
  userId: string
  homeserverUrl: string
  mode: 'setup' | 'reset'
  resumeAfterSignIn?: true
}

export interface AppServices {
  incomingShares?: IncomingShareStore | null
  auth: CompositeAuthProvider
  api: ApiClient
  settings: SettingsStore
  /** Session-only timeline presentation, shared across rooms and threads. */
  timelineMediaExpanded: Signal<boolean>
  /** The shell owns the dialog so navigation cannot lose its one-time response. */
  encryptionRecovery: Signal<EncryptionRecoveryTarget | null>
  accounts: AccountsStore
  matrixOAuthQr: MatrixOAuthQrStore
  matrixOAuthQrGrant: MatrixOAuthQrGrantStore
  matrixOAuthBrowser: MatrixOAuthBrowserStore
  qr: BrowserQrAdapter
  rooms: RoomsStore
  invites: InvitesStore
  verification: VerificationStore
  spaces: SpacesStore
  /** The typed detail reads behind Room Information (ADR 0133). */
  roomDetails: RoomDetailsStore
  /** The notification mode Room Information shows and slash commands set (ADR 0145). */
  roomNotificationMode: RoomNotificationModeStore
  /** Each account's notification defaults, for Settings (ADR 0145 § 5). */
  notificationDefaults: NotificationDefaultsStore
  /** Each account's image packs, for Settings, and when they change (ADR 0156). */
  imagePacks: ImagePacksStore
  roomMembers: RoomMembersStore
  railSpaceBrowse: SpaceBrowseStore
  search: SearchStore
  threadUnread: ThreadUnreadStore
  live: LiveConnection
  deviceState: DeviceStateStore
  /** Axon-wide, cross-device mobile message gesture bindings (ADR 0104). */
  messageGestures: MessageGestureStore
  /** Matrix `m.favourite` writes and the one-shot local-pin migration (ADR 0103). */
  favourites: FavouriteStore
  /** Instance `space_order`, mirrored into `settings.spaceOrder` (ADR 0103). */
  spaceOrder: SpaceOrderStore
  ephemeral: EphemeralStore
  /** Outbound read receipts + typing notices to the homeserver (ADR 0067/0068). */
  ephemeralSender: EphemeralSender
  /** Marks rooms read that the user cleared without opening them (ADR 0153). */
  markRead: MarkReadStore
  media: MediaService
  /** Stream tickets for video and audio previews (ADR 0139 § 6). */
  streamTickets: StreamTickets
  /**
   * Watches the origin for a newer web build (ADR 0087). Detection only — the
   * reload policy lives in `startAutoRefresh` (`src/update-refresh.ts`).
   */
  updates: UpdateChecker
  /**
   * Warm per-room timeline stores across room switches (ADR 0085 phase 1).
   * `RoomPage` acquires from here instead of building a store per mount.
   */
  timelines: TimelineStoreCache
  /** Re-reads the polls on screen as they change, votes and ends (ADR 0155). */
  polls: PollsStore
  /** Polls the user has filled in and not sent yet. */
  newPolls: NewPollsStore
  /** Whose polls the account may end, besides its own. */
  redactPower: RedactPowerStore
  outbox?: SendOutbox
  /**
   * Warm per-room member stores across room switches, so a return visit paints
   * names rather than raw ids. `RoomPage` acquires from here.
   */
  memberStores: MembersStoreCache
  /**
   * Names and avatars learned from every member list, lent to a room whose own
   * list has not landed yet.
   */
  memberDirectory: MemberDirectory
  /**
   * Warm per-room thread stores, so a return visit does not re-fetch every
   * thread root. `RoomPage` acquires from here.
   */
  threadStores: ThreadsStoreCache
  /**
   * The durable on-device content cache (ADR 0085 phase 2). Stores reach it
   * through narrow ports (`RoomListCache`); it is exposed here for the
   * lifecycle wiring — the sign-out wipe and the setting — and for phase 3.
   */
  cache: CacheStore
  /**
   * Durable performance summaries, for reading a slow load back after the
   * fact rather than needing a screen recording running when it happens.
   */
  telemetry: TelemetryStore
  /**
   * Files staged in a composer but not sent (issue #89). Out here rather than
   * in the composer because `RoomPage` unmounts whenever the route leaves a
   * room — on a phone, every room change.
   */
  attachments: AttachmentStaging
  /**
   * Composer link-preview results, shared by every composer (ADR 0132 § 5).
   * In the graph for the same reason as `attachments`, and wiped on sign-out
   * by `connectLinkPreviewCacheReset`.
   */
  linkPreviews: LinkPreviewCache
  /** What this Axon server supports (ADR 0132 § 8), asked once signed in. */
  capabilities: ServerCapabilities
  /**
   * Matrix-link card reads for the session (ADR 0138 § 5), shared by every
   * timeline and wiped on sign-out by `connectLinkedEventCacheReset`.
   */
  linkedEvents: LinkedEventCache
  /**
   * The room the user is currently viewing (`accountId/roomId`), or `null`.
   * Set by `RoomPage`; `RoomList` reads it to mark the open row.
   */
  activeRoom: Signal<string | null>
  /** The open thread panel, whose live replies are quiet while Axon is active. */
  activeThread: Signal<ActiveThread | null>
  readActivity: ReadActivity
  /**
   * Bumped to pull focus back to the open room's composer (ADR 0078) — the
   * staged Escape's last stage, and where the room list's Escape lands. A
   * counter rather than a method so the composer can react to it as a signal;
   * the thread panel's composer deliberately ignores it.
   */
  composerFocus: Signal<number>
  /**
   * How this build leaves the page (ADR 0102 § 2). Exposed on the graph so
   * components can reach it — saving an attachment and opening an external
   * link both need the shell's help in a packaged build and neither has a
   * working browser default there.
   */
  platform: Platform
  /**
   * Why the last remote-push registration failed, or `null` when the last
   * attempt succeeded or this platform does not register.
   *
   * A failure here does not turn message notifications off. That checkbox is
   * also the local toast.
   */
  remotePushError: Signal<string | null>
}

/** The room page's route, as `app.tsx` mounts it. */
export const ROOM_ROUTE = '/:accountId/rooms/:roomId'

/**
 * Whether `pathname` is a room (`ROOM_ROUTE`, matched as the router matches
 * it). A launch straight into one holds room-list previews until its first
 * page is in (issue #278): the cached rows paint first and would otherwise
 * send their preview reads ahead of the page the user is looking at.
 */
export function isRoomRoute(pathname: string): boolean {
  return exec(pathname, ROOM_ROUTE) !== undefined
}

/**
 * Which server this client talks to, or `null` if that is not yet known
 * (ADR 0102 § 3). Resolution order: what the user configured, then
 * `VITE_AXON_SERVER_URL` baked in at build time, then the platform's own
 * default — the app's own base in a browser (`/`, or `/axon/` under a path,
 * ADR 0144), nothing in a packaged shell.
 *
 * `null` is only reachable on a platform with no same-origin API to fall back
 * on, and it means "ask": `AppRoot` renders the setup screen instead of the
 * app. A browser build can never see it, which is why nobody is ever asked
 * for a URL in a deployment that serves the SPA and the API together.
 */
export function resolveApiBaseUrl(
  storage: Storage = appLocalStorage(),
  platform: Pick<Platform, 'defaultApiBaseUrl'> = browserPlatform(),
): string | null {
  return (
    readStoredServerUrl(storage) ??
    import.meta.env.VITE_AXON_SERVER_URL ??
    platform.defaultApiBaseUrl
  )
}

/**
 * The base the service graph is built on. This is the one accessor every
 * server-base-URL consumer (HTTP client, media, OAuth's `baseUrl`, WebSocket)
 * goes through.
 *
 * Falls back to `'/'` rather than propagating `null`, because by the time this
 * runs the setup gate has already established that a base exists — everything
 * downstream wants a `string`, and threading an unreachable `null` through all
 * of it would buy nothing. `resolveApiBaseUrl` is the honest answer; this is
 * the value.
 */
export function apiBaseUrl(
  storage: Storage = appLocalStorage(),
  platform: Pick<Platform, 'defaultApiBaseUrl'> = browserPlatform(),
): string {
  return resolveApiBaseUrl(storage, platform) ?? '/'
}

function oauthClientId(): string {
  return import.meta.env.VITE_AXON_OAUTH_CLIENT_ID ?? 'axon-web'
}

/**
 * The OAuth redirect callback's origin. Unset, same-origin (today's default).
 * A future Tauri build (M-W12) would set this to a deep-link scheme instead
 * of implementing that here — see `OAuthAuthOptions.redirectUriBase`.
 */
function oauthRedirectUriBase(): string {
  return import.meta.env.VITE_AXON_OAUTH_REDIRECT_URI ?? window.location.origin
}

/** Apply server-derived room unread counts from the live bus (ADR 0070). */
export function connectUnreadCounts(
  live: LiveConnection,
  rooms: RoomsStore,
): () => void {
  return live.subscribe((frame) => {
    const counts = unreadCountsChange(frame)
    if (counts === null) {
      return
    }
    rooms.noteUnreadCounts(
      frame.accountId,
      counts.roomId,
      counts.notificationCount,
      counts.highlightCount,
      counts.messageCount,
    )
  })
}

/**
 * How far before this connection was wired a homeserver timestamp may sit and
 * still count as live — a reply's `origin_ts` for the badge, a receipt's `ts`
 * for a thread read elsewhere. Covers homeserver clock skew and the gap between
 * graph construction and the first frame; anything older is a replay, not news.
 */
const LIVE_THREAD_REPLAY_SLACK_MS = 5 * 60_000

/**
 * Feed live replies into the unread-thread store. An open thread can suppress
 * the live badge while automatic reads are allowed, since `ThreadPanel` can
 * acknowledge the replies.
 *
 * A `timeline.event` frame is not proof the event is new. After an axon restart
 * or a gappy sliding-sync resume the initial per-room sync window is replayed on
 * the live bus (only back-pagination is suppressed server-side, `engine.rs`), so
 * a room dormant for months re-delivers its last reply as if it just arrived —
 * enough on its own to light up a years-old thread here. The live badge
 * therefore speaks only for replies stamped at or after this connection was
 * wired; `reconcileSummary`, which weighs a summary against the read markers on
 * room entry, is what surfaces anything older.
 */
export function connectLiveThreadUnread(
  live: LiveConnection,
  rooms: RoomsStore,
  accounts: AccountsStore,
  threadUnread: ThreadUnreadStore,
  activeThread: Signal<ActiveThread | null>,
  canAutoRead: () => boolean,
  now: () => number = () => Date.now(),
): () => void {
  const liveSince = now() - LIVE_THREAD_REPLAY_SLACK_MS
  return live.subscribe((frame) => {
    const event = timelineEvent(frame)
    if (event === null) {
      return
    }
    if (event.origin_ts < liveSince) {
      return
    }
    const room = rooms.rooms.value.find(
      (candidate) =>
        candidate.account_id === event.account_id &&
        candidate.room_id === event.room_id,
    )
    // Two sources for "which user is me on this account": the accounts store
    // (keyed by the frame's account_id) with the room row as fallback. With
    // neither loaded yet the sender can't be attributed, and an unattributable
    // reply must not badge — it could be the user's own send from another
    // device; a genuinely-unread thread resurfaces on the next reply or via
    // summary reconciliation.
    const ownUserId =
      accounts.accounts.value.find((a) => a.account_id === event.account_id)
        ?.user_id ??
      room?.account_user_id ??
      null
    if (ownUserId === null) {
      return
    }
    threadUnread.recordLiveEvent(event, {
      roomTitle:
        room === undefined
          ? event.room_id
          : roomTitle(room, rooms.titles.value),
      ownUserId,
      activeThread: canAutoRead() ? activeThread.value : null,
    })
  })
}

/** How many event ids one session remembers, so a replay cannot toast twice. */
const NOTIFIED_EVENT_LIMIT = 2000
const HANDLED_FLUSH_MS = 1_000

/**
 * Event ids already handled, including ones a delivered remote alert named.
 * Survives a cold start so the reconnect slack does not toast them again.
 */
export const NOTIFICATION_HANDLED_KEY = 'axon.notification-handled'

/** How long the delivered-notification read may block toasts. */
const RESUME_READ_TIMEOUT_MS = 5_000

/** A reader for alerts the OS is still showing, and the durable handled set. */
export interface NotificationResume {
  storage?: Storage
  readDeliveredEventIds?: () => Promise<readonly string[]>
  onVisible?: (listener: () => void) => () => void
}

/**
 * Whether a message that arrives while Axon is on screen is posted
 * (Settings → Notifications). On screen means the document is visible and
 * the window has focus. `isVisible` defaults to the document's visibility;
 * tests replace it. Focus is the notifier's own `isFocused`.
 */
export interface NotificationVisibility {
  notifyWhileVisible: () => boolean
  isVisible?: () => boolean
}

/**
 * How long an event and its count frame may wait for each other. Longer than
 * the gap between those two frames on a live socket, and short enough that a
 * muted room cannot keep a message around for a later, unrelated rise.
 */
const NOTIFICATION_PAIR_WINDOW_MS = 5_000

/**
 * How many notices one room may park while it waits for count frames. A
 * burst before the first frame is a few messages, not a backlog. Past this,
 * a newer message waits for a later rise instead of replacing an older one.
 */
const PENDING_PER_ROOM = 4

interface PendingNotice {
  title: string
  body: string
  accountId: string
  roomId: string
  eventId: string
  threadRootId: string | null
}

interface HeldNotice {
  notice: PendingNotice
  at: number
  /** The server said this message matched a push rule. */
  matched: boolean
}

/** A count rise that no message has claimed. */
interface OwedRise {
  at: number
  /** `false` when only a message the server says matched may claim it. */
  certain: boolean
}

interface ObservedCounts {
  notification: number
  highlight: number
}

/**
 * Post a local notification for a live message the user is not already reading.
 *
 * A `timeline.event` after a restart is often the room's recent history, the
 * same replay `connectLiveThreadUnread` refuses to badge. Two guards keep that
 * from becoming another toast. The cutoff moves forward on every reconnect,
 * the way `connectThreadReceipts` does, because a frame first seen after a
 * drop is a redelivery however recent its stamp. And every event id this
 * session has already handled — posted, or skipped because it was the user's
 * own or on the focused screen — is remembered, so the slack window cannot
 * post it again.
 *
 * A message whose frame says `notifies: false` matched no push rule, and is
 * never posted (#1716). It is the test the server applies before it pushes, so
 * the page and the push it stands in for agree on which messages alert.
 *
 * While the socket stays up, a candidate is posted only after that room's
 * `notification_count` or `highlight_count` rises (ADR 0070). A message that
 * was already read, and a replay, do not raise it. The toast still carries the
 * sender and the message text, because the count frame has neither.
 *
 * An older server sends no `notifies`. Its count is then the only push-rule
 * answer: a mute or a mentions-only miss does not raise it. That cannot say
 * which of two messages raised it, so the older one may be posted.
 *
 * The first frame for a room is compared with the count on its room-list row,
 * not with zero. That row is the list response: a live count frame updates a
 * separate slot and does not rewrite it, so a list that already says 5 and a
 * frame that says 5 or 3 is not news. A room the list does not have yet has
 * no prior count, and that first frame is compared with zero.
 *
 * The event and the count can arrive in either order, and each waits five
 * seconds for the other. A room parks a few notices, oldest first, so a
 * second message does not replace the first; a rise posts the oldest. A
 * parked notice older than five seconds is dropped, so a muted room cannot
 * keep a message that a later, unrelated rise would post. A count that no
 * message claimed expires the same way. A frame that leaves both counts where
 * they were reports some other message, so it does not drop one that matched.
 *
 * The count frame is not replayed across a drop, so the counts seen before it
 * are forgotten. The room's next frame has nothing to be compared with: its
 * list row may be from before the drop, or may already count the message. Any
 * count above zero in that frame may be news, but only a message known to
 * match may claim it. Zero does not drop one that matched.
 *
 * A matching message this session has not handled, stamped after the cutoff
 * and strictly before the reconnect, is one of the messages that drop hid, and
 * it is posted on its own. A message stamped at or after the reconnect waits
 * for a rise, and so does one from an older server. `reconnectedAt`
 * is this client's clock and `origin_ts` is the homeserver's, so a homeserver
 * running behind, but still inside the five-minute slack, makes a message
 * that arrived on the new socket look like one of those gap messages. That
 * window is the skew, not the rest of the session.
 *
 * Edits, redactions, empty bodies, and anything other than `m.room.message`
 * are not messages (`isRoomUnreadEvent`). The account's own sends are not
 * news. The open room is skipped while the window is focused. A hidden
 * window, and a window sitting behind another app, still notifies for it.
 *
 * Nothing is posted until Settings has opted in. OS permission is a second
 * gate, checked when a message is actually posted, so a grant applies to the
 * next one. A desktop shell reports that permission as granted without asking.
 *
 * With `notifyWhileVisible` off, nothing is posted while Axon is on screen
 * (visible and focused), for any room. Either signal alone is not enough.
 * Measured in the Linux shell, a window covered by another app, or on
 * another workspace, stays `visible` on X11, and on Wayland (sway) the page
 * never sees `hidden` at all. Focus covers those. Requiring both also fails
 * open: a shell whose focus or visibility signal is stuck still notifies
 * when the other says the user is away.
 *
 * A skipped message still counts as seen, so a replay after a reconnect
 * does not post it once Axon is off screen. On a phone the remote push
 * alerts once the app is in the background; the shell drops it while the
 * app is in the foreground either way. In split screen, Axon can be visible
 * but not focused while the shell still drops the push, so the page posts.
 */
export function connectMessageNotifications(
  live: LiveConnection,
  rooms: RoomsStore,
  accounts: AccountsStore,
  activeRoom: Signal<string | null>,
  platform: Pick<Platform, 'notificationPermission' | 'notify'>,
  enabled: () => boolean = () => false,
  now: () => number = () => Date.now(),
  isFocused: () => boolean = () => document.hasFocus(),
  resume?: NotificationResume,
  visibility?: NotificationVisibility,
): () => void {
  const isVisible =
    visibility?.isVisible ?? (() => document.visibilityState === 'visible')
  // Read when a notice is posted, not when it is parked: an event and its
  // count frame are a few milliseconds apart, and the post is the alert.
  const quietOnScreen = () =>
    visibility !== undefined &&
    !visibility.notifyWhileVisible() &&
    isVisible() &&
    isFocused()
  let liveSince = now() - LIVE_THREAD_REPLAY_SLACK_MS
  // Set when the socket drops and comes back, on this client's clock.
  // Messages stamped before this are the ones whose count frame was not
  // replayed. A homeserver clock behind this one, within the slack, still
  // treats a newly arrived message as part of that gap.
  let reconnectedAt: number | null = null
  const seen = new Set<string>()
  const baseline = new Map<string, ObservedCounts>()
  const pending = new Map<string, HeldNotice[]>()
  const owed = new Map<string, OwedRise>()
  let disposed = false
  loadHandledIds(resume?.storage, seen)

  // Frames wait only while a delivered-notification read is actually in
  // flight. With no reader, posts stay synchronous, which is what the
  // existing session tests rely on.
  let holding = false
  let resumeEpoch = 0
  let resumeTimer: ReturnType<typeof setTimeout> | null = null
  const queued: LiveFrame[] = []

  const handleFrame = (frame: LiveFrame) => {
    const counts = unreadCountsChange(frame)
    if (counts !== null) {
      onCounts(frame.accountId, counts)
      return
    }
    const event = timelineEvent(frame)
    if (event !== null) {
      onEvent(event)
    }
  }

  const finishResume = (epoch: number, ids: readonly string[]) => {
    if (disposed || epoch !== resumeEpoch) {
      return
    }
    if (resumeTimer !== null) {
      clearTimeout(resumeTimer)
      resumeTimer = null
    }
    for (const id of ids) {
      if (id !== '') {
        remember(id)
      }
    }
    flushHandled()
    holding = false
    const batch = queued.splice(0)
    for (const frame of batch) {
      handleFrame(frame)
    }
  }

  const beginResumeRead = () => {
    const read = resume?.readDeliveredEventIds
    if (read === undefined || disposed || holding) {
      return
    }
    holding = true
    const epoch = ++resumeEpoch
    let settled = false
    const finishOnce = (ids: readonly string[]) => {
      if (settled) {
        return
      }
      settled = true
      finishResume(epoch, ids)
    }
    resumeTimer = setTimeout(() => finishOnce([]), RESUME_READ_TIMEOUT_MS)
    void read().then(
      (ids) => finishOnce(ids),
      () => finishOnce([]),
    )
  }

  if (resume?.readDeliveredEventIds !== undefined) {
    beginResumeRead()
  }
  const stopVisible = resume?.onVisible?.(() => beginResumeRead()) ?? (() => {})

  const disposeReconnects = effect(() => {
    if (live.reconnects.value === 0) {
      return
    }
    // Effects run synchronously on the write, before the new socket delivers
    // its first frame. Same ordering as `connectThreadReceipts`.
    liveSince = now() - LIVE_THREAD_REPLAY_SLACK_MS
    reconnectedAt = now()
    baseline.clear()
    pending.clear()
    owed.clear()
  })

  let handledFlush: ReturnType<typeof setTimeout> | null = null
  const flushHandled = () => {
    if (handledFlush !== null) {
      clearTimeout(handledFlush)
      handledFlush = null
    }
    if (!enabled()) {
      return
    }
    writeHandledIds(resume?.storage, seen)
  }
  const scheduleHandledFlush = () => {
    if (resume?.storage === undefined || !enabled() || handledFlush !== null) {
      return
    }
    handledFlush = setTimeout(flushHandled, HANDLED_FLUSH_MS)
  }
  const onHide = () => {
    if (document.visibilityState === 'hidden') {
      flushHandled()
    }
  }
  if (resume?.storage !== undefined) {
    document.addEventListener('visibilitychange', onHide)
  }

  const remember = (eventId: string) => {
    if (seen.has(eventId)) {
      return
    }
    seen.add(eventId)
    while (seen.size > NOTIFIED_EVENT_LIMIT) {
      const oldest = seen.values().next().value
      if (oldest === undefined) {
        break
      }
      seen.delete(oldest)
    }
    scheduleHandledFlush()
  }

  const roomIsFocused = (accountId: string, roomId: string) =>
    activeRoom.value === roomKey({ account_id: accountId, room_id: roomId }) &&
    isFocused()

  const post = (notice: PendingNotice) => {
    if (!enabled() || quietOnScreen()) {
      return
    }
    void platform
      .notificationPermission()
      .then((state) => {
        if (disposed || !enabled() || state !== 'granted') {
          return
        }
        return platform.notify(notice)
      })
      .catch((error: unknown) => {
        console.warn(
          'could not post a message notification',
          error instanceof Error ? error.message : String(error),
        )
      })
  }

  const countsOnList = (accountId: string, roomId: string): ObservedCounts => {
    const room = rooms.rooms.value.find(
      (candidate) =>
        candidate.account_id === accountId && candidate.room_id === roomId,
    )
    return {
      notification: countFromRoom(room?.notification_count),
      highlight: countFromRoom(room?.highlight_count),
    }
  }

  const freshPending = (key: string): HeldNotice[] =>
    (pending.get(key) ?? []).filter(
      (held) => now() - held.at <= NOTIFICATION_PAIR_WINDOW_MS,
    )

  const takeFreshPending = (
    key: string,
    certain: boolean,
  ): PendingNotice | undefined => {
    const queue = freshPending(key).filter((held) => certain || held.matched)
    const next = queue.shift()
    if (queue.length === 0) {
      pending.delete(key)
    } else {
      pending.set(key, queue)
    }
    return next?.notice
  }

  const park = (key: string, notice: PendingNotice, matched: boolean) => {
    const queue = freshPending(key)
    // Keep the notices already waiting. Replacing the first with this one
    // would post the wrong message, and the count frame for the one we
    // dropped would then mark the room owed.
    if (queue.length >= PENDING_PER_ROOM) {
      pending.set(key, queue)
      return
    }
    queue.push({ notice, at: now(), matched })
    pending.set(key, queue)
  }

  const owesFresh = (key: string, matched: boolean): boolean => {
    const rise = owed.get(key)
    if (rise === undefined) {
      return false
    }
    if (now() - rise.at > NOTIFICATION_PAIR_WINDOW_MS) {
      owed.delete(key)
      return false
    }
    return rise.certain || matched
  }

  /** Another message left the counts alone. Only what matched still waits. */
  const keepMatched = (key: string) => {
    const queue = freshPending(key).filter((held) => held.matched)
    if (queue.length === 0) {
      pending.delete(key)
    } else {
      pending.set(key, queue)
    }
    const rise = owed.get(key)
    if (rise !== undefined) {
      owed.set(key, { ...rise, certain: false })
    }
  }

  const onCounts = (
    accountId: string,
    change: {
      roomId: string
      notificationCount: number
      highlightCount: number
    },
  ) => {
    const key = roomKey({ account_id: accountId, room_id: change.roomId })
    const next = {
      notification: change.notificationCount,
      highlight: change.highlightCount,
    }
    const known = baseline.get(key)
    const certain = known !== undefined || reconnectedAt === null
    const prev = certain
      ? (known ?? countsOnList(accountId, change.roomId))
      : { notification: 0, highlight: 0 }
    baseline.set(key, next)
    const rose =
      next.notification > prev.notification || next.highlight > prev.highlight
    const fell =
      next.notification < prev.notification || next.highlight < prev.highlight
    if (
      !enabled() ||
      (!rose && fell) ||
      roomIsFocused(accountId, change.roomId)
    ) {
      pending.delete(key)
      owed.delete(key)
      return
    }
    if (!rose) {
      keepMatched(key)
      return
    }
    const notice = takeFreshPending(key, certain)
    if (notice === undefined) {
      // The rise is real, but it does not belong to a notice that has already
      // gone stale. The next message in the window is the one it claims.
      owed.set(key, { at: now(), certain })
      return
    }
    owed.delete(key)
    post(notice)
  }

  const onEvent = (event: EventDto) => {
    if (event.origin_ts < liveSince || !isRoomUnreadEvent(event)) {
      return
    }
    if (seen.has(event.event_id)) {
      return
    }
    remember(event.event_id)
    const key = roomKey({
      account_id: event.account_id,
      room_id: event.room_id,
    })
    if (roomIsFocused(event.account_id, event.room_id)) {
      pending.delete(key)
      owed.delete(key)
      return
    }
    const room = rooms.rooms.value.find(
      (candidate) =>
        candidate.account_id === event.account_id &&
        candidate.room_id === event.room_id,
    )
    const ownUserId =
      accounts.accounts.value.find(
        (account) => account.account_id === event.account_id,
      )?.user_id ??
      room?.account_user_id ??
      null
    if (ownUserId === null || event.sender === ownUserId || !enabled()) {
      return
    }
    // Absent on an older server, which leaves the count to answer.
    if (event.notifies === false) {
      return
    }
    const matched = event.notifies === true
    const titled =
      room === undefined ? 'New message' : roomTitle(room, rooms.titles.value)
    const title =
      room !== undefined && titled === room.room_id ? 'New message' : titled
    const notice: PendingNotice = {
      title,
      body: messageNotificationBody(
        senderLabel(rooms, event),
        markdownToPlainText(event.body ?? ''),
      ),
      accountId: event.account_id,
      roomId: event.room_id,
      eventId: event.event_id,
      threadRootId: threadRootId(event),
    }
    // A message stamped before the reconnect is the gap whose count frame was
    // not replayed. The stamp is the homeserver clock, so skew inside the
    // slack can include a message that actually arrived on this socket.
    const missedWhileDown =
      matched && reconnectedAt !== null && event.origin_ts < reconnectedAt
    if (missedWhileDown || owesFresh(key, matched)) {
      owed.delete(key)
      pending.delete(key)
      post(notice)
      return
    }
    park(key, notice, matched)
  }

  const unsubscribe = live.subscribe((frame) => {
    if (holding) {
      queued.push(frame)
      return
    }
    handleFrame(frame)
  })
  return () => {
    disposed = true
    if (resumeTimer !== null) {
      clearTimeout(resumeTimer)
    }
    document.removeEventListener('visibilitychange', onHide)
    // One write for ids still waiting on the debounce. The live path must
    // not serialize the set on every frame; teardown still has to keep them.
    flushHandled()
    stopVisible()
    unsubscribe()
    disposeReconnects()
  }
}

function loadHandledIds(storage: Storage | undefined, seen: Set<string>): void {
  if (storage === undefined) {
    return
  }
  let raw: string | null
  try {
    raw = storage.getItem(NOTIFICATION_HANDLED_KEY)
  } catch {
    return
  }
  if (raw === null) {
    return
  }
  let parsed: unknown
  try {
    parsed = JSON.parse(raw) as unknown
  } catch {
    return
  }
  if (!Array.isArray(parsed)) {
    return
  }
  for (const id of parsed.slice(-NOTIFIED_EVENT_LIMIT)) {
    if (typeof id === 'string' && id !== '') {
      seen.add(id)
    }
  }
}

function writeHandledIds(
  storage: Storage | undefined,
  seen: Set<string>,
): void {
  if (storage === undefined) {
    return
  }
  try {
    storage.setItem(
      NOTIFICATION_HANDLED_KEY,
      JSON.stringify([...seen].slice(-NOTIFIED_EVENT_LIMIT)),
    )
  } catch {
    // A full store must not swallow the toast.
  }
}

function subscribeDocumentVisible(listener: () => void): () => void {
  const onChange = () => {
    if (document.visibilityState === 'visible') {
      listener()
    }
  }
  document.addEventListener('visibilitychange', onChange)
  return () => {
    document.removeEventListener('visibilitychange', onChange)
  }
}

/**
 * The roster name when this store has already loaded the room's members, and
 * `@localpart` until then. The room preview upgrades the same way, but a
 * toast cannot wait on `/members`.
 */
function senderLabel(rooms: RoomsStore, event: EventDto): string {
  return rooms.senderDisplay(event.account_id, event.room_id, event.sender)
}

/**
 * Clear a room's server-backed unread badge when a *sibling* device reports
 * reading it (M-W6 step 5c, ADR 0048): a `read_markers` `device_state.changed`
 * frame from another device means the user has seen that room elsewhere.
 * Returns the unsubscribe; the app graph keeps the subscription for its life.
 */
export function connectReadMarkers(
  live: LiveConnection,
  deviceState: DeviceStateStore,
  rooms: RoomsStore,
): () => void {
  return live.subscribe((frame) => {
    const change = deviceStateChange(frame)
    if (
      change === null ||
      change.namespace !== READ_MARKERS_NAMESPACE ||
      change.deviceId === deviceState.deviceId
    ) {
      return
    }
    for (const [roomId, value] of Object.entries(change.entries)) {
      if (value !== null) {
        rooms.noteUnreadCounts(frame.accountId, roomId, 0, 0)
      }
    }
  })
}

/**
 * Learn that a thread was read on a client axon does not run — Element and
 * friends — from the threaded read receipts they send (#209).
 *
 * `m.receipt` reaches us verbatim through the ADR 0056 passthrough, and a
 * per-user receipt carries `thread_id` when it is thread-scoped (MSC3771). Axon
 * itself only ever sends *unthreaded* receipts (ADR 0096 § 2 keeps them that
 * way), so a thread-scoped receipt for our own user can only have come from
 * somewhere else — no echo to suppress, unlike the device-state paths above.
 *
 * The receipt is turned into a durable `thread_read_markers` entry rather than
 * just clearing the in-memory flag. Nothing backfills a receipt missed while no
 * client was connected, so a session-scoped clear would last until the next
 * reload and no longer — which is the complaint this exists to answer. Writing
 * the marker also carries the knowledge to this account's other axon clients,
 * the same way opening the thread here would.
 *
 * Only a receipt *sent* since the socket last opened is acted on, judged by its
 * homeserver `ts`. The frame alone is not proof the receipt is new: sliding sync
 * can deliver the user's standing receipts again, axon forwards them verbatim
 * (ADR 0056), and a thread last read in Element years ago comes back with them.
 * Written down, that stale position is a per-thread marker, which
 * `reconcileSummary` trusts at any age — so any later reply, even one the user
 * sent, lights the thread up in the drawer on every visit to its room until the
 * thread is opened here. The clear is dropped with the marker: an old position
 * says nothing about whether the thread's newest reply was read. A receipt
 * without a `ts` cannot be placed in time and is dropped the same way.
 *
 * The cutoff moves forward on every reconnect, not only when this is wired. The
 * socket is lossy (`live-connection.ts`): nothing sent during a drop is
 * delivered, so a receipt first seen after one is a redelivery however recent
 * its stamp — and one stamped between page load and the reconnect would
 * otherwise still clear a cutoff taken at page load. Each frame is judged
 * against the cutoff in force when it arrived.
 *
 * The receipt names an event but not its `origin_ts`, and the marker is ordered
 * on `origin_ts`, so the event is resolved through the API. One fetch per
 * newly-seen receipt target, deduped — these arrive only when the user reads a
 * thread elsewhere, which is rare, and a repeat costs nothing but a map lookup.
 */
export function connectThreadReceipts(
  api: ApiClient,
  live: LiveConnection,
  rooms: RoomsStore,
  accounts: AccountsStore,
  deviceState: DeviceStateStore,
  threadUnread: ThreadUnreadStore,
  now: () => number = () => Date.now(),
): () => void {
  let liveSince = now() - LIVE_THREAD_REPLAY_SLACK_MS
  // `reconnects` is bumped in the new socket's `onopen`, and effects run
  // synchronously on the write, so the cutoff has moved before that socket
  // delivers its first frame.
  const disposeReconnects = effect(() => {
    if (live.reconnects.value === 0) {
      return
    }
    liveSince = now() - LIVE_THREAD_REPLAY_SLACK_MS
  })
  const seen = new Set<string>()
  /** One shared accounts refresh for frames that beat the store's first load. */
  let accountsLoad: Promise<void> | null = null

  const ownUserIdFor = (accountId: string, roomId: string): string | null =>
    accounts.accounts.value.find((account) => account.account_id === accountId)
      ?.user_id ??
    rooms.rooms.value.find(
      (room) => room.account_id === accountId && room.room_id === roomId,
    )?.account_user_id ??
    null

  const unsubscribe = live.subscribe((frame) => {
    const passthrough = ephemeralPassthrough(frame)
    if (
      passthrough === null ||
      passthrough.eventType !== 'm.receipt' ||
      passthrough.roomId === null
    ) {
      return
    }
    const roomId = passthrough.roomId
    const content = passthrough.content
    // Read now, not after the awaits below: a reconnect can move `liveSince`
    // mid-flight, and the claim and the release in `catch` must agree on which
    // receipts this frame owns.
    const since = liveSince
    inBackground(
      (async () => {
        let ownUserId = ownUserIdFor(frame.accountId, roomId)
        if (ownUserId === null) {
          // Neither store has this account yet — a receipt can beat them on a
          // reconnect. Dropping the frame here costs the whole session, because
          // receipts are live-only and nothing backfills them (#213), so the
          // thread stays flagged unread even though it was read elsewhere. One
          // shared refresh, so a burst of frames does not become a burst of
          // requests (review).
          accountsLoad ??= accounts.refresh().catch(() => {})
          await accountsLoad
          ownUserId = ownUserIdFor(frame.accountId, roomId)
        }
        if (ownUserId === null) {
          return
        }
        for (const [eventId, threadRootId] of ownThreadedReceipts(
          content,
          ownUserId,
          since,
        )) {
          const key = `${frame.accountId}\u0000${roomId}\u0000${eventId}`
          if (seen.has(key)) {
            continue
          }
          seen.add(key)
          // The marker's forward-only guard compares against the local cache, so
          // writing before this account's namespace has hydrated skips it and
          // can regress a more advanced position — including one another device
          // set. This connector runs from app startup, while hydration is only
          // triggered by opening a room, so without the wait it is writing blind
          // for every account whose rooms have not been visited (review).
          await deviceState.ensureHydrated(
            frame.accountId,
            THREAD_READ_MARKERS_NAMESPACE,
          )
          const { data, response } = await api.GET(
            '/v1/accounts/{account_id}/events/{event_id}',
            {
              params: {
                path: { account_id: frame.accountId, event_id: eventId },
              },
            },
          )
          if (data === undefined) {
            // Only a 404 is a verdict about the event: it is gone, and retrying
            // on every rebroadcast would be noise. Anything else — a 5xx, a
            // gateway error — says nothing about it, and `openapi-fetch`
            // *resolves* on HTTP errors, so without this check one transient 500
            // landed in the "final" branch and dropped that thread's read signal
            // for the session (review).
            if (response.status !== 404) {
              seen.delete(key)
            }
            continue
          }
          deviceState.advanceThreadReadMarker(
            frame.accountId,
            roomId,
            threadRootId,
            eventId,
            data.data.origin_ts,
            // The other client read this thread through this event, and the
            // lookup already carries its arrival position — so a thread read in
            // Element contributes real arrival evidence here rather than a
            // marker the receipt path has to guess at.
            data.data.arrival_order,
          )
          threadUnread.markThreadRead(frame.accountId, roomId, threadRootId)
        }
      })().catch(() => {
        // The request never got an answer (offline, a dropped connection).
        // Unlike a 404 that is not a verdict about the event, so release every
        // key this frame claimed: otherwise one network hiccup silently discards
        // the thread's read signal for the rest of the session (review).
        for (const [eventId] of ownThreadedReceipts(
          content,
          ownUserIdFor(frame.accountId, roomId) ?? '',
          since,
        )) {
          seen.delete(`${frame.accountId}\u0000${roomId}\u0000${eventId}`)
        }
      }),
    )
  })
  return () => {
    unsubscribe()
    disposeReconnects()
  }
}

/**
 * The `(event id, thread root)` pairs in one `m.receipt` content that are this
 * user's own thread-scoped receipts, sent at or after `since`.
 *
 * `thread_id: "main"` is the main timeline, not a thread, and is deliberately
 * ignored — acting on it would be a claim about the room stream, which has its
 * own read position. A receipt stamped before `since` is a redelivered
 * standing receipt, and one with no stamp cannot be shown to be anything else
 * (see `connectThreadReceipts`). The wire shape itself is walked by
 * [`walkReceiptContent`](./stores/ephemeral.ts), shared with the ephemeral
 * overlay so one parser knows it.
 */
function ownThreadedReceipts(
  content: unknown,
  ownUserId: string,
  since: number,
): [string, string][] {
  const found: [string, string][] = []
  for (const record of walkReceiptContent(content)) {
    if (
      record.userId === ownUserId &&
      record.threadId !== null &&
      record.threadId !== 'main' &&
      record.ts !== null &&
      record.ts >= since
    ) {
      found.push([record.eventId, record.threadId])
    }
  }
  return found
}

/**
 * Send debounced device-state writes before the page goes away.
 *
 * Every write — a draft, a read marker, a thread read marker — sits behind an
 * 800 ms debounce, and nothing flushed it on unload: `flushPending` was wired
 * only into the auto-refresh path (ADR 0087), which additionally does not
 * install in dev. So a reload within the debounce window silently dropped the
 * write, and the user saw a thread they had just opened come back unread.
 *
 * `visibilitychange` is the primary hook rather than `beforeunload`: it fires on
 * reload, navigation, and tab switches, it is the one signal mobile browsers
 * reliably deliver before discarding a page, and a `fetch` issued there still
 * goes out. `pagehide` is a belt for desktop paths that skip it. Neither is
 * filtered on the new visibility state: flushing when a tab is *revealed* is a
 * no-op when nothing is pending, and a branch no test can distinguish is worse
 * than the call it saves.
 */
export function connectDeviceStateFlush(
  deviceState: DeviceStateStore,
  doc: Document = document,
  win: Window = window,
): () => void {
  const flush = () => {
    void deviceState.flushPending()
  }
  doc.addEventListener('visibilitychange', flush)
  win.addEventListener('pagehide', flush)
  return () => {
    doc.removeEventListener('visibilitychange', flush)
    win.removeEventListener('pagehide', flush)
  }
}

/**
 * Persist coalesced room-list cache writes before the page goes away, on the
 * same two signals as `connectDeviceStateFlush`. Live patches wait up to
 * `LIVE_PATCH_CACHE_WRITE_DELAY_MS` before they reach IndexedDB, and a tab
 * closed inside that window would otherwise restart offline with the old
 * `display_name`, which outranks the newer title cache. Whether the
 * IndexedDB transaction commits before the page is discarded is up to the
 * browser; the next successful refresh corrects the record either way.
 */
export function connectRoomListCacheFlush(
  rooms: Pick<RoomsStore, 'flushCacheWrite'>,
  doc: Document = document,
  win: Window = window,
): () => void {
  const flush = () => {
    rooms.flushCacheWrite()
  }
  doc.addEventListener('visibilitychange', flush)
  win.addEventListener('pagehide', flush)
  return () => {
    doc.removeEventListener('visibilitychange', flush)
    win.removeEventListener('pagehide', flush)
  }
}

/** Apply sibling devices' thread-read markers to local unread-thread state. */
export function connectThreadReadMarkers(
  live: LiveConnection,
  threadUnread: ThreadUnreadStore,
  deviceState: DeviceStateStore,
): () => void {
  return live.subscribe((frame) => {
    const change = deviceStateChange(frame)
    if (
      change === null ||
      change.namespace !== THREAD_READ_MARKERS_NAMESPACE ||
      change.deviceId === deviceState.deviceId
    ) {
      return
    }
    for (const value of Object.values(change.entries)) {
      const marker = parseThreadReadMarker(value)
      if (marker !== null) {
        threadUnread.markThreadRead(
          frame.accountId,
          marker.roomId,
          marker.rootEventId,
        )
      }
    }
  })
}

/**
 * Keep the room list live (M-W6 follow-up, WCR-08): every `timeline.event`
 * frame advances its room's `last_activity_ts` and latest-message preview (so
 * the default "recent" sort and optional preview stay recent through a
 * session; an unknown room triggers a list re-read — how a newly joined room
 * appears), every `room_display_name.changed` frame retitles its unnamed room
 * (ADR 0118), every `notification_settings.changed` frame re-reads the list,
 * whose rows carry each room's notification mode (ADR 0145 § 5), as does every
 * `account.state_changed` frame (ADR 0154), and
 * reconnects and mobile resumes re-read the list — the bus is lossy, and
 * joins/renames missed while disconnected have no other repair path.
 * Returns the unsubscribe; the app graph keeps the subscription for its life.
 */
export function connectLiveRooms(
  live: LiveConnection,
  rooms: RoomsStore,
): () => void {
  const unsubscribe = live.subscribe((frame) => {
    const event = timelineEvent(frame)
    if (event !== null) {
      rooms.noteTimelineEvent(event)
      return
    }
    const name = roomDisplayNameChange(frame)
    if (name !== null) {
      rooms.noteDisplayName(frame.accountId, name.roomId, name.displayName)
      return
    }
    // The server sends the frame once the rows hold the new modes, so a
    // delta read after it carries them. A burst of frames costs at most the
    // read in flight and one after it.
    // Signing an account in or out adds or removes all of its rooms.
    if (
      notificationSettingsChanged(frame) ||
      frame.type === ACCOUNT_STATE_CHANGED
    ) {
      void rooms.refreshAfterChange()
    }
  })
  const dispose = live.onRecovery((recovery) => {
    void rooms.refresh(recovery)
  })
  return () => {
    unsubscribe()
    dispose()
  }
}

/**
 * Re-check the origin's build whenever the live socket comes back (ADR 0087).
 *
 * This is the fast path, and it is nearly free. The web bundle and the `/v1`
 * API are served through one front door, so pushing a new build restarts the
 * process the socket runs through and every client's socket drops. A reconnect
 * is therefore the earliest evidence a deploy happened — seconds, with no
 * polling — and on the far more common case of an ordinary network blip the
 * check costs one conditional request that answers "same build".
 *
 * Returns the unsubscribe; the app graph keeps it for its life.
 */
export function connectUpdateChecks(
  live: LiveConnection,
  updates: UpdateChecker,
): () => void {
  return effect(() => {
    if (live.reconnects.value === 0) {
      return
    }
    void updates.check()
  })
}

/**
 * Keep every warm timeline store live, not only the mounted room's, so a room
 * opens with the messages its room-list row already showed.
 *
 * Two rules the next edit must keep:
 *
 * - **Rooms with no warm store are skipped** (`TimelineStoreCache.ingestLive`
 *   builds none, and a frame is not an LRU visit). A few live frames with no
 *   page under them are not a timeline; a first open still needs the head
 *   fetch.
 * - **A warm store is still gap-filled on re-entry.** The socket is lossy and
 *   has no cursor, so a frame dropped while the room was closed is only
 *   recovered by `refreshHead`'s merge.
 *
 * Returns the unsubscribe; the app graph keeps the subscription for its life.
 */
export function connectTimelineCacheLive(
  live: LiveConnection,
  timelines: TimelineStoreCache,
): () => void {
  return live.subscribe((frame) => {
    const event = timelineEvent(frame)
    if (event !== null) {
      timelines.ingestLive(event)
    }
  })
}

/**
 * Tell the polls store which polls changed, keep the warm timelines' rows
 * current with what it reads, and forget the session's votes, unsent polls and
 * powers when it ends.
 */
export function connectPolls(
  auth: CompositeAuthProvider,
  live: LiveConnection,
  {
    polls,
    newPolls,
    redactPower,
  }: Pick<AppServices, 'polls' | 'newPolls' | 'redactPower'>,
  timelines: TimelineStoreCache,
): () => void {
  const detach = polls.attach(timelines)
  const unsubscribe = live.subscribe((frame) => {
    const change = pollChange(frame)
    if (change !== null) {
      polls.changed({ accountId: frame.accountId, ...change })
    }
  })
  const dispose = effect(() => {
    if (auth.signedIn.value) return
    polls.reset()
    newPolls.reset()
    redactPower.reset()
  })
  return () => {
    detach()
    unsubscribe()
    dispose()
  }
}

/**
 * Drop every warm timeline store when the session ends (ADR 0085 phase 1).
 *
 * The service graph outlives a sign-out — nothing reloads the document, the
 * signed-in branch of `app.tsx` just unmounts — so before phase 1 a signed-out
 * tab kept no messages at all: each `RoomPage` store died with its mount.
 * Warming the stores changes that, and this restores it. It is the in-memory
 * half of the rule ADR 0085 states for the persisted cache: wipe on *any*
 * logout or token change, all accounts, not only the one that signed out.
 *
 * Returns the disposer; the app graph keeps the subscription for its life.
 */
export function connectTimelineCacheReset(
  auth: CompositeAuthProvider,
  timelines: TimelineStoreCache,
): () => void {
  return effect(() => {
    if (auth.signedIn.value) {
      return
    }
    // Runs inside the reactive flush, which is safe only because `clear()` is
    // *idempotent*: disposing a store that holds a local echo does write a
    // signal, but the map is emptied, so a re-run of this effect within the
    // same flush writes nothing and the flush settles. An unconditional write
    // here would not settle — @preact/signals gives up after 100 flush
    // iterations with "Cycle detected" — which is exactly what an unguarded
    // wipe did in `connectAttachmentReset`. Keep any wipe reached from here
    // a no-op once it has nothing left to do.
    timelines.clear()
  })
}

/**
 * Drop the warm member and thread stores and the name directory when the
 * session ends, for the reason `connectTimelineCacheReset` gives: the service
 * graph outlives a sign-out, so without this a signed-out tab keeps every warm
 * room's roster and thread roots in memory. Every clear here is idempotent,
 * so the effect settles inside the reactive flush.
 *
 * Returns the disposer; the app graph keeps the subscription for its life.
 */
export function connectRoomCachesReset(
  auth: CompositeAuthProvider,
  caches: {
    memberStores: MembersStoreCache
    memberDirectory: MemberDirectory
    threadStores: ThreadsStoreCache
  },
): () => void {
  return effect(() => {
    if (auth.signedIn.value) {
      return
    }
    caches.memberStores.clear()
    caches.memberDirectory.clear()
    caches.threadStores.clear()
  })
}

/**
 * Drop one account's warm rooms and borrowed names when that account is
 * logged out or deleted while the session carries on (Accounts → Log out or
 * Delete). The keys carry the account id, so no other account would read
 * them; this is about plaintext outliving the account in memory. A deleted
 * account comes back under a new id, so nothing else would ever evict it.
 */
export function forgetAccountCaches(
  accountId: string,
  caches: {
    timelines: TimelineStoreCache
    memberStores: MembersStoreCache
    memberDirectory: MemberDirectory
    threadStores: ThreadsStoreCache
  },
): void {
  caches.timelines.forgetAccount(accountId)
  caches.memberStores.forgetAccount(accountId)
  caches.memberDirectory.forgetAccount(accountId)
  caches.threadStores.forgetAccount(accountId)
}

/**
 * Wipe the **whole** durable cache when the session ends (ADR 0085 phase 2).
 *
 * Not just the records belonging to the account that signed out: the keys are
 * per-reader and a surgical drop would work, but whole-cache is the
 * conservative choice and the cache rebuilds itself from the next refresh at
 * the cost of one cold start. A wipe that is too broad is invisible to the
 * user; a wipe that misses something is a privacy failure.
 *
 * Unlike `connectTimelineCacheReset` this writes no signals — `clear()` is an
 * IndexedDB round trip — so it cannot re-enter the reactive flush, and needs
 * no idempotence guard for that reason. It still runs for a visitor who was
 * never signed in, which is deliberate: a cache outliving an evicted session
 * is exactly what should be dropped on sight.
 */
export function connectCacheReset(
  auth: CompositeAuthProvider,
  cache: CacheStore,
): () => void {
  return effect(() => {
    if (!auth.signedIn.value) {
      void cache.clear()
    }
  })
}

/**
 * Abandon the room list when the session ends (ADR 0085 phase 2).
 *
 * The service graph outlives a sign-out, so the rooms store would otherwise
 * carry one reader's rows into the next reader's session — and a `/v1/rooms`
 * request still in flight under the old token would land *after* the wipe and
 * be persisted under the new reader's cache key, which no amount of wiping at
 * sign-out can catch. `resetSession` bumps a generation those completions are
 * checked against, so they are discarded instead.
 *
 * Safe inside the reactive flush for the same reason `connectTimelineCacheReset`
 * is: `resetSession` is idempotent, so a re-run within one flush writes no
 * signals and the flush settles.
 *
 * This assumes a token change always passes through signed-out — true today,
 * since the paste form only renders when there is no usable token.
 */
export function connectRoomsSessionReset(
  auth: CompositeAuthProvider,
  rooms: RoomsStore,
  spaces?: SpacesStore,
): () => void {
  return effect(() => {
    if (!auth.signedIn.value) {
      rooms.resetSession()
      spaces?.resetSession()
    }
  })
}

/**
 * Drop every Matrix sign-in flow and its presentation data (QR bytes, links,
 * codes) when the Axon session ends.
 */
export function connectMatrixOAuthQrSessionReset(
  auth: CompositeAuthProvider,
  ...stores: Array<
    MatrixOAuthQrStore | MatrixOAuthQrGrantStore | MatrixOAuthBrowserStore
  >
): () => void {
  return effect(() => {
    if (!auth.signedIn.value) {
      for (const store of stores) {
        store.reset()
      }
    }
  })
}

export function connectInvitesSessionReset(
  auth: CompositeAuthProvider,
  invites: InvitesStore,
): () => void {
  return effect(() => {
    if (!auth.signedIn.value) {
      invites.resetSession()
    }
  })
}

/**
 * Cancel queued and retrying read receipts and typing notices when the Axon
 * session ends. The sender outlives a sign-out; without this, a receipt retry
 * that fires afterwards goes out with whatever credentials exist then — none,
 * so its 401 reaches `onAuthFailure()`, which discards the *next* session's
 * token if the user has already signed in again (review on #751).
 */
export function connectEphemeralSenderSessionReset(
  auth: CompositeAuthProvider,
  ephemeralSender: EphemeralSender,
): () => void {
  return effect(() => {
    if (!auth.signedIn.value) {
      ephemeralSender.resetSession()
    }
  })
}

/** Stop marking rooms read when the Axon session ends. */
export function connectMarkReadSessionReset(
  auth: CompositeAuthProvider,
  markRead: MarkReadStore,
): () => void {
  return effect(() => {
    if (!auth.signedIn.value) {
      markRead.resetSession()
    }
  })
}

/** Wipe SAS flows when the Axon session ends. */
export function connectVerificationSessionReset(
  auth: CompositeAuthProvider,
  verification: VerificationStore,
): () => void {
  return effect(() => {
    if (!auth.signedIn.value) {
      verification.resetSession()
    }
  })
}

/** Arm favourite migration while signed in, and drop it on sign-out. */
export function connectFavouriteSession(
  auth: CompositeAuthProvider,
  favourites: FavouriteStore,
): () => void {
  return effect(() => {
    if (auth.signedIn.value) {
      favourites.start()
    } else {
      favourites.resetSession()
    }
  })
}

/** Load instance space order while signed in, and drop it on sign-out. */
export function connectSpaceOrderSession(
  auth: CompositeAuthProvider,
  spaceOrder: SpaceOrderStore,
): () => void {
  return effect(() => {
    if (auth.signedIn.value) {
      void spaceOrder.hydrate()
    } else {
      spaceOrder.resetSession()
    }
  })
}

/** Load and clear Axon-wide gesture preferences with the authenticated session. */
export function connectMessageGestureSession(
  auth: CompositeAuthProvider,
  messageGestures: MessageGestureStore,
): () => void {
  return effect(() => {
    if (auth.signedIn.value) {
      void messageGestures.hydrate()
    } else {
      messageGestures.resetSession()
    }
  })
}

/**
 * Keep SAS verification and own-identity warnings live (ADRs 0027, 0061 and
 * 0136). GET is the source of truth on
 * reconnect and visibility; the first-load GET is `ensureLoaded` from the
 * always-mounted RoomList (same shape as invites), so constructing the
 * service graph does not fire `GET …/verify` in every test harness.
 * WS frames overlay that list.
 */
export function connectLiveVerification(
  live: LiveConnection,
  verification: VerificationStore,
  accounts: AccountsStore,
): () => void {
  const activeIds = (): string[] =>
    accounts.accounts.value
      .filter((account) => account.state === 'active')
      .map((account) => account.account_id)
      .sort()

  const hydrate = (ids: readonly string[]): void => {
    verification.applyOwnUserMap(accounts.accounts.value)
    void verification.refreshAll(ids)
  }

  const unsubscribe = live.subscribe((frame) => {
    if (
      frame.type === ACCOUNT_OWN_IDENTITY_CHANGED ||
      frame.type === ACCOUNT_STATE_CHANGED
    ) {
      // The list is authoritative for the identity warning, for device
      // verification, and for which accounts are signed in.
      inBackground(accounts.refresh())
      return
    }
    const decoded = verificationFrame(frame)
    if (decoded === null) {
      return
    }
    verification.noteFrame(frame.accountId, decoded.kind, decoded.payload)
    if (decoded.kind === 'done') {
      inBackground(accounts.refresh())
    }
  })

  const accountsDispose = effect(() => {
    verification.applyOwnUserMap(accounts.accounts.value)
  })

  const reconnectDispose = effect(() => {
    if (live.reconnects.value === 0) {
      return
    }
    // Reconnects are the only trigger. Reading the accounts signal tracked
    // would subscribe this effect to it from the first reconnect on, and since
    // a `verification.done` frame refreshes accounts, one completed
    // verification would then loop back into a full verify refresh.
    untracked(() => {
      // A missed identity warning or clearance is repaired even when account
      // rows have already loaded. Existing SAS flows can refresh in parallel.
      const refreshed = accounts.refresh()
      const ids = activeIds()
      if (ids.length === 0) {
        inBackground(refreshed.then(() => hydrate(activeIds())))
      } else {
        hydrate(ids)
      }
    })
  })

  const onVisibility = (): void => {
    if (document.visibilityState !== 'visible') {
      return
    }
    if (verification.inboxCount.value === 0) {
      return
    }
    void verification.refreshAll(activeIds())
  }
  document.addEventListener('visibilitychange', onVisibility)

  return () => {
    unsubscribe()
    accountsDispose()
    reconnectDispose()
    document.removeEventListener('visibilitychange', onVisibility)
  }
}

/** Keep the invite inbox live (ADR 0091). Reconnect re-reads the list. */
export function connectLiveInvites(
  live: LiveConnection,
  invites: InvitesStore,
): () => void {
  const unsubscribe = live.subscribe((frame) => {
    const added = inviteAdded(frame)
    if (added !== null) {
      invites.noteAdded(added)
      return
    }
    const removed = inviteRemoved(frame)
    if (removed !== null) {
      invites.noteRemoved(frame.accountId, removed.roomId)
      return
    }
    // Only signed-in accounts have their invites listed, and no other frame
    // reports the ones an account brings or takes along (ADR 0154).
    if (frame.type === ACCOUNT_STATE_CHANGED) {
      void invites.refresh()
    }
  })
  const dispose = effect(() => {
    if (live.reconnects.value === 0) {
      return
    }
    void invites.refresh()
  })
  return () => {
    unsubscribe()
    dispose()
  }
}

/**
 * Honor the room-list cache setting: turning it off must remove what is
 * already on disk, not merely stop adding to it. Turning it back on rebuilds
 * from the next refresh.
 */
export function connectCacheSetting(
  settings: SettingsStore,
  cache: CacheStore,
): () => void {
  return effect(() => {
    if (!settings.cacheRoomList.value) {
      void cache.clear()
    }
  })
}

/**
 * Drop every staged file when the session ends (issue #89).
 *
 * Same reasoning as `connectTimelineCacheReset`, and a stronger form of it:
 * these are the user's own files, held in memory with live object urls, and the
 * graph outlives a sign-out. Before retention they died with the composer's
 * unmount; now they need saying so.
 */
export function connectAttachmentReset(
  auth: CompositeAuthProvider,
  attachments: AttachmentStaging,
): () => void {
  return effect(() => {
    if (auth.signedIn.value) {
      return
    }
    // Idempotent for the same reason as the timeline wipe above, and this is
    // where the rule was learned: `clearAll()` used to bump the staging
    // revision unconditionally, so every pass of this effect within one flush
    // wrote again, the flush never reached a fixed point, and @preact/signals
    // aborted it after 100 iterations with "Cycle detected". It now bumps only
    // when it actually dropped something.
    attachments.clearAll()
  })
}

/**
 * Forget every composer link-preview result when the session ends. They name
 * the links someone typed, which the next reader of this device has no
 * business seeing. Writes no signals, so it settles inside the flush.
 */
export function connectLinkPreviewCacheReset(
  auth: CompositeAuthProvider,
  linkPreviews: LinkPreviewCache,
): () => void {
  return effect(() => {
    if (!auth.signedIn.value) linkPreviews.clear()
  })
}

/** Forget every Matrix-link card read when the session ends. */
export function connectLinkedEventCacheReset(
  auth: CompositeAuthProvider,
  linkedEvents: LinkedEventCache,
): () => void {
  return effect(() => {
    if (!auth.signedIn.value) linkedEvents.clear()
  })
}

/** Route raw Matrix ephemeral passthrough frames into the web overlay store. */
export function connectEphemeralPassthrough(
  live: LiveConnection,
  ephemeral: EphemeralStore,
): () => void {
  const unsubscribe = live.subscribe((frame) => {
    const event = ephemeralPassthrough(frame)
    if (event !== null) {
      ephemeral.apply(frame.accountId, event)
    }
  })
  const dispose = effect(() => {
    if (live.reconnects.value > 0 || live.connection.value !== 'live') {
      ephemeral.clearTyping()
    }
  })
  return () => {
    unsubscribe()
    dispose()
  }
}

/**
 * When a device-state scope with no cursor may make its full read (ADR 0131).
 *
 * A marker scope with nothing cached is a download as large as the room list
 * itself. On a slow link the two shared it, and the room list missed its
 * deadline, so the markers wait for the room list's first refresh to settle,
 * whether it succeeds or fails. Drafts are a few keys and prefill the
 * composer, so they never wait.
 */
export function deviceStateFullReadGate(
  rooms: Pick<RoomsStore, 'ensureLoaded'>,
): (namespace: string) => Promise<void> {
  return (namespace) =>
    namespace === DRAFTS_NAMESPACE ? Promise.resolve() : rooms.ensureLoaded()
}

export function createServices(
  storage: Storage = appLocalStorage(),
  sessionStorage: Storage = appSessionStorage(),
  // Transport seam (ADR 0102 § 2). Every call that leaves the page goes
  // through this one object, so a packaged build swaps it for the shell's
  // Rust-side transport and no call site below changes.
  platform: Platform = browserPlatform(),
): AppServices {
  // Resolved once, against this graph's own storage and platform rather than
  // the window's. The base cannot change under a running graph — changing the
  // server reloads the document (ADR 0102 § 3) — so a single value is both
  // cheaper and safer than re-reading storage per consumer, which could
  // otherwise hand two consumers two different servers mid-session.
  const baseUrl = apiBaseUrl(storage, platform)
  setPerfApiBase(baseUrl)
  const auth = createCompositeAuthProvider({
    providers: parseOAuthProviders(import.meta.env.VITE_AXON_OAUTH_PROVIDERS),
    baseUrl,
    // Both halves from the same source, or neither: see `Platform.oauthClient`.
    clientId: platform.oauthClient?.clientId ?? oauthClientId(),
    redirectUriBase: oauthRedirectUriBase(),
    // A shell states its callback whole; a browser composes one from its
    // origin (ADR 0102 § 3, RFC 8252).
    redirectUri: platform.oauthClient?.redirectUri,
    // Sign-in must happen in the user's real browser, never in the app's own
    // webview: an embedded one would put the app between the user and their
    // identity provider's password field. `openExternal` is exactly that
    // hand-off, and is null in a browser where a plain navigation is right.
    navigate: platform.openExternal ?? undefined,
    // Credentials go to the OS credential store where the platform has one
    // (the iOS Keychain, ADR 0054); everything else stays in `storage`.
    storage: platform.secureStorage ?? storage,
    sessionStorage,
    platform,
    appleSignIn: platform.appleSignIn,
  })
  const api = createApiClient(auth, baseUrl, platform)
  const media = createMediaService({ auth, baseUrl, platform })
  const streamTickets = createStreamTickets({ api, baseUrl, platform })
  // Deliberately *not* `apiBaseUrl()`: the manifest describes the web bundle,
  // which is served by the document's own origin even in a cross-origin
  // deployment where the API lives elsewhere (`VITE_AXON_SERVER_URL`).
  const updates = createUpdateChecker({
    currentVersion: BUILD_INFO.version,
    fetchManifest: () => fetchVersionManifest(versionManifestPath()),
    isVisible: () => !document.hidden,
    // A packaged build serves `version.json` out of the bundle it would be
    // comparing, so every check answers "current". Gated at the checker so
    // `connectUpdateChecks` below — which fires on every socket reconnect —
    // does not have to remember.
    enabled: platform.updatesFromOrigin,
  })
  // Created here, ahead of its connection below, because media sends read
  // it (ADR 0142 § 1).
  const capabilities = createServerCapabilities(api)
  const outbox = createSendOutbox(
    indexedDbOutbox(appIndexedDb(), `${appCacheDatabaseName()}-send-outbox`),
    storage,
    auth,
    baseUrl,
    async () => platform.secureStorage?.settled(),
  )
  const polls = createPollsStore(api)
  const timelines = createTimelineStoreCache(
    api,
    media,
    undefined,
    capabilities,
    outbox,
    polls,
  )
  const memberDirectory = createMemberDirectory()
  const memberStores = createMembersStoreCache(api, memberDirectory)
  const threadStores = createThreadsStoreCache(api)
  const incomingShares =
    platform.incomingShare == null
      ? null
      : createIncomingShareStore(
          platform.incomingShare,
          api,
          timelines,
          async () => await auth.getToken(),
        )
  if (
    incomingShares !== null &&
    platform.incomingShare != null &&
    platform.secureStorage !== null
  ) {
    connectIncomingShareSession(
      platform.incomingShare,
      incomingShares,
      auth,
      platform.secureStorage,
      baseUrl,
    )
  }
  const attachments = createAttachmentStaging()
  const settings = createSettingsStore(storage, {
    // ADR 0132 § 4: a device that can build previews starts with them on; a
    // browser starts with cards that offer the homeserver, asked on a tap.
    linkPreviewsDefault:
      platform.linkPreview === undefined ? 'device+homeserver' : 'device',
  })
  // Instrumentation has to be live *before* anything worth measuring happens.
  // The room-list cache marks its read during this function, and `App`'s
  // effect — the other place the stored preference is applied — runs after
  // mount, far too late: those marks were silently dropped, and the ADR 0085
  // boot summary reported `read=null` on every device that enabled perf from
  // Settings rather than `?perf=1` (which latches inside `perfEnabled`).
  //
  // Only ever turns it *on*: `?perf=1` may already have latched, and passing
  // `false` here would clobber it.
  if (settings.perfMarks.peek()) {
    setPerfEnabled(true)
  }
  const accounts = createAccountsStore(api, async (accountId) => {
    // First, and synchronous: share cleanup below can throw.
    forgetAccountCaches(accountId, {
      timelines,
      memberStores,
      memberDirectory,
      threadStores,
    })
    try {
      await outbox.forgetAccount(accountId)
    } finally {
      await incomingShares?.invalidateAccount(accountId)
    }
  })
  const matrixOAuthQr = createMatrixOAuthQrStore(api, accounts, {
    storage: sessionStorage,
  })
  const matrixOAuthQrGrant = createMatrixOAuthQrGrantStore(api, {
    storage: sessionStorage,
  })
  const matrixOAuthBrowser = createMatrixOAuthBrowserStore(api, accounts, {
    storage: sessionStorage,
  })
  const qr = createBrowserQrAdapter()
  const cache = createIndexedDbCacheStore(
    appIndexedDb(),
    appCacheDatabaseName(),
  )
  requestPersistentStorage()
  const shell = isTauriRuntime() ? 'tauri' : 'browser'
  const telemetry = createTelemetryStore({
    cache,
    enabled: () =>
      settings.perfMarks.peek() && settings.persistTelemetry.peek(),
    context: {
      shell,
      display:
        shell === 'tauri' ? null : isInstalledDisplay() ? 'standalone' : 'tab',
      build: BUILD_INFO.displayVersion,
    },
  })
  // Registered here rather than imported by `perf.ts`: that module is imported
  // by stores and components, so reaching the service graph from it would be a
  // cycle. The sink keeps only what `PERSISTED_MARKS` allows.
  setTelemetrySink((name, at, detail) => telemetry.record(name, at, detail))
  // Resolved per operation rather than once: token-paste sign-in does not
  // reload the document, so a graph built while signed out would hold `null`
  // for the whole session and never write a thing — leaving the *next* launch
  // cold too, which on a phone is a launch the user sees.
  const namespace = () =>
    Promise.resolve(auth.getToken()).then(
      (token) => cacheNamespace(baseUrl, token),
      () => null,
    )
  const rooms = createRoomsStore(
    api,
    storage,
    createRoomListCache({
      cache,
      namespace,
      enabled: () => settings.cacheRoomList.peek(),
    }),
    {
      holdPreviewsAtStart: isRoomRoute(currentAppPathname() ?? ''),
      memberDirectory,
    },
  )
  const search = createSearchStore(api)
  const threadUnread = createThreadUnreadStore(undefined, rooms.isHiddenRoom)
  const ephemeral = createEphemeralStore()
  const ephemeralSender = createEphemeralSender(api)
  // Same-origin by default (the dev/reverse proxy); a cross-origin base is set
  // for separately-hosted deployments, exactly as the HTTP client resolves it.
  const live = createLiveConnection({
    mobile: isMobileShell(),
    socketFactory: () => {
      // A WebSocket bakes the token into its subprotocols at construction, so
      // the token must be available synchronously. Token-paste (M-W6) is sync;
      // an async provider (the Tauri keychain, M-W12) needs an async open path
      // that does not exist yet — until then it degrades to `offline` here.
      const token = auth.getToken()
      if (typeof token !== 'string') {
        throw new Error('live socket requires a synchronously available token')
      }
      return openLiveSocket(token, baseUrl, platform)
    },
  })
  const activeRoom = signal<string | null>(null)
  const activeThread = signal<ActiveThread | null>(null)
  const readActivity = createReadActivity()
  const composerFocus = signal(0)
  const deviceState = createDeviceStateStore(api, live, storage, {
    // The marker scopes and their cursors, under the room list's setting:
    // both are metadata (ADR 0131, ADR 0085).
    cache: createDeviceStateCache({
      cache,
      namespace,
      enabled: () => settings.cacheRoomList.peek(),
    }),
    beforeFullRead: deviceStateFullReadGate(rooms),
  })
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
  const roomMembers = createRoomMembersStore(api, live)
  const railSpaceBrowse = createSpaceBrowseStore(api, live)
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
  connectMessageGestureSession(auth, messageGestures)
  connectFavouriteSession(auth, favourites)
  connectSpaceOrderSession(auth, spaceOrder)
  connectLiveThreadUnread(
    live,
    rooms,
    accounts,
    threadUnread,
    activeThread,
    readActivity.canAutoRead,
  )
  const remotePushError = signal<string | null>(null)
  const remotePush = platform.remotePush ?? null
  if (remotePush !== null) {
    const permissionIsGranted = signal(false)
    const registration = createPushRegistration({
      remote: remotePush,
      signedIn: () => auth.signedIn.value,
      enabled: () => settings.messageNotifications.value,
      permissionGranted: () => permissionIsGranted.value,
      disclosure: () => settings.pushDisclosure.value,
      // ADR 0129: the one badge setting also decides whether APNs sends
      // carry the unread total while the app is suspended.
      badge: () => settings.appBadgeEnabled.value,
      refreshSession: () => auth.refreshNow(),
      onAccessTokenRefreshed: (listener) =>
        auth.onAccessTokenRefreshed(listener),
      accessToken: () => auth.getToken(),
      onBeforeSignOut: (hook, abandonPushCleanup) =>
        auth.onBeforeSignOut(hook, abandonPushCleanup),
      // A push retry may finish after another sign-out hook failed. Re-enter
      // those barriers; the deleted push record makes its own hook a no-op.
      finishSignOut: () => {
        // Do not await from the push retry's own queue: the repeated push
        // barrier is enqueued behind it. Observe the result outside that queue.
        void Promise.resolve(auth.clearToken()).then((cleared) => {
          if (cleared === false)
            remotePushError.value =
              'Device registration removed, but sign-out could not finish. Retry signing out in Settings.'
        })
      },
      put: (token, body) =>
        putPushRegistration(platform.fetch, baseUrl, token, body),
      remove: (token, id) =>
        deletePushRegistration(platform.fetch, baseUrl, token, id),
      storage,
      scheduleRetry: (run) => {
        const timer = setTimeout(run, 30_000)
        return () => clearTimeout(timer)
      },
      onRemoteFailure: (message) => {
        remotePushError.value = message
      },
    })
    const permissionKnown = signal(false)
    const applyPermission = (state: NotificationPermissionState) => {
      permissionIsGranted.value = state === 'granted'
      permissionKnown.value = true
    }
    void platform.notificationPermission().then(applyPermission, () => {
      permissionIsGranted.value = false
      permissionKnown.value = true
    })
    subscribeNotificationPermission(applyPermission)
    effect(() => {
      const signedIn = auth.signedIn.value
      const enabled = settings.messageNotifications.value
      // Read so a disclosure or badge change re-runs this effect. The
      // registration reads the current values itself when it PUTs.
      void settings.pushDisclosure.value
      void settings.appBadgeEnabled.value
      const known = permissionKnown.value
      // A grant or a revocation has to re-run reconcile. `permissionKnown`
      // stays true after the first read, so the granted bit is its own signal.
      const granted = permissionIsGranted.value
      if (signedIn && enabled && !known) {
        return
      }
      void granted
      void registration.reconcile()
    })
  }
  connectMessageNotifications(
    live,
    rooms,
    accounts,
    activeRoom,
    platform,
    () => settings.messageNotifications.value,
    undefined,
    undefined,
    remotePush === null
      ? undefined
      : {
          storage,
          readDeliveredEventIds: () => remotePush.deliveredEventIds(),
          onVisible: subscribeDocumentVisible,
        },
    { notifyWhileVisible: () => settings.notifyWhileVisible.value },
  )
  connectEphemeralPassthrough(live, ephemeral)
  connectReadMarkers(live, deviceState, rooms)
  connectThreadReadMarkers(live, threadUnread, deviceState)
  connectThreadReceipts(api, live, rooms, accounts, deviceState, threadUnread)
  connectDeviceStateFlush(deviceState)
  connectRoomListCacheFlush(rooms)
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
  connectCapabilities(auth.signedIn, capabilities, live.reconnects)
  const linkedEvents = createLinkedEventCache(api)
  connectLinkedEventCacheReset(auth, linkedEvents)
  return {
    auth,
    api,
    media,
    streamTickets,
    updates,
    timelines,
    polls,
    newPolls,
    redactPower,
    outbox,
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
    encryptionRecovery: signal<EncryptionRecoveryTarget | null>(null),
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
    roomMembers,
    railSpaceBrowse,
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
    platform,
    remotePushError,
    incomingShares,
  }
}

export const ServicesContext = createContext<AppServices | null>(null)

export function useServices(): AppServices {
  const services = useContext(ServicesContext)
  if (services === null) {
    throw new Error('useServices called outside <ServicesContext.Provider>')
  }
  return services
}
