import { effect, signal, type Signal } from '@preact/signals'
import { PUSH_DISCLOSURES, type PushDisclosure } from '../push/registration'
import { DEFAULT_ZOOM, parseZoom } from '../zoom'
import { appLocalStorage } from '../app-base'

/**
 * Schema-versioned client settings over `localStorage` (ADR 0046, M-W3).
 *
 * One key holds one JSON envelope with an explicit `version`, so future
 * shapes migrate deliberately instead of half-parsing old data. Anything
 * unparseable — missing, corrupt, an unknown future version — resets to
 * defaults rather than wedging the app: settings are preferences, not data.
 * New fields are added with defaults (an old envelope missing them still
 * parses); the version number bumps only on incompatible reshapes.
 */
const STORAGE_KEY = 'axon.settings'
const NAME_FILTER_SAVE_DELAY_MS = 400

export type Theme = 'system' | 'light' | 'dark'

/** Room-list sort modes (ADR 0042). */
export type RoomSort = 'recent' | 'oldest' | 'az' | 'za'

/**
 * Room-list filter categories (ADR 0042). Name queries and favorite promotion
 * are stored separately from the category.
 */
export type RoomFilter = 'all' | 'dms' | 'groups' | 'unread'

/**
 * Timeline timestamp format. `12h` is the shipped default (kept from the
 * hardcoded format it replaces); `24h` restores what locale-aware rendering
 * used to give 24-hour-clock locales.
 */
export type TimeFormat = '12h' | '24h'

/**
 * How much of the state-event stream the timeline shows (ADR 0083).
 * `important` is membership and profile changes only — joins, leaves, invites,
 * kicks, display-name changes; `all` adds topic, power-level, ACL and the rest
 * of the room-configuration traffic.
 */
export type StateEventVisibility = 'hidden' | 'important' | 'all'

/**
 * Who may build a link preview for the composer (ADR 0132 § 4). A value
 * names what the user permits; a source the platform lacks is unavailable,
 * not an error, so a stored `device` behaves as `off` in a browser.
 * `homeserver-auto` asks the homeserver for every link the user adds, without
 * a tap, and never uses a device source; only the browser offers it.
 */
export type LinkPreviewSetting =
  'off' | 'device' | 'device+homeserver' | 'homeserver-auto'

export const LINK_PREVIEW_SETTINGS: readonly LinkPreviewSetting[] = [
  'off',
  'device',
  'device+homeserver',
  'homeserver-auto',
]

/** Width bounds for the named Spaces pane in CSS pixels. */
export const SPACES_PANE_WIDTH_MIN = 128
export const SPACES_PANE_WIDTH_MAX = 320

/** Desktop sidebar bounds in CSS pixels. Keep the room list readable. */
export const SIDEBAR_WIDTH_MIN = 360
export const SIDEBAR_WIDTH_MAX = 640

/** Version 1 settings envelope, the shape at rest in `localStorage`. */
export interface SettingsV1 {
  version: 1
  /** Color scheme; `system` follows `prefers-color-scheme`. */
  theme: Theme
  /**
   * The account the UI is "in" (account switch). Account-scoped routes carry
   * the account id in the URL; this is only the default for entry points
   * that don't, and it may point at an account that no longer exists —
   * consumers must treat it as a hint, not a fact.
   */
  activeAccountId: string | null
  /**
   * Pinned rooms (ADR 0038), each a room key (`accountId/roomId`, see
   * `stores/room-list.ts`), most recently pinned first. May reference rooms
   * that no longer exist; the room list simply won't match them.
   */
  pinnedRooms: string[]
  /** Personal ordering for the joined-space picker, keyed like pinned rooms. */
  spaceOrder: string[]
  /** Expanded picker paths, scoped by the account keys in each path. */
  expandedSpacePaths: readonly string[]
  /** Whether the desktop sidebar hides the spaces avatar rail. */
  spacesPaneCollapsed: boolean
  /** Keep the rail hidden while there is no meaningful space choice. */
  spacesPaneAutoHide: boolean
  /** Show names in the Spaces picker on wider displays. */
  showSpaceNames: boolean
  /** Preferred width of the named Spaces pane, in CSS pixels. */
  spacesPaneWidth: number
  /** Browser-local desktop sidebar width in CSS pixels. */
  sidebarWidth: number
  /** Persisted room-list sort mode (ADR 0042). */
  roomSort: RoomSort
  /** Persisted room-list filter category (ADR 0042). */
  roomFilter: RoomFilter
  /** Promote favorites, independently of the category. */
  favoritesFirst: boolean
  /**
   * Order promoted favorites by recent activity rather than their manual
   * order. No effect while `favoritesFirst` is off.
   */
  favoritesByActivity: boolean
  /**
   * Whether the room list asks before it marks the shown rooms read (ADR
   * 0153). On by default, because a read receipt cannot be taken back. **Mark
   * all as read** in Settings asks whatever this says.
   */
  confirmMarkShownRead: boolean
  /** Name query overrides the category; null uses the category. */
  roomNameFilter: string | null
  /** Account narrowing shared by the room list and space rail. */
  roomAccountFilter: string
  /**
   * Whether the room-list sidebar is hidden (ADR 0062). Only consulted at
   * viewports wide enough for two panes; below that the route decides which
   * pane shows, and a stale `true` here must not hide the room list.
   */
  sidebarCollapsed: boolean
  /**
   * How much of the state-event stream the timeline shows (ADR 0083). A
   * preference, not per-room view state: it used to be an ephemeral checkbox in
   * the room header that reset on every room switch and reload. Defaults to
   * `important`, matching the TUI, which always renders membership events and
   * gates only the rest behind its `show_state_events` toggle.
   *
   * Replaces the older boolean `showStateEvents`; see `parse` for the
   * migration.
   */
  stateEvents: StateEventVisibility
  /** Whether redacted timeline events are hidden entirely. Off by default. */
  hideRedactedEvents: boolean
  /** Whether room-list rows show a one-line latest-message preview. */
  previewRoom: boolean
  /** Timeline timestamp format (Settings → Timeline). */
  timeFormat: TimeFormat
  /** User-sized message composer height in CSS pixels; null means default. */
  messageComposerHeight: number | null
  /**
   * Page zoom factor in the native shell (ADR 0107); 1 is 100%. A browser
   * keeps its own zoom per site, so this is only applied where the platform
   * can set one.
   */
  zoom: number
  /**
   * Whether this browser has opted into registering Axon as a `matrix:`
   * protocol handler. The browser owns actual registration permission; this
   * only records the user's preference after a successful registration call.
   */
  matrixProtocolHandler: boolean
  /** Most recently used reaction keys, newest first. */
  recentReactions: string[]
  /**
   * Developer diagnostics: exposes per-event inspect actions in the timeline.
   * Off by default because event content can include decrypted message data.
   */
  developerMode: boolean
  /** Use an icon for sender-mismatch warnings. */
  compactSenderMismatch: boolean
  /**
   * Emit the `performance.mark` instrumentation and draw its on-screen
   * readout. A development aid: the marks are cheap but not free, and the
   * readout sits over the app. Previously reachable only by hand-editing the
   * URL (`?perf=1`), which is fine for a harness and hostile on a phone.
   */
  perfMarks: boolean
  /**
   * Whether performance summaries are kept on disk as well as on screen.
   *
   * Separate from `perfMarks` deliberately, and off by default: recording
   * numbers in memory and writing them to the browser profile are different
   * choices, and only the second one outlives the session. Same split-default
   * reasoning as ADR 0085's room-list/timeline caches.
   */
  persistTelemetry: boolean
  /**
   * Whether the live readout is drawn over the app while instrumentation runs.
   *
   * On by default, which is the behaviour before it was a separate setting.
   * Turning it off is what makes instrumentation usable during *ordinary* use:
   * the summaries still record and still persist, so a slow load nobody was
   * watching for is captured without a box of numbers over the app all day.
   */
  perfOverlay: boolean
  /**
   * Whether the installed app's icon shows a badge with the number of unread
   * messages. On by default, matching how other messaging apps badge without
   * asking. A browser uses the Badging API (ADR 0080), which needs no
   * permission prompt and touches nothing off-device. The shell sets the icon
   * itself. It stays on by default for a fresh install too: iOS gives a
   * newly added home-screen web app its own storage, separate from the
   * Safari tab it was added from, so a setting toggled beforehand can never
   * carry over.
   */
  appBadgeEnabled: boolean
  /**
   * Whether the room list is kept in a durable on-device cache so it paints
   * before the network answers (ADR 0085 phase 2). On by default: it holds
   * room *metadata* — names, topics, aliases, avatars, unread counts — of the
   * same kind already persisted under `axon.room_titles.v1`, and it is where
   * essentially all of the measured benefit lives (a 1,298 ms server-side wait
   * on the account ADR 0085 measured). Message bodies are a separate,
   * opt-in decision in phase 3; nothing here writes them.
   */
  cacheRoomList: boolean
  /**
   * Whether Axon posts a local notification for a new message.
   *
   * Off until the user turns it on. OS notification permission is a second
   * gate, not this choice: a desktop shell reports permission as granted
   * without asking, and a browser grant used only for the app-icon badge
   * must not start posting messages.
   */
  messageNotifications: boolean
  /**
   * Whether a message that arrives while Axon is on screen (visible and
   * focused) still posts a local notification. The open room is skipped
   * either way while the window is focused.
   *
   * On by default, which is how notifications behaved before this setting.
   * Off, the page posts only while Axon is hidden or another window has
   * focus. A phone or tablet
   * then alerts only through its remote push, which the shell already drops
   * while the app is in the foreground. The server is not told: it pushes
   * the same way regardless.
   */
  notifyWhileVisible: boolean
  /**
   * What a remote push banner may say (ADR 0113).
   *
   * `activity` is the default: the banner is titled Axon and says "New
   * activity", with no room name and no message text. The browser and the
   * desktop shells do not register a device token, so this only changes a
   * phone or tablet registration.
   */
  pushDisclosure: PushDisclosure
  /**
   * Composer link previews (ADR 0132 § 4). Per device, like Element's
   * encrypted-room setting, because what a device can do and which network
   * it is on differ between devices. The default depends on the platform:
   * `device` in the shell, which has a fetcher, and `device+homeserver` in a
   * browser, whose cards then offer the homeserver one link at a time.
   */
  linkPreviews: LinkPreviewSetting
  /**
   * Matrix-link cards (ADR 0138 § 2): this device reads the event a received
   * Matrix link points at, through the account's homeserver, and shows it
   * under the message. Per device, like `linkPreviews`, and separate from it:
   * that setting governs fetches that reach other sites or disclose a link
   * before it is sent, while any sender in a shared room can make this one
   * read events.
   */
  matrixLinkCards: boolean
}

const DEFAULTS: SettingsV1 = {
  version: 1,
  theme: 'system',
  activeAccountId: null,
  pinnedRooms: [],
  spaceOrder: [],
  expandedSpacePaths: [],
  spacesPaneCollapsed: false,
  spacesPaneAutoHide: true,
  showSpaceNames: false,
  spacesPaneWidth: 160,
  sidebarWidth: 420,
  roomSort: 'recent',
  roomFilter: 'all',
  favoritesFirst: true,
  favoritesByActivity: false,
  confirmMarkShownRead: true,
  roomNameFilter: null,
  roomAccountFilter: 'all',
  sidebarCollapsed: false,
  stateEvents: 'important',
  hideRedactedEvents: false,
  previewRoom: true,
  timeFormat: '12h',
  messageComposerHeight: null,
  zoom: DEFAULT_ZOOM,
  matrixProtocolHandler: false,
  recentReactions: [],
  developerMode: false,
  compactSenderMismatch: false,
  perfMarks: false,
  persistTelemetry: false,
  perfOverlay: true,
  appBadgeEnabled: true,
  cacheRoomList: true,
  messageNotifications: false,
  notifyWhileVisible: true,
  pushDisclosure: 'activity',
  linkPreviews: 'off',
  matrixLinkCards: true,
}

const MAX_RECENT_REACTIONS = 3

const THEMES: readonly Theme[] = ['system', 'light', 'dark']

const TIME_FORMATS: readonly TimeFormat[] = ['12h', '24h']

export const STATE_EVENT_VISIBILITIES: readonly StateEventVisibility[] = [
  'hidden',
  'important',
  'all',
]

/**
 * Cycle order for the sort shortcut, matching the TUI's `RoomSort::next`
 * (`clients/tui/src/app.rs`) so the two clients step in the same sequence.
 */
export const ROOM_SORTS: readonly RoomSort[] = ['recent', 'oldest', 'az', 'za']

/**
 * Category cycle for the filter shortcut. Favorite promotion is an independent
 * toggle on web; the name filter stays outside this cycle.
 */
export const ROOM_FILTERS: readonly RoomFilter[] = [
  'all',
  'dms',
  'groups',
  'unread',
]

/** The next value after `current`, wrapping. Unknown values restart the cycle. */
export function nextIn<T>(cycle: readonly T[], current: T): T {
  const index = cycle.indexOf(current)
  return cycle[(index + 1) % cycle.length]
}

/** Keep `value` when it is one of `allowed`, else the default. */
function oneOf<T extends string>(
  allowed: readonly T[],
  value: unknown,
  fallback: T,
): T {
  return allowed.includes(value as T) ? (value as T) : fallback
}

/** Parse a stored envelope, falling back to defaults on any irregularity. */
/**
 * The saved page zoom, read straight from storage. For the server-setup
 * screen, which comes before the services graph (and so this store) exists.
 */
export function readStoredZoom(storage: Storage): number {
  return parse(storage.getItem(STORAGE_KEY)).zoom
}

/**
 * Save a page zoom straight into the stored settings, keeping every other
 * field. Only for the server-setup screen: it never runs alongside a settings
 * store, whose own writes replace the whole envelope.
 */
export function writeStoredZoom(storage: Storage, zoom: number): void {
  try {
    const raw = storage.getItem(STORAGE_KEY)
    const envelope: unknown = raw === null ? null : JSON.parse(raw)
    const base =
      typeof envelope === 'object' && envelope !== null
        ? envelope
        : { version: 1 }
    storage.setItem(STORAGE_KEY, JSON.stringify({ ...base, zoom }))
  } catch {
    // A preference: a failed save must not break the screen.
  }
}

function parsePaneWidth(
  value: unknown,
  minimum: number,
  maximum: number,
  fallback: number,
): number {
  return typeof value === 'number' &&
    Number.isFinite(value) &&
    value >= minimum &&
    value <= maximum
    ? Math.round(value)
    : fallback
}

function parse(
  raw: string | null,
  defaults: SettingsV1 = DEFAULTS,
): SettingsV1 {
  if (raw === null) {
    return defaults
  }
  let value: unknown
  try {
    value = JSON.parse(raw)
  } catch {
    return defaults
  }
  if (
    typeof value !== 'object' ||
    value === null ||
    (value as { version?: unknown }).version !== 1
  ) {
    return defaults
  }
  const v1 = value as Partial<SettingsV1>
  return {
    version: 1,
    theme: oneOf(THEMES, v1.theme, DEFAULTS.theme),
    activeAccountId:
      typeof v1.activeAccountId === 'string' ? v1.activeAccountId : null,
    pinnedRooms: Array.isArray(v1.pinnedRooms)
      ? v1.pinnedRooms.filter((key): key is string => typeof key === 'string')
      : [],
    spaceOrder: Array.isArray(v1.spaceOrder)
      ? v1.spaceOrder.filter((key): key is string => typeof key === 'string')
      : [],
    expandedSpacePaths: Array.isArray(v1.expandedSpacePaths)
      ? v1.expandedSpacePaths.filter(
          (path): path is string => typeof path === 'string',
        )
      : [],
    spacesPaneCollapsed:
      typeof v1.spacesPaneCollapsed === 'boolean'
        ? v1.spacesPaneCollapsed
        : DEFAULTS.spacesPaneCollapsed,
    spacesPaneAutoHide:
      typeof v1.spacesPaneAutoHide === 'boolean'
        ? v1.spacesPaneAutoHide
        : DEFAULTS.spacesPaneAutoHide,
    showSpaceNames:
      typeof v1.showSpaceNames === 'boolean'
        ? v1.showSpaceNames
        : DEFAULTS.showSpaceNames,
    spacesPaneWidth: parsePaneWidth(
      v1.spacesPaneWidth,
      SPACES_PANE_WIDTH_MIN,
      SPACES_PANE_WIDTH_MAX,
      DEFAULTS.spacesPaneWidth,
    ),
    sidebarWidth: parsePaneWidth(
      v1.sidebarWidth,
      SIDEBAR_WIDTH_MIN,
      SIDEBAR_WIDTH_MAX,
      DEFAULTS.sidebarWidth,
    ),
    roomSort: oneOf(ROOM_SORTS, v1.roomSort, DEFAULTS.roomSort),
    roomFilter: oneOf(ROOM_FILTERS, v1.roomFilter, DEFAULTS.roomFilter),
    // The legacy favorites-only category becomes All with promotion enabled
    // by default. Keep the rest of the version 1 envelope intact.
    favoritesFirst:
      typeof v1.favoritesFirst === 'boolean'
        ? v1.favoritesFirst
        : DEFAULTS.favoritesFirst,
    favoritesByActivity:
      typeof v1.favoritesByActivity === 'boolean'
        ? v1.favoritesByActivity
        : DEFAULTS.favoritesByActivity,
    confirmMarkShownRead:
      typeof v1.confirmMarkShownRead === 'boolean'
        ? v1.confirmMarkShownRead
        : DEFAULTS.confirmMarkShownRead,
    roomNameFilter:
      typeof v1.roomNameFilter === 'string' && v1.roomNameFilter.trim() !== ''
        ? v1.roomNameFilter
        : null,
    roomAccountFilter:
      typeof v1.roomAccountFilter === 'string' &&
      v1.roomAccountFilter.trim() !== ''
        ? v1.roomAccountFilter
        : DEFAULTS.roomAccountFilter,
    sidebarCollapsed:
      typeof v1.sidebarCollapsed === 'boolean'
        ? v1.sidebarCollapsed
        : DEFAULTS.sidebarCollapsed,
    // Migration from the pre-0079 boolean, in place rather than behind a
    // version bump: bumping resets the *whole* envelope, and losing someone's
    // theme and pinned rooms to a timeline-filter reshape is a bad trade. An
    // envelope written by an older build carries `showStateEvents` and no
    // `stateEvents`; opting into the firehose maps to `all`, and everyone else
    // lands on the new default tier. The legacy key is simply not re-persisted.
    stateEvents: oneOf(
      STATE_EVENT_VISIBILITIES,
      v1.stateEvents,
      (value as { showStateEvents?: unknown }).showStateEvents === true
        ? 'all'
        : DEFAULTS.stateEvents,
    ),
    hideRedactedEvents:
      typeof v1.hideRedactedEvents === 'boolean'
        ? v1.hideRedactedEvents
        : DEFAULTS.hideRedactedEvents,
    previewRoom:
      typeof v1.previewRoom === 'boolean'
        ? v1.previewRoom
        : DEFAULTS.previewRoom,
    timeFormat: oneOf(TIME_FORMATS, v1.timeFormat, DEFAULTS.timeFormat),
    messageComposerHeight:
      typeof v1.messageComposerHeight === 'number' &&
      Number.isFinite(v1.messageComposerHeight) &&
      v1.messageComposerHeight >= 38
        ? Math.round(v1.messageComposerHeight)
        : DEFAULTS.messageComposerHeight,
    zoom: parseZoom(v1.zoom),
    matrixProtocolHandler:
      typeof v1.matrixProtocolHandler === 'boolean'
        ? v1.matrixProtocolHandler
        : DEFAULTS.matrixProtocolHandler,
    recentReactions: Array.isArray(v1.recentReactions)
      ? v1.recentReactions
          .filter((key): key is string => typeof key === 'string')
          .filter((key) => key.trim() !== '')
          .slice(0, MAX_RECENT_REACTIONS)
      : [],
    developerMode:
      typeof v1.developerMode === 'boolean'
        ? v1.developerMode
        : DEFAULTS.developerMode,
    compactSenderMismatch:
      typeof v1.compactSenderMismatch === 'boolean'
        ? v1.compactSenderMismatch
        : DEFAULTS.compactSenderMismatch,
    perfMarks:
      typeof v1.perfMarks === 'boolean' ? v1.perfMarks : DEFAULTS.perfMarks,
    persistTelemetry:
      typeof v1.persistTelemetry === 'boolean'
        ? v1.persistTelemetry
        : DEFAULTS.persistTelemetry,
    perfOverlay:
      typeof v1.perfOverlay === 'boolean'
        ? v1.perfOverlay
        : DEFAULTS.perfOverlay,
    appBadgeEnabled:
      typeof v1.appBadgeEnabled === 'boolean'
        ? v1.appBadgeEnabled
        : DEFAULTS.appBadgeEnabled,
    cacheRoomList:
      typeof v1.cacheRoomList === 'boolean'
        ? v1.cacheRoomList
        : DEFAULTS.cacheRoomList,
    matrixLinkCards:
      typeof v1.matrixLinkCards === 'boolean'
        ? v1.matrixLinkCards
        : DEFAULTS.matrixLinkCards,
    messageNotifications:
      typeof v1.messageNotifications === 'boolean'
        ? v1.messageNotifications
        : DEFAULTS.messageNotifications,
    notifyWhileVisible:
      typeof v1.notifyWhileVisible === 'boolean'
        ? v1.notifyWhileVisible
        : DEFAULTS.notifyWhileVisible,
    pushDisclosure: oneOf(
      PUSH_DISCLOSURES,
      v1.pushDisclosure,
      DEFAULTS.pushDisclosure,
    ),
    linkPreviews: oneOf(
      LINK_PREVIEW_SETTINGS,
      v1.linkPreviews,
      defaults.linkPreviews,
    ),
  }
}

export interface SettingsStore {
  /** Flush pending name-query preferences on blur or page hide. */
  flush(): void
  theme: Signal<Theme>
  activeAccountId: Signal<string | null>
  pinnedRooms: Signal<string[]>
  spaceOrder: Signal<string[]>
  expandedSpacePaths: Signal<readonly string[]>
  spacesPaneCollapsed: Signal<boolean>
  spacesPaneAutoHide: Signal<boolean>
  showSpaceNames: Signal<boolean>
  spacesPaneWidth: Signal<number>
  sidebarWidth: Signal<number>
  roomSort: Signal<RoomSort>
  roomFilter: Signal<RoomFilter>
  favoritesFirst: Signal<boolean>
  favoritesByActivity: Signal<boolean>
  /** Ask before marking the shown rooms read (ADR 0153). Default on. */
  confirmMarkShownRead: Signal<boolean>
  roomNameFilter: Signal<string | null>
  roomAccountFilter: Signal<string>
  sidebarCollapsed: Signal<boolean>
  stateEvents: Signal<StateEventVisibility>
  hideRedactedEvents: Signal<boolean>
  previewRoom: Signal<boolean>
  timeFormat: Signal<TimeFormat>
  messageComposerHeight: Signal<number | null>
  zoom: Signal<number>
  matrixProtocolHandler: Signal<boolean>
  recentReactions: Signal<string[]>
  developerMode: Signal<boolean>
  compactSenderMismatch: Signal<boolean>
  perfMarks: Signal<boolean>
  persistTelemetry: Signal<boolean>
  perfOverlay: Signal<boolean>
  appBadgeEnabled: Signal<boolean>
  cacheRoomList: Signal<boolean>
  matrixLinkCards: Signal<boolean>
  messageNotifications: Signal<boolean>
  /** Post for a message that arrives while Axon is on screen. Default on. */
  notifyWhileVisible: Signal<boolean>
  /** What a remote banner may say. Default `activity`. */
  pushDisclosure: Signal<PushDisclosure>
  /** Composer link previews (ADR 0132 § 4). */
  linkPreviews: Signal<LinkPreviewSetting>
  /**
   * Pin a room key, or re-pin an already-pinned one to the top — most
   * recently pinned first (ADR 0038).
   */
  pinRoom(key: string): void
  /** Unpin a room key; a no-op when it isn't pinned. */
  unpinRoom(key: string): void
  /**
   * Move a space key to a new position in the browser-local picker.
   *
   * `visibleKeys` is the picker's full displayed order, which `toIndex` indexes
   * into. The persisted order only holds keys the user has already moved, so it
   * has to be materialized against the displayed order before splicing —
   * clamping `toIndex` against the stored array alone silently turned every
   * downward move into an insert near the top.
   */
  moveSpace(key: string, toIndex: number, visibleKeys: readonly string[]): void
  /** Record a reaction key as recently used, newest first. */
  recordRecentReaction(key: string): void
}

/**
 * Load settings without writing, then persist preference changes. Storage is injectable for
 * tests (jsdom under Node 25 has no working `localStorage`).
 *
 * `linkPreviewsDefault` is the platform's default for a device that has
 * never chosen: `device` where the shell can build previews, else
 * `device+homeserver`.
 */
export function createSettingsStore(
  storage: Storage = appLocalStorage(),
  {
    linkPreviewsDefault = 'off',
  }: { linkPreviewsDefault?: LinkPreviewSetting } = {},
): SettingsStore {
  const defaults = {
    ...DEFAULTS,
    linkPreviews: linkPreviewsDefault,
  }
  const initial = parse(storage.getItem(STORAGE_KEY), defaults)
  const theme = signal<Theme>(initial.theme)
  const activeAccountId = signal<string | null>(initial.activeAccountId)
  const pinnedRooms = signal<string[]>(initial.pinnedRooms)
  const spaceOrder = signal<string[]>(initial.spaceOrder)
  const expandedSpacePaths = signal(initial.expandedSpacePaths)
  const spacesPaneCollapsed = signal<boolean>(initial.spacesPaneCollapsed)
  const spacesPaneAutoHide = signal<boolean>(initial.spacesPaneAutoHide)
  const showSpaceNames = signal(initial.showSpaceNames)
  const spacesPaneWidth = signal(initial.spacesPaneWidth)
  const sidebarWidth = signal<number>(initial.sidebarWidth)
  const roomSort = signal<RoomSort>(initial.roomSort)
  const roomFilter = signal<RoomFilter>(initial.roomFilter)
  const favoritesFirst = signal(initial.favoritesFirst)
  const favoritesByActivity = signal(initial.favoritesByActivity)
  const confirmMarkShownRead = signal(initial.confirmMarkShownRead)
  const roomNameFilter = signal(initial.roomNameFilter)
  const roomAccountFilter = signal(initial.roomAccountFilter)
  const sidebarCollapsed = signal<boolean>(initial.sidebarCollapsed)
  const stateEvents = signal<StateEventVisibility>(initial.stateEvents)
  const hideRedactedEvents = signal<boolean>(initial.hideRedactedEvents)
  const previewRoom = signal<boolean>(initial.previewRoom)
  const timeFormat = signal<TimeFormat>(initial.timeFormat)
  const messageComposerHeight = signal<number | null>(
    initial.messageComposerHeight,
  )
  const zoom = signal<number>(initial.zoom)
  const matrixProtocolHandler = signal<boolean>(initial.matrixProtocolHandler)
  const recentReactions = signal<string[]>(initial.recentReactions)
  const developerMode = signal<boolean>(initial.developerMode)
  const compactSenderMismatch = signal(initial.compactSenderMismatch)
  const perfMarks = signal<boolean>(initial.perfMarks)
  const persistTelemetry = signal<boolean>(initial.persistTelemetry)
  const perfOverlay = signal<boolean>(initial.perfOverlay)
  const appBadgeEnabled = signal<boolean>(initial.appBadgeEnabled)
  const cacheRoomList = signal<boolean>(initial.cacheRoomList)
  const matrixLinkCards = signal<boolean>(initial.matrixLinkCards)
  const messageNotifications = signal<boolean>(initial.messageNotifications)
  const notifyWhileVisible = signal<boolean>(initial.notifyWhileVisible)
  const pushDisclosure = signal<PushDisclosure>(initial.pushDisclosure)
  const linkPreviews = signal<LinkPreviewSetting>(initial.linkPreviews)

  let previous: SettingsV1 = initial
  let pending: Partial<SettingsV1> = {}
  let saveTimer: ReturnType<typeof setTimeout> | null = null
  function flush() {
    if (saveTimer !== null) {
      clearTimeout(saveTimer)
      saveTimer = null
    }
    if (Object.keys(pending).length === 0) return
    try {
      // Merge this tab's changed fields into the latest stored envelope.
      // A name query typed in a stale tab must not revert another tab's theme,
      // sort, or sidebar preferences. No await separates the read and write.
      const current = parse(storage.getItem(STORAGE_KEY), defaults)
      storage.setItem(STORAGE_KEY, JSON.stringify({ ...current, ...pending }))
      pending = {}
    } catch {
      // Storage is best-effort. Keep the patch for the next save or flush.
    }
  }

  effect(() => {
    const envelope: SettingsV1 = {
      version: 1,
      theme: theme.value,
      activeAccountId: activeAccountId.value,
      pinnedRooms: pinnedRooms.value,
      spaceOrder: spaceOrder.value,
      expandedSpacePaths: expandedSpacePaths.value,
      spacesPaneCollapsed: spacesPaneCollapsed.value,
      spacesPaneAutoHide: spacesPaneAutoHide.value,
      showSpaceNames: showSpaceNames.value,
      spacesPaneWidth: spacesPaneWidth.value,
      sidebarWidth: sidebarWidth.value,
      roomSort: roomSort.value,
      roomFilter: roomFilter.value,
      favoritesFirst: favoritesFirst.value,
      favoritesByActivity: favoritesByActivity.value,
      confirmMarkShownRead: confirmMarkShownRead.value,
      roomNameFilter: roomNameFilter.value,
      roomAccountFilter: roomAccountFilter.value,
      sidebarCollapsed: sidebarCollapsed.value,
      stateEvents: stateEvents.value,
      hideRedactedEvents: hideRedactedEvents.value,
      previewRoom: previewRoom.value,
      timeFormat: timeFormat.value,
      messageComposerHeight: messageComposerHeight.value,
      zoom: zoom.value,
      matrixProtocolHandler: matrixProtocolHandler.value,
      recentReactions: recentReactions.value,
      developerMode: developerMode.value,
      compactSenderMismatch: compactSenderMismatch.value,
      perfMarks: perfMarks.value,
      persistTelemetry: persistTelemetry.value,
      perfOverlay: perfOverlay.value,
      appBadgeEnabled: appBadgeEnabled.value,
      cacheRoomList: cacheRoomList.value,
      matrixLinkCards: matrixLinkCards.value,
      messageNotifications: messageNotifications.value,
      notifyWhileVisible: notifyWhileVisible.value,
      pushDisclosure: pushDisclosure.value,
      linkPreviews: linkPreviews.value,
    }
    const changed = (Object.keys(envelope) as (keyof SettingsV1)[]).filter(
      (key) => !Object.is(previous[key], envelope[key]),
    )
    for (const key of changed) {
      Object.assign(pending, { [key]: envelope[key] })
    }
    previous = envelope
    if (changed.some((key) => key !== 'roomNameFilter')) {
      flush()
    } else if (changed.length > 0) {
      if (saveTimer !== null) clearTimeout(saveTimer)
      saveTimer = setTimeout(flush, NAME_FILTER_SAVE_DELAY_MS)
    }
  })

  return {
    flush,
    theme,
    activeAccountId,
    pinnedRooms,
    spaceOrder,
    expandedSpacePaths,
    spacesPaneCollapsed,
    spacesPaneAutoHide,
    showSpaceNames,
    spacesPaneWidth,
    sidebarWidth,
    roomSort,
    roomFilter,
    favoritesFirst,
    favoritesByActivity,
    confirmMarkShownRead,
    roomNameFilter,
    roomAccountFilter,
    sidebarCollapsed,
    stateEvents,
    hideRedactedEvents,
    previewRoom,
    timeFormat,
    messageComposerHeight,
    zoom,
    matrixProtocolHandler,
    recentReactions,
    developerMode,
    compactSenderMismatch,
    perfMarks,
    persistTelemetry,
    perfOverlay,
    appBadgeEnabled,
    cacheRoomList,
    matrixLinkCards,
    messageNotifications,
    notifyWhileVisible,
    pushDisclosure,
    linkPreviews,
    pinRoom(key: string) {
      pinnedRooms.value = [key, ...pinnedRooms.value.filter((k) => k !== key)]
    },
    unpinRoom(key: string) {
      pinnedRooms.value = pinnedRooms.value.filter((k) => k !== key)
    },
    moveSpace(key: string, toIndex: number, visibleKeys: readonly string[]) {
      // Keys the picker no longer shows stay ranked, so a space that is briefly
      // absent (an account still syncing) keeps its place.
      const hidden = spaceOrder.value.filter(
        (candidate) => candidate !== key && !visibleKeys.includes(candidate),
      )
      const current = visibleKeys.filter((candidate) => candidate !== key)
      const index = Math.max(0, Math.min(toIndex, current.length))
      current.splice(index, 0, key)
      spaceOrder.value = [...current, ...hidden]
    },
    recordRecentReaction(key: string) {
      const trimmed = key.trim()
      if (trimmed === '') {
        return
      }
      recentReactions.value = [
        trimmed,
        ...recentReactions.value.filter((k) => k !== trimmed),
      ].slice(0, MAX_RECENT_REACTIONS)
    },
  }
}

/** Save a pending query before a browser discards or navigates away from a tab. */
export function connectSettingsPersistence(
  settings: Pick<SettingsStore, 'flush'>,
  doc: Document = document,
  win: Window = window,
): () => void {
  const flush = () => settings.flush()
  doc.addEventListener('visibilitychange', flush)
  win.addEventListener('pagehide', flush)
  return () => {
    doc.removeEventListener('visibilitychange', flush)
    win.removeEventListener('pagehide', flush)
    flush()
  }
}

/**
 * Reflect the theme onto `<html data-theme="…">`, where the CSS lives.
 * `system` removes the attribute so `prefers-color-scheme` decides.
 */
export function applyTheme(
  store: SettingsStore,
  root: HTMLElement,
): () => void {
  return effect(() => {
    if (store.theme.value === 'system') {
      root.removeAttribute('data-theme')
    } else {
      root.setAttribute('data-theme', store.theme.value)
    }
  })
}
