import {
  batch,
  computed,
  signal,
  type ReadonlySignal,
  type Signal,
} from '@preact/signals'
import { perfMark, perfMarkBootRoomList } from '../perf'
import type { components } from '../api/schema'
import { recoveryRead, type Recovery } from '../api/recovery'
import {
  apiErrorCode,
  apiErrorMessage,
  isMissingRoute,
  requestFailureMessage,
  type ApiClient,
} from '../api/client'
import type { AccountDataChange } from '../api/frames'
import { markdownToPlainText } from '../markdown/markdown'
import { parseRoomTags, roomIdsInDirectMap, type RoomTag } from './favourites'
import {
  dmPeerAvatarFromMembers,
  isLikelyDm,
  isPackRoom,
  memberDisplay,
  needsDerivedTitle,
  ownRoomTitle,
  roomKey,
  userIdDisplay,
  wantsDmPeerAvatar,
  type MemberDto,
  type RoomDto,
} from './room-list'
import type { RoomListCache, RoomListServerView } from './room-list-cache'
import { mergeRoomListDelta } from './room-list-delta'
import { isPollStart } from '../polls'
import type { EventDto } from './timeline'
import type { MemberDirectory } from './member-directory'
import { appLocalStorage } from '../app-base'

export interface RoomPreview {
  /**
   * The room's `last_event_id` this preview was read for: what a newer
   * message or a stale answer is compared against. Not necessarily the
   * previewed message's own id, which is older when the newest event is not
   * a message (a reaction, a state change).
   */
  eventId: string
  senderDisplay: string
  body: string
}

export interface RoomUnreadCounts {
  notificationCount: number
  highlightCount: number
  /**
   * Unread messages whether or not they notify (issue #1310). A muted room
   * with new messages has this above `0` while `notificationCount` stays `0`.
   */
  messageCount: number
}

/**
 * A leave or forget. `pending` marks a `504`: axon stopped waiting for the
 * homeserver, which may still finish the call (ADR 0121 decision 5). That is
 * not a failure, and `message` says so instead of inviting a retry.
 */
export type RoomMembershipResult =
  { ok: true } | { ok: false; message: string; pending?: boolean }

/** What a leave that axon timed out on tells the user. */
export const LEAVE_PENDING_MESSAGE =
  "Your homeserver hasn't finished leaving this room yet. The room will drop off your list once it has, so there's no need to leave again."

/** What a forget that axon timed out on tells the user. */
export const FORGET_PENDING_MESSAGE =
  "Your homeserver hasn't finished forgetting this room yet. It will finish on its own, so there's no need to forget it again."

/**
 * Room-list refreshes after a pending leave, each delay counted from the one
 * before (30 s, 90 s, 210 s and 450 s after the `504`). The live bus carries no
 * membership change (issue #103), so nothing else would show the room going.
 * On prod, a leave of a 36,000-member space took Synapse 194 s and its retry
 * 328 s (issue #743). Until the first step, a second leave or forget of the
 * room is not sent: the first may still be running, and on prod the retry
 * cost Synapse more than the original. After it, a deliberate retry goes
 * through, since the `504` may have come from a proxy before axon ever saw
 * the call.
 */
export const PENDING_MEMBERSHIP_REFRESH_DELAYS_MS: readonly number[] = [
  30_000, 60_000, 120_000, 240_000,
]
/**
 * M19d room-settings write. Unlike `RoomMembershipResult` this carries the
 * error `code`, because the caller needs to tell a `forbidden` (the power
 * level was not enough after all — see `room-power`'s advisory gate) from an
 * ordinary failure.
 */
export type RoomSettingsResult =
  { ok: true } | { ok: false; message: string; code: string | null }
/**
 * A direct-message write. `unsupported` marks a server older than v0.3.12,
 * which has no route for it.
 */
export type RoomDirectResult =
  { ok: true } | { ok: false; message: string; unsupported?: true }
/** What Room Information and `/direct` say on a server without the route. */
export const DIRECT_UNSUPPORTED_MESSAGE =
  'This Axon server cannot mark direct messages. Update the server to change this here.'
export type RoomEntryResult =
  | { ok: true; roomId: string }
  | { ok: false; message: string; code: string | null; existingRoomId?: string }
type DmEncryption = 'encrypted' | 'unencrypted' | 'checking' | 'unknown'
export type CreateRoomRequest = components['schemas']['CreateRoomRequestDto']
type RoomPreviewDto = components['schemas']['RoomPreviewDto']

/** One row's wait for its preview (`enqueuePreview`). */
interface PreviewRequest {
  room: RoomDto
  /** The `last_event_id` this answers, and the stored preview's `eventId`. */
  eventId: string
  /** Its `requestedPreviews` key. */
  key: string
  queuedAt: number
  /** Batches this request has been part of that failed. */
  failures: number
  /** `sessionGeneration` when queued; another session's rows are dropped. */
  generation: number
}

export interface RoomsStore {
  /**
   * Every joined room, spaces and image pack rooms included: for looking a
   * room up. Anything that offers rooms to choose from reads `listedRooms`.
   */
  rooms: ReadonlySignal<RoomDto[]>
  /**
   * The joined rooms without the ones that only hold image packs, which Axon
   * hides (ADR 0156 § 2). Spaces are still here. Pack rooms have no unread
   * counts in this store either, so no total includes them.
   */
  listedRooms: ReadonlySignal<RoomDto[]>
  /**
   * Whether a joined room is one `listedRooms` leaves out. Reactive, and
   * `false` until the room's row arrives to say what it is.
   */
  isHiddenRoom(accountId: string, roomId: string): boolean
  /** Rooms whose server-derived notification count is nonzero. */
  unreadKeys: ReadonlySignal<ReadonlySet<string>>
  /**
   * Rooms with unread messages but no unread notifications, such as a muted
   * room with new messages (issue #1310). Disjoint from `unreadKeys`, so a
   * room is in at most one of the two.
   */
  activityKeys: ReadonlySignal<ReadonlySet<string>>
  /**
   * Sum of every room's notification count (ADR 0080) — a message-volume
   * total, unlike `unreadKeys.size`'s room-volume total. Used for the app
   * icon badge, where a stuck "1" while messages pile up in one room reads as
   * broken.
   */
  unreadTotal: ReadonlySignal<number>
  /**
   * True while there is *nothing to show* — not "a request is in flight".
   * Restoring the cache clears it before the network answers (ADR 0085
   * phase 2), which is the whole point: cached rows are something to show.
   */
  loading: ReadonlySignal<boolean>
  /**
   * True while the rows on screen came from the cache and no refresh has
   * confirmed them yet. Set by a restore, cleared by the first successful
   * refresh, and deliberately *not* cleared by a failed one — cached content
   * survives a failed refresh, still marked stale.
   */
  stale: ReadonlySignal<boolean>
  /**
   * True after a refresh has succeeded this session. A cache restore paints
   * rows without confirming them, and favourite migration waits for this
   * (ADR 0103) so it never uploads tags computed from a stale list.
   */
  confirmed: ReadonlySignal<boolean>
  error: Signal<string | null>
  /**
   * The last title each room was seen with, keyed by room key and persisted
   * across reloads, so a route can title a room before the list has loaded.
   * Read through `roomTitle(room, titles.value)`, which prefers the row's own
   * fields.
   */
  titles: ReadonlySignal<ReadonlyMap<string, string>>
  /**
   * The other person's avatar for one direct room, by room key, or `null`
   * while it is unknown or they have none. Shown by `roomListAvatarUrl` only
   * when the room has no avatar of its own. Reactive per room: a read
   * subscribes to that room's value alone, so one avatar landing does not
   * re-render every row (issue #250).
   */
  dmAvatar(key: string): string | null
  /**
   * Resolve the peer avatar for one rendered direct room with no room avatar,
   * named or not, once a session (issue #992). Called per rendered row, never
   * for the whole list: each is a `/members` read. Returns the release to call
   * when the row unmounts: a read still queued then is dropped, so rows
   * scrolled past do not hold up the ones on screen.
   */
  hydrateDmAvatar(room: RoomDto): () => void

  /** Fetch the room list (server-side membership filtering per ADR 0037). */
  refresh(recovery?: Recovery): Promise<void>
  /**
   * Fetch the room list in a request that starts now or later, never one
   * already in flight: for a frame that says the server's rows changed,
   * which a read started before the change cannot show. Calls made while one
   * read is in flight share the one read that follows it.
   */
  refreshAfterChange(): Promise<void>
  /**
   * Abandon everything belonging to the session that just ended.
   *
   * The service graph outlives a sign-out — nothing reloads the document — so
   * without this the next reader inherits the previous one's rows, and, worse,
   * a `/v1/rooms` request still in flight under the *old* token would land in
   * the new session and be persisted under the new reader's cache key. Bumps a
   * generation that in-flight completions are checked against, so those
   * responses are discarded rather than applied.
   *
   * Idempotent: calling it on an already-clean store writes no signals, which
   * is what lets it be driven from an effect (ADR 0085 phase 1's lesson —
   * an unconditional write there does not settle).
   */
  resetSession(): void
  /**
   * Refresh unless one has already settled this session, and resolve when the
   * list is as current as this store can make it.
   *
   * Every "load it if nobody else has" call site must go through this rather
   * than testing `loading` or `rooms.length`: a cache restore (ADR 0085 phase
   * 2) makes both of those say "loaded" while the rows are still unconfirmed,
   * so a guard written against them would leave the cached list to stand
   * forever on any route that is the only thing asking (issue #101) — and a
   * bulk mutation computed from it would write to a stale copy and report
   * success (issue #102).
   */
  ensureLoaded(): Promise<void>
  /**
   * Leave one room through M19b, then refresh authoritative room state. A
   * failure is the caller's to report, here and in `forgetRoom`: `error`, and
   * so the room list's banner, is left alone.
   */
  leaveRoom(accountId: string, roomId: string): Promise<RoomMembershipResult>
  /** Forget one left/banned room through M19b, then refresh room state. */
  forgetRoom(accountId: string, roomId: string): Promise<RoomMembershipResult>
  /**
   * The leave or forget of this room that axon timed out on and the store is
   * still waiting out, if any (see `PENDING_MEMBERSHIP_REFRESH_DELAYS_MS`).
   * Reactive: a component that reads it re-renders when it settles.
   */
  pendingMembership(
    accountId: string,
    roomId: string,
  ): 'leave' | 'forget' | null
  /** Set this room's name through M19d. An empty string clears it. */
  setRoomName(
    accountId: string,
    roomId: string,
    name: string,
  ): Promise<RoomSettingsResult>
  /** Set this room's topic through M19d. An empty string clears it. */
  setRoomTopic(
    accountId: string,
    roomId: string,
    topic: string,
  ): Promise<RoomSettingsResult>
  /** Claim an already-staged upload as this room's avatar through M19d. */
  setRoomAvatar(
    accountId: string,
    roomId: string,
    uploadId: string,
  ): Promise<RoomSettingsResult>
  /** Clear this room's avatar through M19d. */
  removeRoomAvatar(
    accountId: string,
    roomId: string,
  ): Promise<RoomSettingsResult>
  /**
   * Mark a room as a direct message, or stop marking it (ADR 0103): the
   * account's `m.direct`, which every client of the account reads. The row's
   * `is_direct` follows a write that worked at once; the `account_data`
   * frame the write causes says the same thing again.
   */
  setDirect(
    accountId: string,
    roomId: string,
    direct: boolean,
  ): Promise<RoomDirectResult>
  /** Join a room by id or alias through M19c, then refresh room state. */
  joinRoom(
    accountId: string,
    roomIdOrAlias: string,
    serverNames?: readonly string[],
  ): Promise<RoomEntryResult>
  /** Knock on a room by id or alias through M19c, then refresh room state. */
  knockRoom(
    accountId: string,
    roomIdOrAlias: string,
    reason?: string | null,
    serverNames?: readonly string[],
  ): Promise<RoomEntryResult>
  /** Create a room through M19c, then refresh room state. */
  createRoom(
    accountId: string,
    request: CreateRoomRequest,
  ): Promise<RoomEntryResult>
  /** Reuse a DM or create one, encrypted by default. An explicit choice limits reuse. */
  createDm(
    accountId: string,
    userId: string,
    encrypted?: boolean,
    options?: { allowUnknownEncryption: boolean },
  ): Promise<RoomEntryResult>
  /** Whether this account already has a DM start in progress with this user. */
  isStartingDm(accountId: string, userId: string): boolean
  /** The rows currently held, including an unconfirmed cache restore. */
  peekRooms(): readonly RoomDto[]
  /**
   * Replace one room's tags and return the generation of that write.
   * `0` when the room is not in the list. A newer generation wins a later
   * restore, so an in-flight failure cannot clobber a newer edit or frame.
   */
  assignRoomTags(key: string, tags: RoomTag[]): number
  /**
   * Put `tags` back when `generation` is still the latest assignment for
   * `key`. Returns false when a newer assignment has already landed.
   * Bumps the metadata sequence so an in-flight refresh keeps the restored
   * tags, and does not itself move the generation.
   */
  restoreRoomTags(
    key: string,
    generation: number,
    tags: RoomTag[] | undefined,
  ): boolean
  /** Apply one `account_data.changed` payload to the held rows. */
  applyAccountData(accountId: string, change: AccountDataChange): void
  /** Latest-message preview for one room. */
  preview(key: string): RoomPreview | undefined
  /** Server-derived unread notification count for one room. */
  unreadCount(key: string): number
  /**
   * Server-derived unread message count for one room, notifying or not
   * (issue #1310). `0` from a server that does not report it.
   */
  unreadMessageCount(key: string): number
  /**
   * Display name for a sender when this room's roster is already loaded.
   * `@localpart` until then, the same fallback `memberDisplay` uses.
   */
  senderDisplay(accountId: string, roomId: string, userId: string): string
  /**
   * Queue the latest-message preview for one room, if it has not been asked
   * for. Rows are read in batches (`POST /v1/rooms/previews`, issue #278).
   */
  hydratePreview(room: RoomDto): void
  /**
   * Hold preview reads while a room's first page loads, so they do not share
   * the link with it. Call the returned function when the page has loaded;
   * reads resume anyway after `PREVIEW_HOLD_MAX_MS`.
   */
  holdPreviews(): () => void
  /**
   * A live `timeline.event` for `(accountId, roomId)` at `ts` (M-W6 follow-up,
   * WCR-08): advance the room's `last_activity_ts` so the default "recent"
   * sort stays recent through a session, or — for a room not in the list —
   * trigger a refresh, which is how a newly joined room appears without a
   * reload.
   */
  noteActivity(accountId: string, roomId: string, ts: number): void
  /** Apply a live timeline event to room activity and preview state. */
  noteTimelineEvent(event: EventDto): void
  /**
   * Apply a live or optimistic unread-count update for one room. An omitted
   * `messageCount` is `0`: that is what marking a room read means, and what
   * a server without the count implies.
   */
  noteUnreadCounts(
    accountId: string,
    roomId: string,
    notificationCount: number,
    highlightCount: number,
    messageCount?: number,
  ): void
  /**
   * Zero the counts of many rooms ahead of the server, and return how to put
   * some of them back should it refuse. A room whose count the server has
   * reported since keeps the newer one.
   */
  clearUnreadCounts(
    rooms: readonly RoomDto[],
  ): (failed: readonly RoomDto[]) => void
  /** Apply a live `room_display_name.changed` value for one room (ADR 0118). */
  noteDisplayName(accountId: string, roomId: string, displayName: string): void
  /** Persist live patches still waiting on the cache-write delay, now. */
  flushCacheWrite(): void
}

/** How many member-list fetches run at once when resolving DM avatars. */
const DM_AVATAR_FETCH_CONCURRENCY = 4
/**
 * How long resolved DM avatars wait to be written back. Rows mount together,
 * so their reads land in a burst; one record write covers the burst.
 */
const DM_AVATAR_CACHE_WRITE_DELAY_MS = 2_000
/** Rooms per `POST /v1/rooms/previews`: the server's cap. */
const PREVIEW_BATCH_ROOMS = 50
/**
 * How long a queued preview waits for others to join its batch. The rows a
 * render mounts all queue within one effect pass, so a short wait is enough.
 */
const PREVIEW_BATCH_DELAY_MS = 30
/**
 * The longest a room's first page holds preview reads back (`holdPreviews`).
 * On a link where that page takes longer, the previews go out anyway: a batch
 * is a few kilobytes, and the room list is worth showing.
 */
const PREVIEW_HOLD_MAX_MS = 2_000
/** Delays before a failed batch is sent again; after the last, it is dropped. */
const PREVIEW_RETRY_DELAYS_MS: readonly number[] = [2_000, 10_000]
/** Per-room preview reads in flight at once, against a server without batches. */
const PREVIEW_PER_ROOM_CONCURRENCY = 4
const PREVIEW_PAGE_LIMIT = 50
const PREVIEW_MAX_PAGES = 3
const ROOM_TITLE_CACHE_KEY = 'axon.room_titles.v1'
/**
 * How long a live patch waits before the room-list cache is rewritten with it.
 * The first fill after a server upgrade sends about four
 * `room_display_name.changed` frames a second for the whole sweep (ADR 0118),
 * and each write serializes the entire list, so writes are coalesced. A restart
 * inside the window loses nothing the next refresh does not put back.
 */
const LIVE_PATCH_CACHE_WRITE_DELAY_MS = 5_000

/**
 * How long a room-list request waits on the server-view restore (ADR 0134)
 * before it goes out as a full read. A healthy restore is a namespace digest
 * and one IndexedDB read, tens of milliseconds; a stalled one, such as an open
 * blocked by another tab on an older schema, must not stall the list.
 */
const SERVER_VIEW_RESTORE_DEADLINE_MS = 500

export interface RoomsStoreOptions {
  /** Overrides `LIVE_PATCH_CACHE_WRITE_DELAY_MS`; tests pass 0. */
  cacheWriteDelayMs?: number
  /** Overrides `SERVER_VIEW_RESTORE_DEADLINE_MS`. */
  serverViewRestoreDeadlineMs?: number
  /**
   * Hold preview reads from the start, for a launch straight into a room:
   * cached rows paint and queue their previews before that room's page has
   * mounted to take its own hold (`holdPreviews`), which then replaces this.
   */
  holdPreviewsAtStart?: boolean
  /** Overrides `PREVIEW_BATCH_DELAY_MS`. */
  previewBatchDelayMs?: number
  /** Overrides `PREVIEW_HOLD_MAX_MS`. */
  previewHoldMaxMs?: number
  /** Overrides `PREVIEW_RETRY_DELAYS_MS`. */
  previewRetryDelaysMs?: readonly number[]
  /**
   * The account-wide name directory, taught every member list this store
   * reads (DM avatars, preview names). Each read takes the directory's epoch
   * before it goes out, so a list that lands after a sign-out or an account's
   * removal is dropped there.
   */
  memberDirectory?: MemberDirectory | null
}

/**
 * The cross-account room list (ADR 0046, M-W4). Rooms are titled from their
 * own fields, including the server's calculated `display_name` (ADR 0118), so
 * titles need no request of their own. A direct room with no avatar of its own
 * shows the other member's, read from its member list when its row is
 * rendered (`hydrateDmAvatar`) and kept in the room-list cache.
 */
export function createRoomsStore(
  api: ApiClient,
  storage: Storage = appLocalStorage(),
  cache: RoomListCache | null = null,
  options: RoomsStoreOptions = {},
): RoomsStore {
  const cacheWriteDelayMs =
    options.cacheWriteDelayMs ?? LIVE_PATCH_CACHE_WRITE_DELAY_MS
  const serverViewRestoreDeadlineMs =
    options.serverViewRestoreDeadlineMs ?? SERVER_VIEW_RESTORE_DEADLINE_MS
  const previewBatchDelayMs =
    options.previewBatchDelayMs ?? PREVIEW_BATCH_DELAY_MS
  const previewHoldMaxMs = options.previewHoldMaxMs ?? PREVIEW_HOLD_MAX_MS
  const previewRetryDelaysMs =
    options.previewRetryDelaysMs ?? PREVIEW_RETRY_DELAYS_MS
  const rooms = signal<RoomDto[]>([])
  // The same array when nothing is hidden, so most readers see one identity.
  const listedRooms = computed(() =>
    rooms.value.some(isPackRoom)
      ? rooms.value.filter((room) => !isPackRoom(room))
      : rooms.value,
  )
  const unreadKeys = signal<ReadonlySet<string>>(new Set())
  const activityKeys = signal<ReadonlySet<string>>(new Set())
  /** Sum of every room's `notificationCount` (ADR 0080's app-icon badge). */
  const unreadTotal = signal(0)
  const loading = signal(true)
  const stale = signal(false)
  const confirmed = signal(false)
  const pendingDmStarts = signal<
    readonly { accountId: string; userId: string }[]
  >([])
  const error = signal<string | null>(null)
  const titles = signal<ReadonlyMap<string, string>>(loadTitleCache(storage))
  /**
   * DM peer avatars by room key (`null`: the peer has none), as read this
   * session or restored from the room-list cache.
   */
  const dmAvatarEntries = new Map<string, string | null>()
  /** One DM-avatar signal per room, so an avatar landing wakes only its row. */
  const dmAvatarSlots = new Map<string, Signal<string | null>>()
  /**
   * Keys whose row has asked for a DM-avatar read this session. A cached
   * avatar is only a first paint: Axon serves an avatar's media only while
   * the room's current state names it (`room_state_authorizes_avatar`), so a
   * superseded one would 404 and fall back to the letter. Every rendered row
   * therefore re-reads once a session, whatever the cache holds.
   */
  const requested = new Set<string>()
  /**
   * The latest DM-avatar read started for each key. An answer from an older
   * read, overtaken by a re-read after a membership change, is dropped.
   */
  const dmAvatarReads = new Map<string, number>()
  let dmAvatarReadSeq = 0
  /** Rooms waiting for a DM-avatar read. */
  const dmAvatarQueue: RoomDto[] = []
  /**
   * How many mounted rows (or Room Information panels) want each key's
   * avatar. Not session state: it counts mounts, so `resetSession` keeps it.
   */
  const dmAvatarViewers = new Map<string, number>()
  let dmAvatarActive = 0
  /** Whether this session has started reading its cached DM avatars back. */
  let dmAvatarRestoreStarted = false
  /** The scheduled write-back of resolved DM avatars, if any. */
  let dmAvatarWriteTimer: ReturnType<typeof setTimeout> | null = null
  /** Preview cache keys: `${roomKey}\0${last_event_id}`. */
  const requestedPreviews = new Set<string>()
  /** One preview signal per room, so a live event wakes only its row. */
  const previewSlots = new Map<string, Signal<RoomPreview | undefined>>()
  /** Previews waiting for the next batch. */
  const previewQueue: PreviewRequest[] = []
  let previewFlushTimer: ReturnType<typeof setTimeout> | null = null
  let previewBatchInFlight = false
  const previewRetryTimers = new Set<ReturnType<typeof setTimeout>>()
  /** Set when the server has no batch route; see `pumpPerRoomPreviews`. */
  let previewsPerRoom = false
  /**
   * 404/405 answers to batches since the last answered one. One could be a
   * proxy or a restart; the second in a row settles it.
   */
  let unsupportedAnswers = 0
  const perRoomQueue: PreviewRequest[] = []
  let perRoomActive = 0
  /**
   * Outstanding `holdPreviews` holds, each by the timer that caps it. Every
   * hold has its own cap, so a page that takes one after an earlier hold ran
   * out still gets the full `previewHoldMaxMs`.
   */
  const previewHolds = new Set<ReturnType<typeof setTimeout>>()
  /**
   * The `holdPreviewsAtStart` hold, until a room page replaces it or the
   * session ends.
   */
  let startPreviewRelease: (() => void) | null = null
  /**
   * Sender display names by room key and user id, as previews reported them
   * (`null`: none set). Names a live message's sender without a member list.
   */
  const senderNames = new Map<string, Map<string, string | null>>()
  /** One unread-count signal per room, so a count update wakes only its row. */
  const unreadSlots = new Map<string, Signal<RoomUnreadCounts>>()
  /**
   * Member lists by `roomKey(room)`: DM avatars, the existing-DM lookup, and
   * previews from a server without the batch route.
   */
  const members = new Map<string, Promise<MemberDto[]>>()
  /** Rosters that have already resolved, so a notification can name the sender. */
  const resolvedMembers = new Map<string, readonly MemberDto[]>()
  /** Rooms this session successfully left/forgot before sync caught up. */
  const locallyHiddenRooms = new Set<string>()
  /**
   * Leaves and forgets axon timed out on, by `roomKey` and then verb, each
   * with the timer for its next step (`PENDING_MEMBERSHIP_REFRESH_DELAYS_MS`)
   * and whether that step is past the first, when a retry may go out. A room
   * can hold both: a pending leave that finished, then a forget that timed
   * out. `pendingVerbs` mirrors it for rendering.
   */
  const pendingMemberships = new Map<
    string,
    Map<
      'leave' | 'forget',
      { timer: ReturnType<typeof setTimeout>; retryable: boolean }
    >
  >()
  const pendingVerbs = signal<ReadonlyMap<string, 'leave' | 'forget'>>(
    new Map(),
  )
  /**
   * Copy `pendingMemberships` into `pendingVerbs`, a pending leave ahead of a
   * pending forget, since the room is still listed until the leave lands.
   * Writes only on a change, because `resetSession` runs inside an effect.
   */
  function publishPendingMemberships(): void {
    const next = new Map<string, 'leave' | 'forget'>()
    for (const [key, verbs] of pendingMemberships) {
      next.set(key, verbs.has('leave') ? 'leave' : 'forget')
    }
    const current = pendingVerbs.peek()
    if (
      current.size === next.size &&
      [...next].every(([key, verb]) => current.get(key) === verb)
    ) {
      return
    }
    pendingVerbs.value = next
  }
  /**
   * Monotonic counter of live metadata patches, and the value each room was
   * last patched at. `doRefresh` compares against the value it captured when
   * it started, so a response that predates a frame cannot overwrite it.
   *
   * The race this closes: setting an avatar returns before the homeserver has
   * told Axon about it (measured at ~400-600ms), so the fallback refresh fired
   * on save reads a room with no avatar. The `m.room.avatar` frame lands
   * meanwhile and patches it in — and then the older response arrives and, in
   * replacing the list wholesale, erases it. The user sees their upload
   * silently do nothing.
   */
  let metadataPatchSeq = 0
  /** `roomKey` -> per-field sequence number of the last live patch. */
  const metadataPatchedAt = new Map<
    string,
    Partial<Record<LiveRoomField, number>>
  >()
  /**
   * `room_display_name.changed` values for rooms the list did not hold when
   * they arrived, keyed by `roomKey` with the metadata sequence they arrived
   * at. The frame most likely to land this way is the one that matters most:
   * a first fill racing the first `/v1/rooms` response, which read the row
   * before the server wrote it. The server publishes only after its write
   * commits, so a response requested after `seq` already has the value; one
   * requested before it is completed from here (`withPendingDisplayNames`).
   * An entry is dropped by the first applied refresh that lists its room, not
   * by any refresh: a response that omits the room says nothing about it, and
   * keeping the entry means a later response that raced the server's write
   * can still be completed. Bounded by the number of rooms; emptied on
   * sign-out.
   */
  const pendingDisplayNames = new Map<string, { value: string; seq: number }>()
  /** The scheduled write-back of live patches to `cache`, if any. */
  let cacheWriteTimer: ReturnType<typeof setTimeout> | null = null
  /** `roomKey` -> generation returned by the latest `assignRoomTags`. */
  const tagGenByKey = new Map<string, number>()
  /** `roomKey` -> metadata sequence of the latest tag write or live frame. */
  const tagsPatchedAt = new Map<string, number>()
  /** Account id -> metadata sequence of the latest `m.direct` patch. */
  const directPatchedAt = new Map<string, number>()
  /**
   * Room creation can return before sync has reflected the m.room.name/topic
   * events into `/v1/rooms`. Keep the user's explicit create-room metadata as
   * a local fill-only overlay so a named one-invite room doesn't temporarily
   * render as a member-derived DM.
   */
  const locallyCreatedRoomMetadata = new Map<
    string,
    { name: string | null; topic: string | null }
  >()

  async function fetchDmAvatar(
    room: RoomDto,
    generation: number,
    read: number,
  ): Promise<void> {
    const epoch = options.memberDirectory?.epoch(room.account_id) ?? 0
    let data
    try {
      ;({ data } = await api.GET(
        '/v1/accounts/{account_id}/rooms/{room_id}/members',
        {
          params: {
            path: { account_id: room.account_id, room_id: room.room_id },
          },
        },
      ))
    } catch {
      // Network-level failure: a rejection here would otherwise reach the
      // fire-and-forget call in `pumpDmAvatars` unhandled (WCR-02). Same
      // policy as the envelope-error path below.
      return
    }
    if (data === undefined) {
      // Error envelope. Leave `requested` set: a failing room is not retried
      // this session (matching the TUI's per-room rate limiting in spirit);
      // the row keeps its letter avatar.
      return
    }
    // Same identity guard as `doRefresh`: this is a `/members` response for a
    // room the previous reader was in, and their DM correspondent's avatar
    // must not reappear in the next reader's list (#115).
    if (generation !== sessionGeneration) {
      return
    }
    options.memberDirectory?.record(room.account_id, data.data, epoch)
    if (dmAvatarReads.get(roomKey(room)) !== read) {
      // A membership change started a newer read of this roster.
      return
    }
    const avatar = dmPeerAvatarFromMembers(room.account_user_id, data.data)
    if (avatar === undefined) {
      // Not exactly one other member: a partial list, or not a 1:1. Neither
      // says the peer has no avatar, so nothing is kept, a picture already
      // shown stays, and the next launch asks again.
      return
    }
    setDmAvatar(roomKey(room), avatar)
    scheduleDmAvatarWrite()
  }

  function dmAvatarSlot(key: string): Signal<string | null> {
    const existing = dmAvatarSlots.get(key)
    if (existing !== undefined) {
      return existing
    }
    const created = signal<string | null>(dmAvatarEntries.get(key) ?? null)
    dmAvatarSlots.set(key, created)
    return created
  }

  function setDmAvatar(key: string, avatar: string | null): void {
    dmAvatarEntries.set(key, avatar)
    const slot = dmAvatarSlots.get(key)
    if (slot !== undefined) {
      // A signal ignores an equal write, so an unchanged answer wakes no row.
      slot.value = avatar
    }
  }

  function hydrateDmAvatar(room: RoomDto): () => void {
    if (!wantsDmPeerAvatar(room)) {
      return () => {}
    }
    const key = roomKey(room)
    dmAvatarViewers.set(key, (dmAvatarViewers.get(key) ?? 0) + 1)
    requestDmAvatar(room)
    let released = false
    return () => {
      if (released) {
        return
      }
      released = true
      const viewers = (dmAvatarViewers.get(key) ?? 1) - 1
      if (viewers > 0) {
        dmAvatarViewers.set(key, viewers)
        return
      }
      dmAvatarViewers.delete(key)
      // A read not yet started is dropped, and the row asks again if it
      // scrolls back. Otherwise a fast scroll through hundreds of DMs queues a
      // read for every row passed, and the rows on screen wait behind them.
      const queued = dmAvatarQueue.findIndex(
        (waiting) => roomKey(waiting) === key,
      )
      if (queued !== -1) {
        dmAvatarQueue.splice(queued, 1)
        requested.delete(key)
      }
    }
  }

  function requestDmAvatar(room: RoomDto): void {
    const key = roomKey(room)
    if (requested.has(key)) {
      return
    }
    requested.add(key)
    dmAvatarQueue.push(room)
    if (!dmAvatarRestoreStarted) {
      void restoreDmAvatars()
    }
    pumpDmAvatars()
  }

  /**
   * A live `m.room.member` event in a direct room: the peer may have changed
   * their avatar, or left. Re-read the roster now, but only for a room whose
   * row has asked this session; any other row asks when it renders. That
   * bound matters: a bridge refreshing its contacts' profiles sends one of
   * these to every portal DM at once.
   */
  function noteDmMemberEvent(room: RoomDto, event: EventDto): void {
    if (
      event.type !== 'm.room.member' ||
      event.state_key === room.account_user_id ||
      !wantsDmPeerAvatar(room)
    ) {
      return
    }
    const key = roomKey(room)
    if (!requested.delete(key)) {
      return
    }
    requestDmAvatar(room)
  }

  /**
   * Start queued DM-avatar reads, up to the concurrency cap. Like previews,
   * they wait out `holdPreviews`: a room's first page should not share the
   * link with avatars for rows the user is not opening.
   */
  function pumpDmAvatars(): void {
    while (
      !previewsHeld() &&
      dmAvatarActive < DM_AVATAR_FETCH_CONCURRENCY &&
      dmAvatarQueue.length > 0
    ) {
      const room = dmAvatarQueue.shift()!
      dmAvatarReadSeq += 1
      dmAvatarReads.set(roomKey(room), dmAvatarReadSeq)
      dmAvatarActive += 1
      void fetchDmAvatar(room, sessionGeneration, dmAvatarReadSeq).finally(
        () => {
          dmAvatarActive -= 1
          pumpDmAvatars()
        },
      )
    }
  }

  /**
   * Read this reader's cached DM avatars back, once a session, as a first
   * paint. Started at construction so a cached avatar shows with its row, and
   * by the first row of a session that began after a sign-out. Reads do not
   * wait for it: each rendered row re-reads anyway (`requested`).
   */
  async function restoreDmAvatars(): Promise<void> {
    dmAvatarRestoreStarted = true
    const generation = sessionGeneration
    let restored: ReadonlyMap<string, string | null> | undefined
    try {
      restored = await cache?.readDmAvatars()
    } catch {
      // An unreadable cache costs the first paint, nothing more.
    }
    if (generation !== sessionGeneration) {
      // The session ended mid-read: these were the previous reader's.
      return
    }
    for (const [key, avatar] of restored ?? []) {
      // A read this session already answered is newer than any cached one.
      // One still out lands after this and replaces it.
      if (!dmAvatarEntries.has(key)) {
        setDmAvatar(key, avatar)
      }
    }
  }

  function scheduleDmAvatarWrite(): void {
    if (cache === null || dmAvatarWriteTimer !== null) {
      return
    }
    const generation = sessionGeneration
    dmAvatarWriteTimer = setTimeout(() => {
      dmAvatarWriteTimer = null
      if (generation === sessionGeneration) {
        writeDmAvatars()
      }
    }, DM_AVATAR_CACHE_WRITE_DELAY_MS)
  }

  function cancelDmAvatarWrite(): void {
    if (dmAvatarWriteTimer !== null) {
      clearTimeout(dmAvatarWriteTimer)
      dmAvatarWriteTimer = null
    }
  }

  function writeDmAvatars(): void {
    // Once the list is confirmed, a room it no longer holds is left or
    // forgotten: its entry goes, so the record stays bounded by the DMs.
    if (settled) {
      const listed = new Set(rooms.value.map(roomKey))
      for (const key of [...dmAvatarEntries.keys()]) {
        if (!listed.has(key)) {
          dmAvatarEntries.delete(key)
        }
      }
    }
    cache?.writeDmAvatars(dmAvatarEntries)
  }

  function cacheRoomListTitles(current: readonly RoomDto[]): void {
    const next = new Map(titles.value)
    let changed = false
    for (const room of current) {
      const title = ownRoomTitle(room)?.trim()
      if (
        title !== undefined &&
        title !== '' &&
        next.get(roomKey(room)) !== title
      ) {
        next.set(roomKey(room), title)
        changed = true
      }
    }
    if (changed) {
      titles.value = next
      saveTitleCache(storage, next)
    }
  }

  function applyLocalRoomMetadata(current: RoomDto[]): RoomDto[] {
    let changed = false
    const next = current.map((room) => {
      const key = roomKey(room)
      const metadata = locallyCreatedRoomMetadata.get(key)
      if (metadata === undefined) {
        return room
      }
      const name = blankRoomField(room.name) ? metadata.name : room.name
      const topic = blankRoomField(room.topic) ? metadata.topic : room.topic
      if (name === room.name && topic === room.topic) {
        return room
      }
      changed = true
      return { ...room, name, topic }
    })
    return changed ? next : current
  }

  /**
   * Keep name/topic/avatar/display name, tags, and `is_direct` from a patch
   * that arrived after this refresh was issued. Activity and membership stay
   * the server's: a stale value there self-corrects on the next refresh.
   * Unread counts are not list state, so `syncUnreadCounts` guards them.
   */
  function keepFresherMetadata(
    incoming: RoomDto[],
    seqAtStart: number,
  ): RoomDto[] {
    if (metadataPatchSeq === seqAtStart) {
      return incoming
    }
    const live = new Map(rooms.value.map((room) => [roomKey(room), room]))
    return incoming.map((room) => {
      const key = roomKey(room)
      const patched = live.get(key)
      if (patched === undefined) {
        return room
      }
      // Per field, not per room: a live `m.room.name` frame says nothing
      // about the topic, and this response may legitimately carry a newer
      // topic set by another client that has not reached this socket yet.
      let kept = room
      const patchedAt = metadataPatchedAt.get(key)
      if (patchedAt !== undefined) {
        for (const field of ROOM_METADATA_FIELDS) {
          if ((patchedAt[field] ?? 0) > seqAtStart) {
            kept = { ...kept, [field]: patched[field] }
          }
        }
      }
      if ((tagsPatchedAt.get(key) ?? 0) > seqAtStart) {
        kept = { ...kept, tags: patched.tags ?? [] }
      }
      if ((directPatchedAt.get(room.account_id) ?? 0) > seqAtStart) {
        kept = { ...kept, is_direct: patched.is_direct === true }
      }
      return kept
    })
  }

  /**
   * The room's member list, fetched once and cached for the store's lifetime.
   * Previews re-resolve on every new message; the names behind them do not, so
   * this must not become a `/members` round trip per inbound event.
   */
  function roomMembers(room: RoomDto): Promise<MemberDto[]> {
    const key = roomKey(room)
    const cached = members.get(key)
    if (cached !== undefined) {
      return cached
    }
    const generation = sessionGeneration
    const epoch = options.memberDirectory?.epoch(room.account_id) ?? 0
    const pending = api
      .GET('/v1/accounts/{account_id}/rooms/{room_id}/members', {
        params: {
          path: { account_id: room.account_id, room_id: room.room_id },
        },
      })
      .then((result): MemberDto[] => {
        // An error envelope is no roster. It stays cached as empty, so a
        // failing room is not re-asked on every preview, but teaches nothing.
        if (result.data === undefined) {
          return []
        }
        const list = result.data.data
        // Same identity guard as `fetchDmAvatar`: the previous reader's room,
        // answered after `resetSession`.
        if (generation === sessionGeneration) {
          resolvedMembers.set(key, list)
          options.memberDirectory?.record(room.account_id, list, epoch)
        }
        return list
      })
      .catch(() => {
        // Don't cache a failure: the next preview may as well try again.
        if (generation === sessionGeneration) {
          members.delete(key)
        }
        return []
      })
    members.set(key, pending)
    return pending
  }

  function previewSlot(key: string): Signal<RoomPreview | undefined> {
    const existing = previewSlots.get(key)
    if (existing !== undefined) {
      return existing
    }
    const created = signal<RoomPreview | undefined>(undefined)
    previewSlots.set(key, created)
    return created
  }

  function unreadSlot(key: string): Signal<RoomUnreadCounts> {
    const existing = unreadSlots.get(key)
    if (existing !== undefined) {
      return existing
    }
    const created = signal<RoomUnreadCounts>({
      notificationCount: 0,
      highlightCount: 0,
      messageCount: 0,
    })
    unreadSlots.set(key, created)
    return created
  }

  /** The two room sets a full sync rebuilds rather than patches. */
  interface NextKeySets {
    unread: Set<string>
    activity: Set<string>
  }

  function setUnreadCounts(
    key: string,
    counts: RoomUnreadCounts,
    next?: NextKeySets,
  ): void {
    const slot = unreadSlot(key)
    const current = slot.value
    if (
      current.notificationCount !== counts.notificationCount ||
      current.highlightCount !== counts.highlightCount ||
      current.messageCount !== counts.messageCount
    ) {
      unreadTotal.value += counts.notificationCount - current.notificationCount
      slot.value = counts
    }
    const notifying = counts.notificationCount > 0
    // Activity is unread messages with nothing to badge, so a room is never
    // in both sets.
    const active = !notifying && counts.messageCount > 0
    if (next !== undefined) {
      if (notifying) {
        next.unread.add(key)
      }
      if (active) {
        next.activity.add(key)
      }
      return
    }
    unreadKeys.value = withMember(unreadKeys.value, key, notifying)
    activityKeys.value = withMember(activityKeys.value, key, active)
  }

  /**
   * `metadataPatchSeq` as of each room's last `noteUnreadCounts`. A count set
   * after a list read was issued is newer than the one its response carries.
   */
  const countsPatchedAt = new Map<string, number>()
  /**
   * The newest list read whose counts were applied, as the `metadataPatchSeq`
   * it was issued at. It has replaced every count patched before then.
   */
  let countsReadAt = -1

  /**
   * Rebuild every room's counts from list rows, except those set after
   * `seqAtStart`, when the rows were asked for. Without that, a response
   * already in flight when a room was read puts its old badge back, and
   * nothing takes it off until the next list read.
   *
   * A room missing from the rows loses its counts, unless they are newer than
   * the rows: a room just joined can get its first count before any response
   * lists it. A room hidden here has been left, so it never keeps them.
   *
   * A pack room has none, including a count that came before its row did.
   */
  function syncUnreadCounts(current: RoomDto[], seqAtStart: number): void {
    countsReadAt = Math.max(countsReadAt, seqAtStart)
    const next: NextKeySets = { unread: new Set(), activity: new Set() }
    const liveKeys = new Set<string>()
    const patchedSince = (key: string) =>
      (countsPatchedAt.get(key) ?? -1) > seqAtStart
    for (const room of current) {
      const key = roomKey(room)
      liveKeys.add(key)
      setUnreadCounts(
        key,
        isPackRoom(room)
          ? NO_UNREAD
          : patchedSince(key)
            ? unreadSlot(key).peek()
            : {
                notificationCount: countFromRoom(room.notification_count),
                highlightCount: countFromRoom(room.highlight_count),
                messageCount: countFromRoom(room.unread_message_count),
              },
        next,
      )
    }
    for (const [key, slot] of unreadSlots) {
      if (!liveKeys.has(key)) {
        const keep = patchedSince(key) && !locallyHiddenRooms.has(key)
        setUnreadCounts(key, keep ? slot.peek() : NO_UNREAD, next)
      }
    }
    unreadKeys.value = next.unread
    activityKeys.value = next.activity
  }

  /**
   * `rows` with the counts on screen, for the cache. The rows themselves keep
   * the counts of the last list read, so caching them as they are would bring
   * a cleared badge back at the next start.
   */
  function withCurrentCounts(rows: readonly RoomDto[]): RoomDto[] {
    return rows.map((room) => {
      const counts = unreadSlot(roomKey(room)).peek()
      return countFromRoom(room.notification_count) ===
        counts.notificationCount &&
        countFromRoom(room.highlight_count) === counts.highlightCount &&
        countFromRoom(room.unread_message_count) === counts.messageCount
        ? room
        : {
            ...room,
            notification_count: counts.notificationCount,
            highlight_count: counts.highlightCount,
            unread_message_count: counts.messageCount,
          }
    })
  }

  function setPreview(key: string, preview: RoomPreview): void {
    const slot = previewSlot(key)
    const current = slot.value
    if (
      current !== undefined &&
      current.eventId === preview.eventId &&
      current.senderDisplay === preview.senderDisplay &&
      current.body === preview.body
    ) {
      return
    }
    slot.value = preview
  }

  /**
   * Queue one room's preview for the next batch read. Each `last_event_id` is
   * asked for once: a row that re-renders, or a live event the row then
   * hydrates for, does not ask twice.
   */
  function enqueuePreview(room: RoomDto, eventId: string): void {
    const key = `${roomKey(room)}\0${eventId}`
    if (requestedPreviews.has(key)) {
      return
    }
    requestedPreviews.add(key)
    const request: PreviewRequest = {
      room,
      eventId,
      key,
      queuedAt: performance.now(),
      failures: 0,
      generation: sessionGeneration,
    }
    if (previewsPerRoom) {
      perRoomQueue.push(request)
      pumpPerRoomPreviews()
      return
    }
    previewQueue.push(request)
    schedulePreviewFlush()
  }

  /**
   * Flush on a short timer rather than per row: the rows a render mounts all
   * run their effects in one pass, so one timer collects them into one batch.
   */
  function schedulePreviewFlush(): void {
    if (previewFlushTimer !== null) {
      return
    }
    previewFlushTimer = setTimeout(() => {
      previewFlushTimer = null
      void flushPreviews()
    }, previewBatchDelayMs)
  }

  /** One batch at a time; the next goes out when this one settles. */
  async function flushPreviews(): Promise<void> {
    if (previewBatchInFlight || previewsHeld() || previewQueue.length === 0) {
      return
    }
    if (previewsPerRoom) {
      // A retry that came due after the fallback, or rows a batch queued
      // while the one that found the route missing was out.
      perRoomQueue.push(...previewQueue.splice(0))
      pumpPerRoomPreviews()
      return
    }
    const batch = previewQueue.splice(0, PREVIEW_BATCH_ROOMS)
    previewBatchInFlight = true
    try {
      await sendPreviewBatch(batch)
    } finally {
      previewBatchInFlight = false
    }
    if (previewQueue.length > 0) {
      schedulePreviewFlush()
    }
  }

  /**
   * Still worth answering: the room is listed and its newest message is still
   * the one this request was for. A newer one has a request of its own.
   */
  function isCurrentPreviewRequest(request: PreviewRequest): boolean {
    if (request.generation !== sessionGeneration) {
      return false
    }
    const index = findRoomIndex(request.room.account_id, request.room.room_id)
    return index !== -1 && rooms.value[index].last_event_id === request.eventId
  }

  /**
   * `isCurrentPreviewRequest`, forgetting a request that fails it because its
   * room is no longer listed: when the room comes back with the same newest
   * message, its row asks again. A room listed under a newer message keeps
   * the key, so the old message is never read twice; an earlier session's
   * keys went with `resetSession`.
   */
  function keepPreviewRequest(request: PreviewRequest): boolean {
    if (isCurrentPreviewRequest(request)) {
      return true
    }
    if (
      request.generation === sessionGeneration &&
      findRoomIndex(request.room.account_id, request.room.room_id) === -1
    ) {
      requestedPreviews.delete(request.key)
    }
    return false
  }

  async function sendPreviewBatch(batch: PreviewRequest[]): Promise<void> {
    const generation = sessionGeneration
    const current = batch.filter(keepPreviewRequest)
    if (current.length === 0) {
      return
    }
    const refs = new Map<string, { account_id: string; room_id: string }>()
    for (const request of current) {
      refs.set(roomKey(request.room), {
        account_id: request.room.account_id,
        room_id: request.room.room_id,
      })
    }
    const sentAt = performance.now()
    let status: number | null = null
    let previews: RoomPreviewDto[] | undefined
    try {
      const result = await api.POST('/v1/rooms/previews', {
        body: { rooms: [...refs.values()] },
      })
      status = result.response.status
      previews = result.data?.data
    } catch {
      // A deadline or a dropped connection: retried below like a 5xx.
    }
    if (generation !== sessionGeneration) {
      return
    }
    const outcome =
      status === 404 || status === 405
        ? 'unsupported'
        : previews === undefined
          ? 'failed'
          : 'ok'
    perfMark('room-list:previews', {
      rooms: refs.size,
      found: previews?.length ?? null,
      // How long the oldest row in the batch waited to be sent: the hold
      // behind the open room's first page, plus the flush timer.
      wait: Math.round(
        sentAt - Math.min(...current.map((request) => request.queuedAt)),
      ),
      ms: Math.round(performance.now() - sentAt),
      outcome,
      status,
      attempt: Math.max(...current.map((request) => request.failures)) + 1,
    })
    if (outcome === 'unsupported') {
      // A server older than the batch route: POST to an unknown `/v1/` path
      // is a 405 (the catch-all is GET-only), or a 404 behind a proxy. Ask
      // once more after the first retry delay before reading this session's
      // previews the old way from here on, so a passing 404 does not.
      unsupportedAnswers += 1
      if (unsupportedAnswers < 2 && previewRetryDelaysMs.length > 0) {
        requeuePreviews(current, previewRetryDelaysMs[0])
        return
      }
      previewsPerRoom = true
      perRoomQueue.push(...current, ...previewQueue.splice(0))
      pumpPerRoomPreviews()
      return
    }
    if (previews === undefined) {
      retryPreviews(current)
      return
    }
    unsupportedAnswers = 0
    const byRoom = new Map(
      previews.map((preview) => [roomKey(preview), preview]),
    )
    for (const request of current) {
      const preview = byRoom.get(roomKey(request.room))
      // Absent: the room has nothing to preview, which is an answer too.
      if (keepPreviewRequest(request) && preview !== undefined) {
        applyServerPreview(request, preview)
      }
    }
  }

  /**
   * Put a failed batch back at the front of the queue after a delay, and give
   * up after the last one. A room given up on drops its `requestedPreviews`
   * key, so the next time its row mounts it asks again.
   */
  function retryPreviews(failed: PreviewRequest[]): void {
    // By each request's own failures: a batch can mix rows asking for the
    // first time with rows already sent again.
    const byFailures = new Map<number, PreviewRequest[]>()
    for (const request of failed) {
      request.failures += 1
      if (request.failures > previewRetryDelaysMs.length) {
        requestedPreviews.delete(request.key)
        continue
      }
      const again = byFailures.get(request.failures)
      if (again === undefined) {
        byFailures.set(request.failures, [request])
      } else {
        again.push(request)
      }
    }
    for (const [failures, again] of byFailures) {
      requeuePreviews(again, previewRetryDelaysMs[failures - 1])
    }
  }

  /** Put `requests` back at the front of the queue after `delay`. */
  function requeuePreviews(requests: PreviewRequest[], delay: number): void {
    const timer = setTimeout(() => {
      previewRetryTimers.delete(timer)
      previewQueue.unshift(...requests)
      schedulePreviewFlush()
    }, delay)
    previewRetryTimers.add(timer)
  }

  function applyServerPreview(
    request: PreviewRequest,
    preview: RoomPreviewDto,
  ): void {
    const key = roomKey(request.room)
    const name = preview.sender_display_name?.trim()
    const displayName = name === undefined || name === '' ? null : name
    learnSenderName(key, preview.sender, displayName)
    // The server cuts the raw body; markdown is stripped here, as for a live
    // event, and a body that is only markup previews as nothing.
    const body = previewBody(preview.body)
    if (body === undefined) {
      return
    }
    setPreview(key, {
      eventId: request.eventId,
      senderDisplay: displayName ?? userIdDisplay(preview.sender),
      body,
    })
  }

  function learnSenderName(
    key: string,
    userId: string,
    displayName: string | null,
  ): void {
    let names = senderNames.get(key)
    if (names === undefined) {
      names = new Map()
      senderNames.set(key, names)
    }
    names.set(userId, displayName)
  }

  /**
   * The sender's name in this room if this store already knows it, from a
   * loaded member list or an earlier preview; `undefined` when it does not.
   */
  function knownSenderDisplay(key: string, userId: string): string | undefined {
    const member = resolvedMembers
      .get(key)
      ?.find((candidate) => candidate.user_id === userId)
    if (member !== undefined) {
      return memberDisplay(member)
    }
    const names = senderNames.get(key)
    if (names?.has(userId) === true) {
      return names.get(userId) ?? userIdDisplay(userId)
    }
    return undefined
  }

  /**
   * The read for a server without `POST /v1/rooms/previews`: up to three
   * timeline pages scanned for the newest previewable message, plus the
   * room's member list for the sender's name, a few rooms at a time.
   */
  function pumpPerRoomPreviews(): void {
    while (
      !previewsHeld() &&
      perRoomActive < PREVIEW_PER_ROOM_CONCURRENCY &&
      perRoomQueue.length > 0
    ) {
      const request = perRoomQueue.shift()!
      perRoomActive += 1
      void fetchPreviewPerRoom(request).finally(() => {
        perRoomActive -= 1
        pumpPerRoomPreviews()
      })
    }
  }

  async function fetchPreviewPerRoom(request: PreviewRequest): Promise<void> {
    if (!keepPreviewRequest(request)) {
      return
    }
    const { room } = request
    let event: EventDto | undefined
    let roster: MemberDto[]
    try {
      ;[event, roster] = await Promise.all([
        fetchLatestPreviewEvent(room),
        roomMembers(room),
      ])
    } catch {
      return
    }
    if (!keepPreviewRequest(request) || event === undefined) {
      return
    }
    const body = eventPreviewBody(event)
    if (body === undefined) {
      return
    }
    const sender = event.sender
    const member = roster.find((candidate) => candidate.user_id === sender)
    setPreview(roomKey(room), {
      eventId: request.eventId,
      senderDisplay:
        member === undefined ? userIdDisplay(sender) : memberDisplay(member),
      body,
    })
  }

  async function fetchLatestPreviewEvent(
    room: RoomDto,
  ): Promise<EventDto | undefined> {
    let cursor: string | undefined
    for (let page = 0; page < PREVIEW_MAX_PAGES; page += 1) {
      const { data } = await api.GET(
        '/v1/accounts/{account_id}/rooms/{room_id}/timeline',
        {
          params: {
            path: { account_id: room.account_id, room_id: room.room_id },
            query: { limit: PREVIEW_PAGE_LIMIT, cursor },
          },
        },
      )
      if (data === undefined) {
        return undefined
      }
      const event = data.data.events.find(isPreviewEvent)
      if (event !== undefined) {
        return event
      }
      cursor = data.data.next_cursor ?? undefined
      if (cursor === undefined) {
        return undefined
      }
    }
    return undefined
  }

  /** Called by noteTimelineEvent after the shared preview and activity filter. */
  function setLivePreview(room: RoomDto, event: EventDto): void {
    const body = eventPreviewBody(event)
    if (body === undefined) {
      return
    }
    const key = roomKey(room)
    const known = knownSenderDisplay(key, event.sender)
    setPreview(key, {
      eventId: event.event_id,
      senderDisplay: known ?? userIdDisplay(event.sender),
      body,
    })
    if (known !== undefined) {
      return
    }
    if (!previewsPerRoom) {
      // The batch read names the sender, and costs one small request for
      // however many rooms are waiting, where a member list is every member
      // of the room.
      enqueuePreview(room, event.event_id)
      return
    }
    const generation = sessionGeneration
    void roomMembers(room).then((roster) => {
      // Name only the preview this read was for: not one a newer message has
      // replaced since, nor any preview after a sign-out.
      if (
        generation !== sessionGeneration ||
        previewSlots.get(key)?.value?.eventId !== event.event_id
      ) {
        return
      }
      const member = roster.find(
        (candidate) => candidate.user_id === event.sender,
      )
      if (member === undefined) {
        return
      }
      setPreview(key, {
        eventId: event.event_id,
        senderDisplay: memberDisplay(member),
        body,
      })
    })
  }

  function hydratePreview(room: RoomDto): void {
    const eventId = room.last_event_id
    if (eventId === null || eventId === undefined || eventId === '') {
      return
    }
    enqueuePreview(room, eventId)
  }

  /** True while a room's first page has the link to itself (`holdPreviews`). */
  function previewsHeld(): boolean {
    return previewHolds.size > 0
  }

  /**
   * Hold preview reads until the returned release is called, or until
   * `previewHoldMaxMs` after this hold was taken, whichever is sooner. Holds
   * stack: reads resume when the last one ends.
   */
  function acquirePreviewHold(): () => void {
    const hold = setTimeout(() => endPreviewHold(hold), previewHoldMaxMs)
    previewHolds.add(hold)
    return () => endPreviewHold(hold)
  }

  function endPreviewHold(hold: ReturnType<typeof setTimeout>): void {
    if (!previewHolds.delete(hold)) {
      return
    }
    clearTimeout(hold)
    if (previewHolds.size === 0) {
      resumePreviews()
    }
  }

  function holdPreviews(): () => void {
    const release = acquirePreviewHold()
    // The page has its own hold now; the one taken at start on its behalf,
    // before it mounted, has done its job.
    if (startPreviewRelease !== null) {
      startPreviewRelease()
      startPreviewRelease = null
    }
    return release
  }

  function resumePreviews(): void {
    if (previewQueue.length > 0) {
      schedulePreviewFlush()
    }
    pumpPerRoomPreviews()
    pumpDmAvatars()
  }

  function clearPreviewQueues(): void {
    previewQueue.length = 0
    perRoomQueue.length = 0
    if (previewFlushTimer !== null) {
      clearTimeout(previewFlushTimer)
      previewFlushTimer = null
    }
    for (const timer of previewRetryTimers) {
      clearTimeout(timer)
    }
    previewRetryTimers.clear()
    senderNames.clear()
    previewsPerRoom = false
    unsupportedAnswers = 0
    // Here rather than below the pristine-store guard with the rest of the
    // session's rows: these keys belong to the queues just emptied.
    requestedPreviews.clear()
    // A launch into a room URL while signed out: the room page that hold was
    // taken for mounts only after sign-in, and takes a hold of its own then.
    if (startPreviewRelease !== null) {
      const release = startPreviewRelease
      startPreviewRelease = null
      release()
    }
  }

  /** The freshest row, so `noteActivity` can skip the common burst case. */
  let newestKey: string | null = null
  let newestTs = -Infinity

  function recomputeNewest(current: RoomDto[]): void {
    newestKey = null
    newestTs = -Infinity
    for (const room of current) {
      if (room.last_activity_ts > newestTs) {
        newestTs = room.last_activity_ts
        newestKey = roomKey(room)
      }
    }
  }

  /**
   * The server's list as of its cursor (ADR 0134), from responses only: never
   * a live patch or a local write. A delta is merged into this, not into
   * `rooms`, so a value the server never accepted cannot outlive the next
   * refresh. `null` until a read with a cursor lands or a persisted copy is
   * restored; cleared by `resetSession`.
   */
  let serverView: RoomListServerView | null = null
  /** The restore of the persisted server view, once per session generation. */
  let serverViewRestore: {
    generation: number
    attempt: number
    done: Promise<void>
  } | null = null
  let serverViewRestoreAttempts = 0

  /**
   * Restore the persisted server view so this session's first refresh can be
   * a delta. Awaited by every refresh until a view is held; a restore that
   * found a view is read once per generation, and the rest get the settled
   * promise back.
   */
  function restoreServerView(): Promise<void> {
    if (serverViewRestore?.generation === sessionGeneration) {
      return serverViewRestore.done
    }
    const generation = sessionGeneration
    serverViewRestoreAttempts += 1
    const attempt = serverViewRestoreAttempts
    const done = (async () => {
      let restored: RoomListServerView | undefined
      try {
        restored = await cache?.readServerView()
      } catch {
        // Best-effort, like every cache read: a failure is a full read.
        restored = undefined
      }
      if (restored === undefined) {
        // Nothing to restore: signed out, the cache off, a cold disk, or a
        // failed read. Forget the attempt, so a later refresh looks again,
        // since a record may be readable by then. It stops looking once a
        // refresh holds a view of its own.
        if (serverViewRestore?.attempt === attempt) {
          serverViewRestore = null
        }
        return
      }
      // A refresh that already landed holds a newer view than the disk.
      if (generation === sessionGeneration && serverView === null) {
        serverView = restored
      }
    })()
    serverViewRestore = { generation, attempt, done }
    return done
  }

  /**
   * Wait for the restore, but no longer than the deadline: past it, the
   * request goes out as a full read. A restore that lands later is still
   * taken, unless a refresh already holds a newer view.
   */
  async function settleServerViewRestore(): Promise<void> {
    if (serverView !== null) {
      return
    }
    let timer: ReturnType<typeof setTimeout> | undefined
    const deadline = new Promise<void>((resolve) => {
      timer = setTimeout(resolve, serverViewRestoreDeadlineMs)
    })
    try {
      await Promise.race([restoreServerView(), deadline])
    } finally {
      clearTimeout(timer)
    }
  }

  function forgetServerView(): void {
    serverView = null
    cache?.forgetServerView()
  }

  type ServerListRead =
    | { ok: true; rooms: readonly RoomDto[]; delta: boolean; changed: number }
    | { ok: false; error: unknown }

  /**
   * Read the server's whole list: a delta merged into the held server view
   * when there is one, else a full read (ADR 0134). `null` when the session
   * ended while it was out.
   *
   * At most one full read follows a failed delta: both fallbacks drop the
   * view first, so the retry carries no cursor.
   */
  async function readServerList(
    generation: number,
    recovery?: Recovery,
  ): Promise<ServerListRead | null> {
    await settleServerViewRestore()
    if (generation !== sessionGeneration) {
      return null
    }
    const base = serverView
    const {
      data,
      error: apiError,
      response,
    } = await recoveryRead(recovery, 'rooms', () =>
      api.GET('/v1/rooms', {
        signal: recovery?.signal,
        params: { query: base === null ? {} : { since: base.cursor } },
      }),
    )
    if (generation !== sessionGeneration || recovery?.signal.aborted) {
      return null
    }
    // `data === undefined` is not redundant with the error check. A non-2xx
    // response whose body openapi-fetch cannot parse — an empty one, or a
    // proxy's error page — yields **neither** envelope: `{ data: undefined,
    // error: undefined }`. Testing only `apiError` then falls through to
    // `data.data` and throws `undefined is not an object`, which is what a
    // phone sees when the API is unreachable behind a dev proxy: the raw
    // TypeError lands in the error banner in place of a usable message.
    // `apiErrorMessage(undefined)` is already the right words for it.
    if (apiError !== undefined || data === undefined) {
      if (base !== null && response.status === 400) {
        // The server will not take this cursor: its format changed, or the
        // record is bad. A 5xx or a timeout keeps it, since retrying the same
        // `since` skips nothing; a 400 would repeat for good.
        forgetServerView()
        return readServerList(generation, recovery)
      }
      return { ok: false, error: apiError }
    }
    if (typeof data.cursor !== 'string' || data.cursor === '') {
      // A server older than ADR 0134: always the whole list, and no cursor.
      if (base !== null) {
        forgetServerView()
      }
      return { ok: true, rooms: data.data, delta: false, changed: 0 }
    }
    if (data.full !== false || base === null) {
      serverView = { cursor: data.cursor, rooms: data.data }
      cache?.writeServerView(serverView)
      return { ok: true, rooms: data.data, delta: false, changed: 0 }
    }
    const removed = data.removed ?? []
    const merged = mergeRoomListDelta(base.rooms, data.data, removed)
    if (merged.rooms.length !== data.total) {
      // A room left the list in a way the delta cannot name: purged, or
      // deleted with its account. Only a full read can say which.
      forgetServerView()
      return readServerList(generation, recovery)
    }
    serverView = { cursor: data.cursor, rooms: merged.rooms }
    // A delta that only repeats rows already held leaves the disk alone, so
    // most resumes write nothing. The record keeps its older cursor, which is
    // still a valid one: the next delta from it is merely a little longer.
    // That holds only while a record exists: after the cache was off or
    // cleared, the first delta writes one even if it changed nothing.
    cache?.writeServerView(serverView, { unlessSaved: !merged.changed })
    return {
      ok: true,
      rooms: merged.rooms,
      delta: true,
      changed: data.data.length + removed.length,
    }
  }

  async function doRefresh(recovery?: Recovery): Promise<void> {
    perfMark('rooms:refresh:start')
    // The auth session this request belongs to. Anything that comes back after
    // it has ended belongs to a reader who is no longer here (WCR-03's
    // request-generation guard, applied to identity rather than to ordering).
    const generation = sessionGeneration
    // Anything patched after this point is newer than whatever comes back.
    const metadataSeqAtStart = metadataPatchSeq
    let read: ServerListRead | null = null
    try {
      read = await readServerList(generation, recovery)
      if (read === null) {
        return
      }
      if (!read.ok) {
        error.value = apiErrorMessage(read.error)
        return
      }
      // Copies, so the server view never sees a live patch: the newest row's
      // activity is patched in place (`noteActivityRoom`).
      const listed = read.rooms.map((room) => ({ ...room }))
      const visibleRooms = withPendingDisplayNames(
        keepFresherMetadata(
          applyLocalRoomMetadata(
            listed.filter((room) => !locallyHiddenRooms.has(roomKey(room))),
          ),
          metadataSeqAtStart,
        ),
        metadataSeqAtStart,
      )
      // A pending value for a room this response lists is settled now: one
      // that predates the request is in the response, and a newer one was
      // applied above. One for a room it omits waits for a response that lists
      // the room. A merged delta lists every room, as a full read does: a room
      // it did not resend has not changed on the server since the cursor.
      settlePendingDisplayNames(listed)
      // Wholesale replacement, not a merge into the cached set: a room left or
      // forgotten on another client has to disappear (guardrail 5's
      // prune-on-reconcile), and a restored list is exactly the case where
      // merging would keep one alive forever.
      rooms.value = visibleRooms
      syncUnreadCounts(visibleRooms, metadataSeqAtStart)
      cacheRoomListTitles(visibleRooms)
      recomputeNewest(visibleRooms)
      error.value = null
      settled = true
      stale.value = false
      if (!confirmed.peek()) {
        confirmed.value = true
      }
      // This write carries every live patch so far, so a scheduled one is moot.
      cancelCacheWrite()
      cache?.write(withCurrentCounts(visibleRooms))
    } catch (cause) {
      if (generation === sessionGeneration && !recovery?.signal.aborted) {
        error.value = cause instanceof Error ? cause.message : String(cause)
      }
    } finally {
      // Guarded rather than returned early: a `return` here would swallow an
      // exception still propagating out of the `try` (`no-unsafe-finally`).
      // A discarded completion must not clear the *new* session's loading
      // state, which would show an empty list as though it had loaded.
      if (generation === sessionGeneration) {
        loading.value = false
        perfMark('rooms:refresh:end', {
          ok: error.value === null,
          rooms: rooms.value.length,
          // ADR 0134: whether this refresh was a merged delta, and how many
          // rows the delta carried (changed plus removed).
          delta: read?.ok === true && read.delta,
          changed: read?.ok === true ? read.changed : 0,
        })
        // The race this phase exists to win is decided the first time the
        // network answers, so the boot summary is emitted here — once per
        // document, on failure as well, since a refresh that failed over
        // restored rows is itself a result worth reading (ADR 0085 phase 2).
        if (!summarised) {
          summarised = true
          perfMarkBootRoomList()
        }
      }
    }
  }

  /** Whether a refresh has ever completed successfully in this session. */
  let settled = false
  /** Bumped by `resetSession`; see `doRefresh`'s generation check. */
  let sessionGeneration = 0

  function resetSession(): void {
    // Always bumped, even when there is nothing to clear: a sign-out during
    // the very first refresh leaves the store empty but still has a response
    // in flight, and that response must not be applied to the next reader.
    sessionGeneration += 1
    if (pendingDmStarts.peek().length > 0) {
      pendingDmStarts.value = []
    }
    if (confirmed.peek()) {
      confirmed.value = false
    }
    tagGenByKey.clear()
    tagsPatchedAt.clear()
    countsPatchedAt.clear()
    directPatchedAt.clear()
    pendingDisplayNames.clear()
    // The next reader's first refresh restores their own view, if any.
    serverView = null
    // Above the pristine-store guard: a leave can time out before the list
    // ever loaded, and its refreshes must not run under the next reader.
    for (const verbs of pendingMemberships.values()) {
      for (const { timer } of verbs.values()) {
        clearTimeout(timer)
      }
    }
    pendingMemberships.clear()
    publishPendingMemberships()
    // Above the pristine-store guard: a batch can be queued, or waiting out a
    // retry, before the first refresh lands.
    clearPreviewQueues()
    // A second guard: the timer also skips a write once the generation moves
    // or the rows are cleared, so the previous reader's rows never land under
    // the next one's key.
    cancelCacheWrite()
    // Above the pristine-store guard on purpose. A sign-out during the very
    // first refresh is exactly the shared-browser case: the store is empty,
    // but `titles` was populated from `ROOM_TITLE_CACHE_KEY` at construction
    // and the guard below would return before clearing it. For DMs these
    // titles are the correspondent's display name, so they must not outlive
    // the session in memory or on disk (#115). The size check keeps this
    // idempotent: `resetSession` runs inside an effect, and an unconditional
    // write of a fresh Map would keep dirtying the signal on a re-run.
    if (titles.value.size > 0) {
      titles.value = new Map()
    }
    // Also above the guard, for the same reason: `restoreDmAvatars` may have
    // painted the previous reader's correspondents before any refresh.
    cancelDmAvatarWrite()
    dmAvatarQueue.length = 0
    dmAvatarEntries.clear()
    dmAvatarReads.clear()
    requested.clear()
    for (const slot of dmAvatarSlots.values()) {
      if (slot.peek() !== null) {
        slot.value = null
      }
    }
    // A plain variable, not a signal: an unconditional write keeps this
    // idempotent. The next reader's first row restores their own avatars.
    dmAvatarRestoreStarted = false
    clearTitleCache(storage)
    if (
      rooms.value.length === 0 &&
      !settled &&
      !stale.value &&
      error.value === null &&
      loading.value
    ) {
      return
    }
    rooms.value = []
    syncUnreadCounts([], -1)
    recomputeNewest([])
    previewSlots.clear()
    // Must stay *below* `syncUnreadCounts`: that call walks `unreadSlots`
    // to zero each slot and decrement `unreadTotal`. Dropping the entries first
    // would skip the walk and strand the app-icon badge (ADR 0080) non-zero.
    unreadSlots.clear()
    members.clear()
    // The labels previews drew from those lists: the previous reader's names.
    resolvedMembers.clear()
    locallyHiddenRooms.clear()
    locallyCreatedRoomMetadata.clear()
    metadataPatchedAt.clear()
    settled = false
    stale.value = false
    error.value = null
    loading.value = true
  }
  /** Whether this document's one-shot boot summary has been emitted. */
  let summarised = false

  /**
   * Paint the cached room list, if there is one and the network has not
   * already answered.
   *
   * Kicked off at construction rather than from a component, so the read is
   * already in flight before anything mounts — it is racing a ~1.3 s
   * server-side wait (ADR 0085's measurement) with a ~1 ms IndexedDB read, and
   * the only way to lose that race is to start late.
   */
  async function hydrate(): Promise<void> {
    // Same rule as `doRefresh`: rows belong to the session that asked for
    // them. A sign-out landing mid-read leaves exactly the pristine state
    // the guard below treats as safe to write into, so without this the
    // previous reader's cached rows would repaint the just-cleared list.
    const generation = sessionGeneration
    perfMark('rooms:cache:read:start')
    const cached = await cache?.read()
    perfMark('rooms:cache:read:end', {
      hit: cached !== undefined,
      rooms: cached?.length ?? 0,
    })
    if (cached === undefined || cached.length === 0) {
      return
    }
    // The network won the race, a mutation already populated the list, or the
    // session these rows belong to has ended. Cached rows are strictly older
    // than any of those, so they must not land on top.
    if (generation !== sessionGeneration || settled || rooms.value.length > 0) {
      return
    }
    // Any pending live name or count is newer than a row cached by an earlier
    // session.
    const visible = withPendingDisplayNames(
      cached.filter((room) => !locallyHiddenRooms.has(roomKey(room))),
      -1,
    )
    rooms.value = visible
    syncUnreadCounts(visible, -1)
    recomputeNewest(visible)
    // DM peer avatars are not read here: rendered rows ask for their own
    // (`hydrateDmAvatar`), and `restoreDmAvatars` paints the cached ones.
    // Titles need nothing: the cached rows carry `display_name`, and
    // `axon.room_titles.v1` covers rows cached before it.
    stale.value = true
    loading.value = false
    perfMark('rooms:hydrate', { rooms: visible.length })
  }

  void hydrate()
  // Beside the row restore, so a cached peer avatar paints with its row.
  void restoreDmAvatars()
  // Alongside the paint, not after it: the first refresh waits on this to
  // send its cursor, and both are IndexedDB reads.
  void restoreServerView()

  /** In-flight refresh, shared: concurrent callers (mount + a burst of
   *  unknown-room frames) coalesce onto one request. */
  let refreshing: Promise<void> | null = null

  function refresh(recovery?: Recovery): Promise<void> {
    // A response requested before the gap cannot cover it. Serialize the
    // follow-up so two deltas never race to advance the same cursor.
    if (recovery && refreshing) {
      const generation = sessionGeneration
      return refreshing.then(() => {
        if (generation !== sessionGeneration || recovery.signal.aborted) return
        return refresh(recovery)
      })
    }
    refreshing ??= doRefresh(recovery).finally(() => {
      refreshing = null
    })
    return refreshing
  }

  function refreshAfterChange(): Promise<void> {
    if (refreshing === null) return refresh()
    const generation = sessionGeneration
    // `doRefresh` reports its own failures, so the follow-up runs either way.
    const after = () =>
      generation === sessionGeneration ? refresh() : undefined
    return refreshing.then(after, after)
  }

  function ensureLoaded(): Promise<void> {
    return settled ? Promise.resolve() : refresh()
  }

  async function membershipMutation(
    verb: 'leave' | 'forget',
    accountId: string,
    roomId: string,
    call: () => Promise<{ error?: unknown; response: Response }>,
  ): Promise<RoomMembershipResult> {
    const key = roomKey({ account_id: accountId, room_id: roomId })
    const pending: RoomMembershipResult = {
      ok: false,
      pending: true,
      message:
        verb === 'leave' ? LEAVE_PENDING_MESSAGE : FORGET_PENDING_MESSAGE,
    }
    // Sending it again straight away would only double the homeserver's
    // work: on prod the retry of a slow leave cost Synapse more than the
    // first attempt. Past the first step, a retry is the user's call.
    const held = pendingMemberships.get(key)?.get(verb)
    if (held !== undefined && !held.retryable) {
      return pending
    }
    try {
      const { error: apiError, response } = await call()
      // A 504 is axon, or a proxy in front of it, giving up on waiting. The
      // homeserver has not refused, so this is not a failure.
      if (apiError !== undefined && response.status === 504) {
        awaitPendingMembership(verb, key)
        return pending
      }
      if (apiError !== undefined) {
        return { ok: false, message: apiErrorMessage(apiError) }
      }
      // An answer settles whatever an earlier timeout left pending.
      endPendingMembership(key, 'leave')
      endPendingMembership(key, 'forget')
      const hiddenKey = hideRoomLocally(accountId, roomId)
      try {
        await refresh()
      } finally {
        locallyHiddenRooms.delete(hiddenKey)
      }
      return { ok: true }
    } catch (cause) {
      const message = cause instanceof Error ? cause.message : String(cause)
      return { ok: false, message }
    }
  }

  /**
   * Hold a leave or forget axon timed out on as pending, and let the room
   * list settle it (ADR 0121 step 4).
   *
   * A leave refreshes the list at each step and ends as soon as the room is
   * gone from it (ADR 0037 drops left rooms). A forget changes nothing the
   * list shows, so it only holds the window. Either way the entry ends with
   * the last step: a leave still listed by then may have failed, and sending
   * it again is the user's call.
   */
  function awaitPendingMembership(verb: 'leave' | 'forget', key: string): void {
    endPendingMembership(key, verb)
    const step = (index: number) => {
      const delay = PENDING_MEMBERSHIP_REFRESH_DELAYS_MS[index]
      if (delay === undefined) {
        endPendingMembership(key, verb)
        return
      }
      const timer = setTimeout(() => {
        if (verb === 'forget') {
          step(index + 1)
          return
        }
        void refresh().then(() => {
          // Ended while the refresh was out: by `resetSession`, or by an
          // answer to a later leave or forget of the room.
          if (pendingMemberships.get(key)?.get(verb)?.timer !== timer) {
            return
          }
          if (rooms.value.some((room) => roomKey(room) === key)) {
            step(index + 1)
          } else {
            endPendingMembership(key, verb)
          }
        })
      }, delay)
      const verbs = pendingMemberships.get(key) ?? new Map()
      verbs.set(verb, { timer, retryable: index > 0 })
      pendingMemberships.set(key, verbs)
      publishPendingMemberships()
    }
    step(0)
  }

  function endPendingMembership(key: string, verb: 'leave' | 'forget'): void {
    const verbs = pendingMemberships.get(key)
    const entry = verbs?.get(verb)
    if (verbs === undefined || entry === undefined) {
      return
    }
    clearTimeout(entry.timer)
    verbs.delete(verb)
    if (verbs.size === 0) {
      pendingMemberships.delete(key)
    }
    publishPendingMemberships()
  }

  function pendingMembership(
    accountId: string,
    roomId: string,
  ): 'leave' | 'forget' | null {
    return (
      pendingVerbs.value.get(
        roomKey({ account_id: accountId, room_id: roomId }),
      ) ?? null
    )
  }

  function leaveRoom(
    accountId: string,
    roomId: string,
  ): Promise<RoomMembershipResult> {
    return membershipMutation('leave', accountId, roomId, () =>
      api.POST('/v1/accounts/{account_id}/rooms/{room_id}/leave', {
        params: { path: { account_id: accountId, room_id: roomId } },
      }),
    )
  }

  function forgetRoom(
    accountId: string,
    roomId: string,
  ): Promise<RoomMembershipResult> {
    return membershipMutation('forget', accountId, roomId, () =>
      api.POST('/v1/accounts/{account_id}/rooms/{room_id}/forget', {
        params: { path: { account_id: accountId, room_id: roomId } },
      }),
    )
  }

  /**
   * An M19d room-settings write. Shaped like `membershipMutation` but without
   * its `hideRoomLocally` step (that only makes sense for leave/forget) and
   * without awaiting a refresh: the resulting `m.room.*` state event comes
   * back over the live socket and `noteTimelineEvent` patches the row, so
   * blocking the Save button on a whole room-list fetch would be pure latency.
   * Callers issuing several field writes fire one background `refresh()` once
   * they have all settled, as the socket-down fallback.
   */
  async function settingsMutation(
    call: () => Promise<{ error?: unknown }>,
  ): Promise<RoomSettingsResult> {
    // Deliberately does not touch the shared `error` signal, unlike the
    // room-entry mutations beside it. That signal drives the
    // app-wide banner in `RoomList`, and a room-settings save is reported
    // inline by the form that issued it — so writing there would duplicate
    // the message, and *clearing* there would erase somebody else's: a topic
    // PUT succeeding would wipe the banner for the name PUT that just failed
    // in the same save, or for an unrelated failure like a broken
    // `/v1/rooms` fetch. The result is returned instead; the caller owns it.
    try {
      const { error: apiError } = await call()
      if (apiError !== undefined) {
        return {
          ok: false,
          message: apiErrorMessage(apiError),
          code: apiErrorCode(apiError),
        }
      }
      return { ok: true }
    } catch (cause) {
      const message = cause instanceof Error ? cause.message : String(cause)
      return { ok: false, message, code: null }
    }
  }

  function setRoomName(
    accountId: string,
    roomId: string,
    name: string,
  ): Promise<RoomSettingsResult> {
    return settingsMutation(() =>
      api.PUT('/v1/accounts/{account_id}/rooms/{room_id}/name', {
        params: { path: { account_id: accountId, room_id: roomId } },
        body: { name },
      }),
    )
  }

  function setRoomTopic(
    accountId: string,
    roomId: string,
    topic: string,
  ): Promise<RoomSettingsResult> {
    return settingsMutation(() =>
      api.PUT('/v1/accounts/{account_id}/rooms/{room_id}/topic', {
        params: { path: { account_id: accountId, room_id: roomId } },
        body: { topic },
      }),
    )
  }

  function setRoomAvatar(
    accountId: string,
    roomId: string,
    uploadId: string,
  ): Promise<RoomSettingsResult> {
    return settingsMutation(() =>
      api.PUT('/v1/accounts/{account_id}/rooms/{room_id}/avatar', {
        params: { path: { account_id: accountId, room_id: roomId } },
        body: { upload_id: uploadId },
      }),
    )
  }

  function removeRoomAvatar(
    accountId: string,
    roomId: string,
  ): Promise<RoomSettingsResult> {
    return settingsMutation(() =>
      api.DELETE('/v1/accounts/{account_id}/rooms/{room_id}/avatar', {
        params: { path: { account_id: accountId, room_id: roomId } },
      }),
    )
  }

  async function setDirect(
    accountId: string,
    roomId: string,
    direct: boolean,
  ): Promise<RoomDirectResult> {
    const params = { path: { account_id: accountId, room_id: roomId } }
    const generation = sessionGeneration
    let failure: { status: number; error: unknown } | null = null
    try {
      const { error: apiError, response } = direct
        ? await api.PUT('/v1/accounts/{account_id}/rooms/{room_id}/direct', {
            params,
          })
        : await api.DELETE('/v1/accounts/{account_id}/rooms/{room_id}/direct', {
            params,
          })
      if (apiError !== undefined) {
        failure = { status: response.status, error: apiError }
      }
    } catch (cause) {
      return { ok: false, message: requestFailureMessage(cause) }
    }
    if (failure !== null) {
      if (isMissingRoute(failure.status, failure.error)) {
        return {
          ok: false,
          message: DIRECT_UNSUPPORTED_MESSAGE,
          unsupported: true,
        }
      }
      return {
        ok: false,
        message: `Could not change direct message: ${apiErrorMessage(failure.error)}`,
      }
    }
    if (generation === sessionGeneration) {
      noteDirect(accountId, roomId, direct)
    }
    return { ok: true }
  }

  /**
   * Set one row's `is_direct`, stamped as `applyAccountData` stamps an
   * `m.direct` frame, so a list read already in flight keeps it.
   */
  function noteDirect(accountId: string, roomId: string, direct: boolean) {
    metadataPatchSeq += 1
    directPatchedAt.set(accountId, metadataPatchSeq)
    const key = roomKey({ account_id: accountId, room_id: roomId })
    const current = rooms.value
    const index = current.findIndex((room) => roomKey(room) === key)
    if (index === -1 || (current[index].is_direct === true) === direct) {
      return
    }
    rooms.value = current.map((entry, i) =>
      i === index ? { ...entry, is_direct: direct } : entry,
    )
    scheduleCacheWrite()
  }

  async function roomEntryMutation(
    call: () => Promise<{
      data?: { data: { room_id: string } }
      error?: unknown
    }>,
    onSuccess?: (roomId: string) => void,
  ): Promise<RoomEntryResult> {
    try {
      const { data, error: apiError } = await call()
      if (apiError !== undefined || data === undefined) {
        const message =
          apiError === undefined
            ? 'room entry failed'
            : apiErrorMessage(apiError)
        error.value = message
        return {
          ok: false,
          message,
          code: apiError === undefined ? null : apiErrorCode(apiError),
        }
      }
      onSuccess?.(data.data.room_id)
      await refresh()
      error.value = null
      return { ok: true, roomId: data.data.room_id }
    } catch (cause) {
      const message = cause instanceof Error ? cause.message : String(cause)
      error.value = message
      return { ok: false, message, code: null }
    }
  }

  function joinRoom(
    accountId: string,
    roomIdOrAlias: string,
    serverNames: readonly string[] = [],
  ): Promise<RoomEntryResult> {
    return roomEntryMutation(() =>
      api.POST('/v1/accounts/{account_id}/rooms/join', {
        params: { path: { account_id: accountId } },
        body: {
          room_id_or_alias: roomIdOrAlias,
          server_names: [...serverNames],
        },
      }),
    )
  }

  function knockRoom(
    accountId: string,
    roomIdOrAlias: string,
    reason: string | null = null,
    serverNames: readonly string[] = [],
  ): Promise<RoomEntryResult> {
    return roomEntryMutation(() =>
      api.POST('/v1/accounts/{account_id}/rooms/knock', {
        params: { path: { account_id: accountId } },
        body: {
          room_id_or_alias: roomIdOrAlias,
          reason,
          server_names: [...serverNames],
        },
      }),
    )
  }

  function createRoom(
    accountId: string,
    request: CreateRoomRequest,
  ): Promise<RoomEntryResult> {
    return roomEntryMutation(
      () =>
        api.POST('/v1/accounts/{account_id}/rooms', {
          params: { path: { account_id: accountId } },
          body: request,
        }),
      (roomId) => {
        if (request.is_direct === true) {
          return
        }
        const name = emptyToNull(request.name)
        const topic = emptyToNull(request.topic)
        if (name === null && topic === null) {
          return
        }
        locallyCreatedRoomMetadata.set(
          roomKey({ account_id: accountId, room_id: roomId }),
          { name, topic },
        )
      },
    )
  }

  function isStartingDm(accountId: string, userId: string): boolean {
    return pendingDmStarts.value.some(
      (request) => request.accountId === accountId && request.userId === userId,
    )
  }

  async function createDm(
    accountId: string,
    userId: string,
    encrypted?: boolean,
    options?: { allowUnknownEncryption: boolean },
  ): Promise<RoomEntryResult> {
    if (isStartingDm(accountId, userId)) {
      return {
        ok: false,
        message: 'A DM with this user is already starting.',
        code: null,
      }
    }

    const generation = sessionGeneration
    const request = { accountId, userId }
    pendingDmStarts.value = [...pendingDmStarts.peek(), request]
    try {
      const existing = await lookupDm(accountId, userId, encrypted, generation)
      if (generation !== sessionGeneration) {
        return {
          ok: false,
          message: 'The session changed. Try again.',
          code: null,
        }
      }
      if (existing?.ok) {
        error.value = null
        return existing
      }
      if (existing && !options?.allowUnknownEncryption) {
        return existing
      }
      if (encrypted === false) {
        return await createRoom(accountId, {
          invite: [userId],
          is_direct: true,
          public: false,
          preset: 'trusted_private_chat',
          encrypted: false,
        })
      }
      return await roomEntryMutation(() =>
        api.POST('/v1/accounts/{account_id}/rooms/dm', {
          params: { path: { account_id: accountId } },
          body: { user_id: userId },
        }),
      )
    } finally {
      if (generation === sessionGeneration) {
        pendingDmStarts.value = pendingDmStarts
          .peek()
          .filter((pending) => pending !== request)
      }
    }
  }

  async function lookupDm(
    accountId: string,
    userId: string,
    encrypted: boolean | undefined,
    generation: number,
  ): Promise<RoomEntryResult | null> {
    if (loading.value) {
      await refresh()
    }
    // `is_direct` is not the whole set. An existing DM that never landed in
    // `m.direct` is still unnamed, and creating another one duplicates it.
    // Named rooms stay out: a title means this is not that unnamed DM.
    // A pack room shared with one person is not a DM with them either.
    const candidates = listedRooms.value.filter(
      (room) =>
        room.account_id === accountId &&
        (isLikelyDm(room) || needsDerivedTitle(room)),
    )
    const matches = await Promise.all(
      candidates.map(async (room) => {
        const members = await roomMembers(room)
        if (
          generation !== sessionGeneration ||
          !isOneToOneDmRoster(room.account_user_id ?? null, userId, members)
        ) {
          return null
        }
        return {
          roomId: room.room_id,
          encryption: await readDmEncryption(accountId, room.room_id),
        }
      }),
    )
    const preferred = encrypted === false ? 'unencrypted' : 'encrypted'
    const matching = matches.find((room) => room?.encryption === preferred)
    // Shortcuts offer no encryption choice and can open any existing DM.
    const existing =
      matching ??
      (encrypted === undefined ? matches.find((room) => room !== null) : null)
    if (existing) {
      return { ok: true, roomId: existing.roomId }
    }
    const unknown = matches.find(
      (room) =>
        room?.encryption === 'unknown' || room?.encryption === 'checking',
    )
    if (unknown) {
      return {
        ok: false,
        code: 'dm_encryption_unknown',
        message:
          unknown.encryption === 'checking'
            ? 'Axon is still checking the existing DM’s encryption.'
            : 'Axon couldn’t confirm the existing DM’s encryption.',
        existingRoomId: unknown.roomId,
      }
    }
    return null
  }

  async function readDmEncryption(
    accountId: string,
    roomId: string,
  ): Promise<DmEncryption> {
    try {
      const { data } = await api.GET(
        '/v1/accounts/{account_id}/rooms/{room_id}/metadata',
        { params: { path: { account_id: accountId, room_id: roomId } } },
      )
      const encryption = data?.data.encryption
      if (typeof encryption?.content?.algorithm === 'string') {
        return 'encrypted'
      }
      // A missing state tuple queues a background check and stays unknown
      // until the homeserver confirms the absence.
      if (
        encryption?.status === 'unknown' &&
        typeof encryption.absence_confirmed_at === 'number'
      ) {
        return 'unencrypted'
      }
      if (encryption?.status === 'unknown') {
        const state = encryption.absence_check?.state
        if (state === 'queued' || state === 'running') {
          return 'checking'
        }
      }
    } catch {
      // A failed read does not establish whether it is safe to reuse the DM.
    }
    return 'unknown'
  }

  function hideRoomLocally(accountId: string, roomId: string): string {
    const key = roomKey({ account_id: accountId, room_id: roomId })
    locallyHiddenRooms.add(key)
    const next = rooms.value.filter((room) => roomKey(room) !== key)
    if (next.length !== rooms.value.length) {
      rooms.value = next
      // Only this room's counts: the remaining rows still hold the counts of
      // the last list read, so a full sync would undo every clear since.
      setUnreadCounts(key, NO_UNREAD)
      recomputeNewest(next)
    }
    return key
  }

  function findRoomIndex(accountId: string, roomId: string): number {
    return rooms.value.findIndex(
      (room) => room.account_id === accountId && room.room_id === roomId,
    )
  }

  function noteActivityRoom(
    accountId: string,
    roomId: string,
    ts: number,
    eventId?: string,
  ): RoomDto | null {
    const key = roomKey({ account_id: accountId, room_id: roomId })
    const current = rooms.value
    const index = findRoomIndex(accountId, roomId)
    if (index === -1) {
      // A room we don't know: freshly joined (or the list predates it).
      // Re-read the list; the in-flight guard coalesces frame bursts.
      void refresh()
      return null
    }
    const room = current[index]
    // `<`, not `<=`: an event whose origin_ts ties the recorded activity (a
    // same-millisecond burst, or a frame racing a refresh that already
    // recorded its ts) must still update the preview/last_event_id.
    if (ts < room.last_activity_ts) {
      return null
    }
    if (key === newestKey) {
      // Already the freshest row: the sort order cannot change, so mutate in
      // place without a signal write — a burst in the active room must not
      // re-render and re-sort the whole list per message (the room-list-perf
      // rule). The row's relative-time label catches up on the next render.
      room.last_activity_ts = ts
      if (eventId !== undefined) {
        room.last_event_id = eventId
      }
      newestTs = ts
      return room
    }
    const nextRoom =
      eventId === undefined
        ? { ...room, last_activity_ts: ts }
        : { ...room, last_activity_ts: ts, last_event_id: eventId }
    rooms.value = current.map((r, i) => (i === index ? nextRoom : r))
    if (ts > newestTs) {
      newestTs = ts
      newestKey = key
    }
    return nextRoom
  }

  function noteActivity(accountId: string, roomId: string, ts: number): void {
    noteActivityRoom(accountId, roomId, ts)
  }

  /**
   * Patch one room's `name`/`topic`/`avatar_url` from a live `m.room.*` state
   * event, so a rename lands in the room list and the room header without
   * waiting for the next full refresh. Without this the change is invisible
   * until the socket reconnects — including a rename this client just made.
   *
   * A signal write, not the in-place mutation `noteActivityRoom` uses for the
   * newest row: these events are rare, and the row genuinely has to re-render.
   */
  function applyRoomMetadata(index: number, event: EventDto): void {
    const patch = roomMetadataPatch(event)
    if (patch === null) {
      return
    }
    patchRoomField(index, patch.field, patch.value)
  }

  /**
   * Write one live value into the row at `index`, stamped so a refresh that
   * was already in flight keeps it (`keepFresherMetadata`), and schedule the
   * room-list cache to persist it. Returns the patched row, or `null` when the
   * value was already there.
   *
   * The stamp is recorded even then. A value the row already shows can still
   * be newer than a response in flight: a restored row reads `Alice`, the
   * response read `Bob` before a rename back, and the frame says `Alice`.
   * Skipping the stamp would let that response put `Bob` back.
   */
  function patchRoomField(
    index: number,
    field: LiveRoomField,
    value: string | null,
  ): RoomDto | null {
    const current = rooms.value
    const room = current[index]
    metadataPatchSeq += 1
    const key = roomKey(room)
    metadataPatchedAt.set(key, {
      ...metadataPatchedAt.get(key),
      [field]: metadataPatchSeq,
    })
    if (room[field] === value) {
      return null
    }
    const patched = { ...room, [field]: value }
    rooms.value = current.map((entry, i) => (i === index ? patched : entry))
    scheduleCacheWrite()
    return patched
  }

  /**
   * `rows` with each pending live display name that arrived after `seqAtStart`
   * filled in. Pass the sequence the response's request started at, or `-1`
   * for rows that predate this session.
   */
  function withPendingDisplayNames(
    rows: RoomDto[],
    seqAtStart: number,
  ): RoomDto[] {
    if (pendingDisplayNames.size === 0) {
      return rows
    }
    let changed = false
    const next = rows.map((room) => {
      const pending = pendingDisplayNames.get(roomKey(room))
      if (
        pending === undefined ||
        pending.seq <= seqAtStart ||
        room.display_name === pending.value
      ) {
        return room
      }
      changed = true
      return { ...room, display_name: pending.value }
    })
    return changed ? next : rows
  }

  /** Drop the pending display names of the rooms a response listed. */
  function settlePendingDisplayNames(listed: readonly RoomDto[]): void {
    if (pendingDisplayNames.size === 0) {
      return
    }
    for (const room of listed) {
      pendingDisplayNames.delete(roomKey(room))
    }
  }

  /**
   * Persist live patches to the room-list cache, coalesced. Without this a
   * rename seen live is lost on an offline restart: the restored row's old
   * `display_name` outranks the newer title cache. Likewise a badge cleared
   * since the last list read would be back.
   */
  function scheduleCacheWrite(): void {
    if (cache === null || cacheWriteTimer !== null) {
      return
    }
    const generation = sessionGeneration
    cacheWriteTimer = setTimeout(() => {
      cacheWriteTimer = null
      if (generation !== sessionGeneration || rooms.value.length === 0) {
        return
      }
      cache.write(withCurrentCounts(rooms.value))
    }, cacheWriteDelayMs)
  }

  function cancelCacheWrite(): void {
    if (cacheWriteTimer !== null) {
      clearTimeout(cacheWriteTimer)
      cacheWriteTimer = null
    }
  }

  /**
   * Write a scheduled cache update now rather than when its timer fires, so a
   * tab closed inside the coalescing window still persists the live patches.
   * The write is skipped when nothing is scheduled; the rows are the current
   * session's, since `resetSession` cancels the timer.
   */
  function flushCacheWrite(): void {
    if (dmAvatarWriteTimer !== null) {
      cancelDmAvatarWrite()
      writeDmAvatars()
    }
    if (cacheWriteTimer === null) {
      return
    }
    cancelCacheWrite()
    if (rooms.value.length > 0) {
      cache?.write(withCurrentCounts(rooms.value))
    }
  }

  /**
   * A room whose list row is not loaded is held in `pendingDisplayNames`
   * rather than refreshed for, unlike `noteUnreadCounts`: the first fill after
   * a server upgrade sends one of these per room (ADR 0118), so a re-read per
   * frame would fetch the whole list thousands of times. The held value is
   * applied by whatever refresh next lists the room: the first load, a
   * reconnect, or the refresh a timeline event for an unknown room starts
   * (`noteTimelineEvent`), which is how a newly joined room arrives. Until
   * then the room is not on screen, so nothing shows the missing name.
   */
  function noteDisplayName(
    accountId: string,
    roomId: string,
    displayName: string,
  ): void {
    const index = findRoomIndex(accountId, roomId)
    if (index === -1) {
      metadataPatchSeq += 1
      pendingDisplayNames.set(
        roomKey({ account_id: accountId, room_id: roomId }),
        {
          value: displayName,
          seq: metadataPatchSeq,
        },
      )
      return
    }
    const patched = patchRoomField(index, 'display_name', displayName)
    if (patched !== null) {
      cacheRoomListTitles([patched])
    }
  }

  function noteTimelineEvent(event: EventDto): void {
    if (!isPreviewEvent(event)) {
      // Membership changes, redactions, state events, reactions, etc. must
      // not bump last_activity_ts/last_event_id — only real message content
      // counts as "recent activity" (mirrors the server-side filter in
      // `list_rooms`, #119). A room we don't know about yet still
      // needs discovering even from a non-content event (e.g. the join that
      // first tells us about a freshly joined, message-less room), so that
      // path runs regardless of event type.
      const index = findRoomIndex(event.account_id, event.room_id)
      if (index === -1) {
        void refresh()
        return
      }
      applyRoomMetadata(index, event)
      noteDmMemberEvent(rooms.value[index], event)
      return
    }
    const room = noteActivityRoom(
      event.account_id,
      event.room_id,
      event.origin_ts,
      event.event_id,
    )
    if (room !== null) {
      setLivePreview(room, event)
    }
  }

  function noteUnreadCounts(
    accountId: string,
    roomId: string,
    notificationCount: number,
    highlightCount: number,
    messageCount = 0,
  ): void {
    const key = roomKey({ account_id: accountId, room_id: roomId })
    const known = rooms.value.find(
      (room) => room.account_id === accountId && room.room_id === roomId,
    )
    if (known !== undefined && isPackRoom(known)) {
      return
    }
    metadataPatchSeq += 1
    countsPatchedAt.set(key, metadataPatchSeq)
    const before = unreadSlot(key).peek()
    const hadUnread = before.notificationCount > 0 || before.messageCount > 0
    setUnreadCounts(key, {
      notificationCount: countFromRoom(notificationCount),
      highlightCount: countFromRoom(highlightCount),
      messageCount: countFromRoom(messageCount),
    })
    // Only a clear is worth writing the whole list for. A rise comes with
    // every message in a busy room, and the next list read stores it.
    const after = unreadSlot(key).peek()
    if (
      hadUnread &&
      after.notificationCount === 0 &&
      after.messageCount === 0
    ) {
      scheduleCacheWrite()
    }
    // After the stamp: the read this starts is newer than the count above, so
    // its response must win.
    if (known === undefined) {
      void refresh()
    }
  }

  function clearUnreadCounts(
    cleared: readonly RoomDto[],
  ): (failed: readonly RoomDto[]) => void {
    const before = new Map<
      string,
      { counts: RoomUnreadCounts; stamp: number | undefined }
    >()
    batch(() => {
      for (const room of cleared) {
        const key = roomKey(room)
        const counts = unreadSlot(key).peek()
        noteUnreadCounts(room.account_id, room.room_id, 0, 0)
        before.set(key, { counts, stamp: countsPatchedAt.get(key) })
      }
    })
    return (failed) =>
      batch(() => {
        for (const room of failed) {
          const key = roomKey(room)
          const entry = before.get(key)
          // A later stamp is a live count, and a later read has replaced the
          // zero with its own. `resetSession` drops the stamps, so nothing
          // comes back into the next session.
          if (
            entry?.stamp === undefined ||
            countsPatchedAt.get(key) !== entry.stamp ||
            countsReadAt >= entry.stamp
          ) {
            continue
          }
          noteUnreadCounts(
            room.account_id,
            room.room_id,
            entry.counts.notificationCount,
            entry.counts.highlightCount,
            entry.counts.messageCount,
          )
          // The cache took the zero (`noteUnreadCounts` writes only clears).
          scheduleCacheWrite()
        }
      })
  }

  function peekRooms(): readonly RoomDto[] {
    return rooms.value
  }

  function assignRoomTags(key: string, tags: RoomTag[]): number {
    const current = rooms.value
    const index = current.findIndex((room) => roomKey(room) === key)
    if (index === -1) {
      return 0
    }
    metadataPatchSeq += 1
    const generation = metadataPatchSeq
    tagGenByKey.set(key, generation)
    tagsPatchedAt.set(key, generation)
    rooms.value = current.map((entry, i) =>
      i === index ? { ...entry, tags } : entry,
    )
    return generation
  }

  function restoreRoomTags(
    key: string,
    generation: number,
    tags: RoomTag[] | undefined,
  ): boolean {
    if (tagGenByKey.get(key) !== generation) {
      return false
    }
    metadataPatchSeq += 1
    tagsPatchedAt.set(key, metadataPatchSeq)
    const current = rooms.value
    const index = current.findIndex((room) => roomKey(room) === key)
    if (index === -1) {
      return true
    }
    rooms.value = current.map((entry, i) =>
      i === index ? { ...entry, tags: tags ?? [] } : entry,
    )
    return true
  }

  function applyAccountData(
    accountId: string,
    change: AccountDataChange,
  ): void {
    if (change.eventType === 'm.tag') {
      if (change.roomId === null) {
        return
      }
      assignRoomTags(
        roomKey({ account_id: accountId, room_id: change.roomId }),
        parseRoomTags(change.content),
      )
      return
    }
    if (change.eventType !== 'm.direct') {
      return
    }
    const ids = roomIdsInDirectMap(change.content)
    let changed = false
    const next = rooms.value.map((room) => {
      if (room.account_id !== accountId) {
        return room
      }
      const direct = ids.has(room.room_id)
      if ((room.is_direct === true) === direct) {
        return room
      }
      changed = true
      return { ...room, is_direct: direct }
    })
    if (!changed) {
      return
    }
    metadataPatchSeq += 1
    directPatchedAt.set(accountId, metadataPatchSeq)
    rooms.value = next
  }

  if (options.holdPreviewsAtStart === true) {
    startPreviewRelease = acquirePreviewHold()
  }

  return {
    rooms: computed(() => rooms.value),
    listedRooms,
    isHiddenRoom: (accountId, roomId) =>
      rooms.value.some(
        (room) =>
          isPackRoom(room) &&
          room.account_id === accountId &&
          room.room_id === roomId,
      ),
    unreadKeys: computed(() => unreadKeys.value),
    activityKeys: computed(() => activityKeys.value),
    unreadTotal: computed(() => unreadTotal.value),
    loading: computed(() => loading.value),
    stale: computed(() => stale.value),
    confirmed: computed(() => confirmed.value),
    error,
    titles: computed(() => titles.value),
    dmAvatar: (key: string) => dmAvatarSlot(key).value,
    hydrateDmAvatar,
    refresh,
    refreshAfterChange,
    ensureLoaded,
    resetSession,
    leaveRoom,
    forgetRoom,
    pendingMembership,
    setRoomName,
    setRoomTopic,
    setRoomAvatar,
    removeRoomAvatar,
    setDirect,
    joinRoom,
    knockRoom,
    createRoom,
    createDm,
    isStartingDm,
    preview: (key) => previewSlot(key).value,
    unreadCount: (key) => unreadSlot(key).value.notificationCount,
    unreadMessageCount: (key) => unreadSlot(key).value.messageCount,
    senderDisplay(accountId, roomId, userId) {
      return (
        knownSenderDisplay(
          roomKey({ account_id: accountId, room_id: roomId }),
          userId,
        ) ?? userIdDisplay(userId)
      )
    },
    hydratePreview,
    holdPreviews,
    noteActivity,
    noteTimelineEvent,
    noteUnreadCounts,
    clearUnreadCounts,
    noteDisplayName,
    flushCacheWrite,
    peekRooms,
    assignRoomTags,
    restoreRoomTags,
    applyAccountData,
  }
}

/** The counts of a room with nothing unread. */
const NO_UNREAD: RoomUnreadCounts = {
  notificationCount: 0,
  highlightCount: 0,
  messageCount: 0,
}

/**
 * `set` with `key` present or absent as `member` says, or `set` itself when
 * it already is, so a signal holding it is not written for nothing.
 */
function withMember(
  set: ReadonlySet<string>,
  key: string,
  member: boolean,
): ReadonlySet<string> {
  if (set.has(key) === member) {
    return set
  }
  const next = new Set(set)
  if (member) {
    next.add(key)
  } else {
    next.delete(key)
  }
  return next
}

/** A room-list count, or 0 when the field is missing or not a positive integer. */
export function countFromRoom(value: number | null | undefined): number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value > 0
    ? value
    : 0
}

function isOneToOneDmRoster(
  ownUserId: string | null,
  targetUserId: string,
  members: readonly MemberDto[],
): boolean {
  const active = members.filter(
    (member) => member.membership === 'join' || member.membership === 'invite',
  )
  if (!active.some((member) => member.user_id === targetUserId)) {
    return false
  }
  if (
    ownUserId !== null &&
    !active.some((member) => member.user_id === ownUserId)
  ) {
    return false
  }
  return active.every(
    (member) =>
      member.user_id === targetUserId ||
      ownUserId === null ||
      member.user_id === ownUserId,
  )
}

function loadTitleCache(storage: Storage): ReadonlyMap<string, string> {
  const raw = storage.getItem(ROOM_TITLE_CACHE_KEY)
  if (raw === null) {
    return new Map()
  }
  try {
    const parsed = JSON.parse(raw) as unknown
    if (
      parsed === null ||
      typeof parsed !== 'object' ||
      !Array.isArray((parsed as { titles?: unknown }).titles)
    ) {
      return new Map()
    }
    const entries = (parsed as { titles: unknown[] }).titles.flatMap(
      (entry): [string, string][] => {
        if (
          Array.isArray(entry) &&
          entry.length === 2 &&
          typeof entry[0] === 'string' &&
          typeof entry[1] === 'string' &&
          entry[1].trim() !== ''
        ) {
          return [[entry[0], entry[1].trim()]]
        }
        return []
      },
    )
    return new Map(entries)
  } catch {
    return new Map()
  }
}

function saveTitleCache(
  storage: Storage,
  titleCache: ReadonlyMap<string, string>,
): void {
  try {
    storage.setItem(
      ROOM_TITLE_CACHE_KEY,
      JSON.stringify({ version: 1, titles: [...titleCache] }),
    )
  } catch {
    // Quota or storage-denied: the cache is an optimization — losing a write
    // must not reject the background title resolution (WCR-02) or paint an
    // error banner over a successfully loaded room list.
  }
}

function clearTitleCache(storage: Storage): void {
  try {
    storage.removeItem(ROOM_TITLE_CACHE_KEY)
  } catch {
    // Storage-denied: same policy as `saveTitleCache` — a failure here must not
    // reject sign-out. The in-memory wipe still happens; only an already-broken
    // storage can leave the record behind.
  }
}

/**
 * The `RoomDto` fields a live frame can set ahead of a refresh: the three a
 * `m.room.*` state event carries (`roomMetadataPatch`), and the calculated
 * `display_name` from `room_display_name.changed` (ADR 0118).
 */
const ROOM_METADATA_FIELDS = [
  'name',
  'topic',
  'avatar_url',
  'display_name',
] as const

type LiveRoomField = (typeof ROOM_METADATA_FIELDS)[number]

/** One room-metadata field a live `m.room.*` state event sets. */
export type RoomMetadataPatch =
  | { field: 'name'; value: string | null }
  | { field: 'topic'; value: string | null }
  | { field: 'avatar_url'; value: string | null }

/**
 * The `RoomDto` field a live state event changes, or `null` if it changes none.
 *
 * Shapes verified against a live homeserver rather than assumed (M19-W6), since
 * `EventDto.content` is raw Matrix content passed straight through:
 *
 * - `m.room.name`   -> `{"name": "x"}`,  cleared as `{"name": ""}`
 * - `m.room.topic`  -> `{"topic": "x", "m.topic": {...}}`, cleared as `{"topic": ""}`
 * - `m.room.avatar` -> `{"url": "mxc://...", "info": {...}}`, cleared as `{"url": null}`
 *
 * `topic` is read rather than the richer `m.topic` block beside it: the spec
 * requires `topic` to duplicate that block's plain text, and `RoomDto.topic`
 * is plain text.
 *
 * A **state** event's content is the complete new state, so a missing key
 * means "unset", not "unchanged" — that is why an absent value maps to `null`
 * rather than being skipped, and it keeps this correct for other clients that
 * clear an avatar with `{}` instead of the `{"url": null}` Axon itself sends.
 * Content that is absent entirely (a redacted event) is the one genuinely
 * unknown case, and is skipped.
 */
export function roomMetadataPatch(event: EventDto): RoomMetadataPatch | null {
  // These three are *singleton* state: the room's name is the `m.room.name`
  // event with an empty state key, and only that one. A same-type event under
  // another state key is not canonical and must not rename or re-avatar the
  // room — anyone able to send state could otherwise spoof room metadata in
  // every client that trusted the type alone. The server's own projections
  // already require the empty state key; this matches them.
  if (event.state_key !== '') {
    return null
  }
  const content = event.content
  if (typeof content !== 'object' || content === null) {
    return null
  }
  const read = (key: string): string | null => {
    const value = (content as Record<string, unknown>)[key]
    return typeof value === 'string' && value !== '' ? value : null
  }
  switch (event.type) {
    case 'm.room.name':
      return { field: 'name', value: read('name') }
    case 'm.room.topic':
      return { field: 'topic', value: read('topic') }
    case 'm.room.avatar':
      return { field: 'avatar_url', value: read('url') }
    default:
      return null
  }
}

function blankRoomField(value: string | null | undefined): boolean {
  return value === null || value === undefined || value.trim() === ''
}

function emptyToNull(value: string | null | undefined): string | null {
  if (value === null || value === undefined) {
    return null
  }
  const trimmed = value.trim()
  return trimmed === '' ? null : trimmed
}

/**
 * A message the preview can actually show — and, per `noteTimelineEvent`,
 * the same gate for what counts as "recent activity" in the room list. A
 * redacted or bodiless row (a removed message, an image) is *skipped*, not
 * previewed as blank: `body` is null there, and `body?.trim() !== ''` would
 * wave it through as the newest message and leave the room with no preview
 * at all. Membership/state/redaction/reaction events fail the `type`
 * check and so never count as either a preview or activity. A new poll counts,
 * as in the server's list (`ROOM_PREVIEWS_SQL`); its votes and end do not.
 */
function isPreviewEvent(event: EventDto): boolean {
  return (
    (event.type === 'm.room.message' || isPollStart(event)) &&
    event.state_key == null &&
    !event.redacted &&
    typeof event.body === 'string' &&
    event.body.trim() !== ''
  )
}

function hasSpoiler(content: unknown): boolean {
  const fields = content as Record<string, unknown> | null | undefined
  return (
    fields?.format === 'org.matrix.custom.html' &&
    typeof fields.formatted_body === 'string' &&
    /data-mx-spoiler/i.test(fields.formatted_body)
  )
}

function eventPreviewBody(event: EventDto): string | undefined {
  const content = event.content as Record<string, unknown> | null | undefined
  const relation = event.relates_to as { rel_type?: unknown } | null
  const replacement =
    relation?.rel_type === 'm.replace'
      ? (content?.['m.new_content'] as Record<string, unknown> | undefined)
      : undefined
  const replacementBody =
    typeof replacement?.body === 'string' ? replacement.body : undefined
  const body = replacementBody ?? event.body
  if (typeof body !== 'string' || body.trim() === '') {
    return undefined
  }
  // A complete edit supplies both the body and its spoiler marker. An
  // incomplete edit uses the live fallback, which either marker may cover.
  const spoiler =
    hasSpoiler(replacement) ||
    (replacementBody === undefined && hasSpoiler(content))
  return spoiler ? '(spoiler)' : previewBody(body)
}

function previewBody(body: string | null | undefined): string | undefined {
  if (body === null || body === undefined) {
    return undefined
  }
  const text = markdownToPlainText(body)
  return text === '' ? undefined : text
}
