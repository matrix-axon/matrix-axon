import { useComputed, useSignal } from '@preact/signals'
import { useLocation } from 'preact-iso'
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useId,
  useRef,
  useState,
} from 'preact/hooks'
import { SINGLE_PANE_QUERY, layoutMode, useMediaQuery } from '../layout'
import { awaitingFirstAccount } from '../stores/accounts'
import { localRoomPath } from '../matrix-to'
import { useServices, type AppServices } from '../services'
import type { MenuAnchor, MenuCloseReason } from './ContextMenu'
import { ErrorBanner } from './ErrorBanner'
import { RoomAvatar, roomAvatarColor } from './RoomAvatar'
import { perfMark, perfMarkFrames } from '../perf'
import {
  chordOf,
  hasModifier,
  hint,
  isApplePlatform,
  keyAria,
  keyLabel,
  KEYS,
  useShortcuts,
} from '../shortcuts'
import { SLASH_COMMAND } from '../slash-commands'
import {
  accountLabels,
  filterRooms,
  isFavourite,
  isLikelyDm,
  roomKey,
  roomPlacement,
  roomListAvatarUrl,
  roomTitle,
  sortRooms,
  type ActiveFilter,
  type RoomDto,
} from '../stores/room-list'
import { markReadMessage } from '../stores/mark-read'
import { flowKey } from '../stores/verification'
import { relativeTime } from '../relative-time'
import {
  nextIn,
  ROOM_FILTERS,
  ROOM_SORTS,
  type RoomFilter,
  type RoomSort,
} from '../stores/settings'
import { LeaveRoomPrompt } from './leave-room'
import { MarkRoomsReadDialog } from './MarkRoomsReadDialog'
import { RoomMenu } from './RoomMenu'
import { RoomNotificationGlyph } from './RoomNotificationGlyph'
import { useFlowLabels } from './use-flow-labels'
import { VerificationCard } from './VerificationCard'
import { useTouchHold, type TouchHold } from './use-touch-hold'
import { rowWindow, scrollToReveal } from './virtual-window'
import { scrollParentOf } from '../scroll-parent'
import { appPathOf, appUrl } from '../app-base'
import { useBackDismiss } from '../back-dismiss'

const FILTERS: { value: RoomFilter; label: string; shortLabel: string }[] = [
  { value: 'all', label: 'All rooms', shortLabel: 'All' },
  { value: 'dms', label: 'DMs', shortLabel: 'DM' },
  { value: 'groups', label: 'Groups', shortLabel: 'Group' },
  { value: 'unread', label: 'Unread', shortLabel: 'Unread' },
]

const SORTS: { value: RoomSort; label: string }[] = [
  { value: 'recent', label: 'Recent activity' },
  { value: 'oldest', label: 'Oldest activity' },
  { value: 'az', label: 'A–Z' },
  { value: 'za', label: 'Z–A' },
]

/** Rows rendered beyond each edge of the viewport, so a scroll or an arrow
 *  keypress lands on a row that already exists. */
const OVERSCAN = 6

/** Row pitch assumed for the first paint, before the DOM can be measured. It
 *  only has to be close: the real pitch replaces it in the same frame. */
const ESTIMATED_ROW_PITCH = 64

/** Viewport assumed for the single render before the scroll host is known.
 *  Generous enough to fill a tall screen, bounded enough that a first paint
 *  never mounts thousands of rows. Corrected before paint. */
const ASSUMED_VIEWPORT = 1200
const TOUCH_TAP_SLOP_PX = 10
/**
 * How long after a touch tap's `pointerup` its `click` still counts as that
 * tap. Browsers dispatch it within a frame or two; this only stops a stale
 * tap from turning a much later mouse click into a touch activation.
 */
const TOUCH_TAP_CLICK_WINDOW_MS = 1000

/** The room whose menu is open, and the row it opened from. */
interface RoomMenuTarget {
  key: string
  index: number
  anchor: MenuAnchor
  /** Opened from the row's "⋯" button, which then gets the focus back. */
  fromButton: boolean
}

const EMPTY_UNREAD_KEYS: ReadonlySet<string> = new Set()

/**
 * Clear a room's badge as it is opened, ahead of the receipt that makes it
 * true. Not while the room has an unread thread: opening the room does not read
 * the thread, so the server still counts it, and `RoomPage` clears the badge
 * once the last one is read (#1671).
 */
function clearBadgeOnOpen(
  rooms: AppServices['rooms'],
  threadUnread: AppServices['threadUnread'],
  { account_id, room_id }: RoomDto,
): void {
  if (!threadUnread.hasUnreadInRoom(account_id, room_id)) {
    rooms.noteUnreadCounts(account_id, room_id, 0, 0)
  }
}

/**
 * The room list (ADR 0046, M-W4): optional favorites section in custom
 * (ADR 0038) or recent-activity order, sort modes and category/name filters
 * (ADR 0042), server-derived unread badges (ADR 0070), membership filtering
 * server-side (ADR 0037). Rows navigate to the deep-link URL shape.
 *
 * Mounted once in the app shell as the left pane (ADR 0062) and hidden with
 * CSS rather than unmounted, so the list's scroll position survives room
 * switches. Filters and sort are browser-local settings.
 */
export function RoomList() {
  const {
    accounts: accountStore,
    rooms,
    invites,
    verification,
    settings,
    favourites,
    spaces,
    activeRoom,
    composerFocus,
    markRead,
    threadUnread,
  } = useServices()
  const location = useLocation()
  // Browser-local name filter. `null` = category
  // mode; a string means the name input is active and overrides the category.
  const nameQuery = settings.roomNameFilter.value
  const setNameQuery = (value: string | null) =>
    (settings.roomNameFilter.value = value)
  // Browser-local account narrowing, always applied outside the category.
  // Shared with the space rail, which hides spaces the account has no rooms in.
  const accountFilter = spaces.effectiveAccountFilter.value
  const setAccountFilter = (value: string) =>
    (spaces.accountFilter.value = value)
  const filterInput = useRef<HTMLInputElement>(null)
  const list = useRef<HTMLUListElement>(null)
  const scroller = useRef<HTMLElement | null>(null)
  const dragKey = useRef<string | null>(null)
  const focusAfterMove = useRef<string | null>(null)
  const [listDragging, setListDragging] = useState(false)
  const [roomMenu, setRoomMenu] = useState<RoomMenuTarget | null>(null)
  // Its own copy of the room: leaving takes the row off the list while the
  // prompt still has an answer to show.
  const [leaving, setLeaving] = useState<{
    room: RoomDto
    title: string
    target: RoomMenuTarget
  } | null>(null)
  const roomMenuError = useSignal<string | null>(null)
  const roomMenuStatus = useSignal('')
  // The rooms the open question is about: those shown when it was asked, so a
  // room that turns up behind the dialog is not cleared with them.
  const [markingRead, setMarkingRead] = useState<readonly RoomDto[] | null>(
    null,
  )
  const markReadError = useSignal<string | null>(null)
  const focusAfterMenu = useRef<RoomMenuTarget | null>(null)
  const hold = useTouchHold()
  const coarsePointer = useMediaQuery('(pointer: coarse)')
  const actionsMenu = useRef<HTMLDetailsElement>(null)
  const markReadButton = useRef<HTMLButtonElement>(null)
  /** The open question was confirmed, so the button that asked it is going. */
  const markReadConfirmed = useRef(false)
  const firstRoomAction = useRef<HTMLAnchorElement>(null)
  const [actionsMenuOpen, setActionsMenuOpen] = useState(false)
  useBackDismiss(actionsMenuOpen, () => {
    if (actionsMenu.current !== null) {
      actionsMenu.current.open = false
    }
  })

  useEffect(() => {
    void rooms.refresh()
  }, [rooms])
  useEffect(() => {
    void invites.ensureLoaded()
  }, [invites])
  const activeAccountKey = accountStore.accounts.value
    .filter((account) => account.state === 'active')
    .map((account) => account.account_id)
    .sort()
    .join('\0')
  useEffect(() => {
    const ids = activeAccountKey === '' ? [] : activeAccountKey.split('\0')
    void verification.ensureLoaded(ids)
  }, [verification, activeAccountKey])
  useEffect(() => {
    if (accountStore.loading.value) {
      void accountStore.refresh()
    }
  }, [accountStore, accountStore.loading.value])
  useEffect(() => {
    if (actionsMenu.current !== null) {
      actionsMenu.current.open = false
    }
    setRoomMenu(null)
  }, [location.url])
  useEffect(() => {
    const closeActionsMenuOnOutsidePointer = (event: PointerEvent) => {
      const menu = actionsMenu.current
      if (
        menu === null ||
        !menu.open ||
        (event.target instanceof Node && menu.contains(event.target))
      ) {
        return
      }
      menu.open = false
    }
    document.addEventListener('pointerdown', closeActionsMenuOnOutsidePointer)
    return () =>
      document.removeEventListener(
        'pointerdown',
        closeActionsMenuOnOutsidePointer,
      )
  }, [])

  const allRooms = rooms.listedRooms.value
  const selectedSpace = spaces.selected.value
  const selectedRooms = spaces.selectedRooms.value
  // A space whose children have not loaded must not read as "this space
  // contains everything": until the fetch resolves the scope is unknown, so the
  // list shows why rather than silently falling back to the account filter.
  const spaceScope: 'none' | 'ready' | 'loading' | 'failed' =
    selectedSpace === null
      ? 'none'
      : selectedRooms !== null
        ? 'ready'
        : spaces.errors.value.has(selectedSpace)
          ? 'failed'
          : 'loading'
  const spaceScopeError =
    selectedSpace === null ? undefined : spaces.errors.value.get(selectedSpace)
  const selectedSpaceAccount =
    selectedSpace === null ? null : selectedSpace.split('/', 1)[0]
  const selectedSpaceRoom =
    selectedSpace === null
      ? undefined
      : allRooms.find((room) => roomKey(room) === selectedSpace)
  const accounts = accountStore.accounts.value
  const activeAccounts = useMemo(
    () => accounts.filter((account) => account.state === 'active'),
    [accounts],
  )
  const activeAccountEntries = useMemo(
    () =>
      activeAccounts.map(
        (account) => [account.account_id, account.user_id] as const,
      ),
    [activeAccounts],
  )
  const activeAccountIds = useMemo(
    () => new Set(activeAccountEntries.map(([id]) => id)),
    [activeAccountEntries],
  )
  const activeAccountsKnown =
    !accountStore.loading.value && accountStore.error.value === null
  const scopedRooms = allRooms.filter(
    (room) =>
      room.room_type !== 'm.space' &&
      (!activeAccountsKnown || activeAccountIds.has(room.account_id)),
  )
  const showAccountFilter = activeAccountEntries.length > 1
  const flowLabels = useFlowLabels(verification.inbox.value)
  const labels = useMemo(
    () => accountLabels(activeAccountEntries),
    [activeAccountEntries],
  )
  const roomFilter = settings.roomFilter.value
  const roomSort = settings.roomSort.value
  const favoritesFirst = settings.favoritesFirst.value
  const favoritesByActivity = settings.favoritesByActivity.value
  const reordering = favourites.reordering.value
  const pinnedRooms = settings.pinnedRooms.value
  const roomTitles = rooms.titles.value
  const filteringUnread = nameQuery === null && roomFilter === 'unread'
  const unreadKeys = filteringUnread
    ? rooms.unreadKeys.value
    : EMPTY_UNREAD_KEYS
  // The Unread filter also shows rooms with new messages that do not notify,
  // such as muted ones (issue #1310): the user asked what is unread.
  const activityKeys = filteringUnread
    ? rooms.activityKeys.value
    : EMPTY_UNREAD_KEYS
  // And rooms whose only unread is a thread, which their rows also dot (#1766).
  const threadKeys = filteringUnread
    ? threadUnread.roomKeys.value
    : EMPTY_UNREAD_KEYS
  const navigateToRoom = useCallback(
    (room: RoomDto, path: string) => {
      const key = roomKey(room)
      perfMark('room-list:navigate-to-room', { key })
      clearBadgeOnOpen(rooms, threadUnread, room)
      location.route(path)
    },
    [location, rooms, threadUnread],
  )
  const visible = useMemo(() => {
    perfMark('room-list:visible-compute:start', {
      rooms: scopedRooms.length,
      filter: roomFilter,
      sort: roomSort,
      favoritesFirst,
      name: nameQuery !== null,
      unreadRooms: unreadKeys.size + activityKeys.size,
      unreadThreadRooms: threadKeys.size,
    })
    const next = visibleRooms(scopedRooms, {
      accountFilter: selectedSpaceAccount ?? accountFilter,
      nameQuery,
      roomFilter,
      roomSort,
      favoritesFirst,
      favoritesByActivity,
      pinnedRooms,
      roomTitles,
      hasUnread: (room) => {
        const key = roomKey(room)
        return (
          unreadKeys.has(key) || activityKeys.has(key) || threadKeys.has(key)
        )
      },
    })
    if (selectedRooms === null) {
      const visible = spaceScope === 'none' ? next : []
      perfMark('room-list:visible-compute:end', { visible: visible.length })
      return visible
    }
    const scoped = next.filter((room) => selectedRooms.has(roomKey(room)))
    perfMark('room-list:visible-compute:end', { visible: scoped.length })
    return scoped
  }, [
    scopedRooms,
    accountFilter,
    nameQuery,
    roomFilter,
    roomSort,
    favoritesFirst,
    favoritesByActivity,
    pinnedRooms,
    roomTitles,
    unreadKeys,
    activityKeys,
    threadKeys,
    selectedSpaceAccount,
    selectedRooms,
    spaceScope,
  ])
  // The button clears what the user has asked to see: the unread rooms, or the
  // unread ones among a name search's matches (ADR 0153). A name search
  // replaces the category filter, so there the read matches are shown too. Not
  // before the server has confirmed the list: a cached count can stand for
  // many messages the user has not been told about.
  const searchingByName = nameQuery !== null && nameQuery.trim() !== ''
  const canMarkRead =
    rooms.confirmed.value && (filteringUnread || searchingByName)
  const unreadShown = canMarkRead
    ? visible.filter((room) => {
        const key = roomKey(room)
        return (
          rooms.unreadKeys.value.has(key) ||
          rooms.activityKeys.value.has(key) ||
          threadUnread.roomKeys.value.has(key)
        )
      })
    : []
  const markShownRead = async (shown: readonly RoomDto[]) => {
    markReadConfirmed.current = true
    setMarkingRead(null)
    markReadError.value = null
    roomMenuStatus.value = ''
    const outcome = await markRead.markRoomsRead(shown)
    if (outcome === null) return
    const { text, failed } = markReadMessage(outcome)
    if (failed) markReadError.value = text
    else roomMenuStatus.value = text
  }
  const visibleKeys = useMemo(() => visible.map(roomKey), [visible])
  const favouriteCount = useMemo(
    () =>
      favoritesFirst
        ? visible.filter(
            (room) => isFavourite(room) || pinnedRooms.includes(roomKey(room)),
          ).length
        : 0,
    [visible, pinnedRooms, favoritesFirst],
  )
  // `sortRooms` puts every low-priority room last, so the tail starts where
  // they do.
  const lowPriorityStart = useMemo(
    () =>
      visible.length -
      visible.filter(
        (room) => roomPlacement(room, pinnedRooms) === 'low_priority',
      ).length,
    [visible, pinnedRooms],
  )
  // Room keys carry `/`, `!` and `:`, so match on the property rather than
  // building a selector out of one.
  const renderedLinks = () => [
    ...(list.current?.querySelectorAll<HTMLAnchorElement>('[data-room-key]') ??
      []),
  ]
  /**
   * The keyboard's way back from a room's menu: that room's row or, when the
   * action moved it out of the rendered window, the row now in its place, or
   * the last one when it was the end of the list. The focus goes to the
   * control that opened the menu, the row or its button.
   */
  const focusMenuRow = ({ key, index, fromButton }: RoomMenuTarget) => {
    const links = renderedLinks()
    const link =
      links.find((candidate) => candidate.dataset.roomKey === key) ??
      links.find((candidate) => candidate.dataset.index === String(index)) ??
      links.at(-1)
    const button = fromButton
      ? link?.parentElement?.querySelector<HTMLElement>('.room-menu-button')
      : null
    ;(button ?? link)?.focus({ preventScroll: true })
  }
  useLayoutEffect(() => {
    const key = focusAfterMove.current
    focusAfterMove.current = null
    if (key !== null) {
      renderedLinks()
        .find((link) => link.dataset.roomKey === key)
        ?.focus()
    }
    const menu = focusAfterMenu.current
    focusAfterMenu.current = null
    if (menu !== null) focusMenuRow(menu)
  })

  const menuRoom =
    roomMenu === null
      ? undefined
      : allRooms.find((room) => roomKey(room) === roomMenu.key)
  // A room left from another device takes its menu with it.
  const menuRoomGone = roomMenu !== null && menuRoom === undefined
  useEffect(() => {
    if (menuRoomGone) setRoomMenu(null)
  }, [menuRoomGone])
  const closeRoomMenu = useCallback(
    (reason: MenuCloseReason) => {
      setRoomMenu(null)
      // A touch menu never took the focus, so it has none to give back.
      if (roomMenu === null || roomMenu.anchor.touch === true) return
      if (reason === 'done') focusAfterMenu.current = roomMenu
      else if (reason !== 'outside') focusMenuRow(roomMenu)
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [roomMenu],
  )
  const closeLeavePrompt = (left: boolean) => {
    if (leaving === null) return
    setLeaving(null)
    if (!left) return
    // The row that had the focus is gone, so the next one takes it.
    if (leaving.target.anchor.touch !== true) {
      focusAfterMenu.current = leaving.target
    }
    if (activeRoom.peek() === leaving.target.key) location.route('/', true)
  }

  // ---- windowing (see `virtual-window.ts`). Geometry is measured, never
  // assumed: `pitch` comes from two live rows, the viewport from the scrolling
  // ancestor.
  const [pitch, setPitch] = useState(ESTIMATED_ROW_PITCH)
  const [scrollTop, setScrollTop] = useState(0)
  const [viewport, setViewport] = useState(0)
  const [pendingFocus, setPendingFocus] = useState<number | null>(null)
  const nameFilterValue = nameQuery ?? ''

  /**
   * Whether the list has a scrolling ancestor. `unknown` on the first render —
   * refs are not populated yet — and resolved before paint by the layout effect
   * below. `none` means nothing scrolls (jsdom, or the list mounted outside the
   * sidebar) and every row is rendered; `found` hands the decision to
   * `rowWindow`, which renders nothing while that ancestor is hidden.
   */
  const [scrollHost, setScrollHost] = useState<'unknown' | 'none' | 'found'>(
    'unknown',
  )

  const measure = useCallback(() => {
    const container = scroller.current
    const ul = list.current
    if (container === null || ul === null) {
      return
    }
    perfMark('room-list:measure:start')
    setViewport(container.clientHeight)
    // How much of the list has scrolled past the container's top edge. The
    // list's border-box top does not move when its padding changes, so this
    // stays honest as the window's spacers resize.
    const offset =
      container.getBoundingClientRect().top - ul.getBoundingClientRect().top
    setScrollTop(Math.max(0, offset))
    perfMark('room-list:measure:end', {
      viewport: container.clientHeight,
      scrollTop: Math.max(0, offset),
    })
  }, [])

  // Re-attach whenever the list element itself is replaced (it unmounts while
  // the store loads and when no room matches the filter).
  const hasRows = !rooms.loading.value && visible.length > 0
  useLayoutEffect(() => {
    perfMark('room-list:scroll-host-effect:start', {
      hasRows,
      visible: visible.length,
    })
    if (!hasRows) {
      scroller.current = null
      perfMark('room-list:scroll-host-effect:no-rows')
      return
    }
    const container = scrollParentOf(list.current)
    scroller.current = container
    setScrollHost(container === null ? 'none' : 'found')
    if (container === null) {
      perfMark('room-list:scroll-host-effect:no-container')
      return
    }
    measure()
    perfMark('room-list:scroll-host-effect:end')
    let frame = 0
    const onScroll = () => {
      // Coalesce a burst of scroll events into one measurement per frame.
      if (frame === 0) {
        frame = requestAnimationFrame(() => {
          frame = 0
          measure()
        })
      }
    }
    container.addEventListener('scroll', onScroll, { passive: true })
    const observer =
      typeof ResizeObserver === 'undefined'
        ? null
        : new ResizeObserver(() => measure())
    observer?.observe(container)
    return () => {
      if (frame !== 0) {
        cancelAnimationFrame(frame)
      }
      container.removeEventListener('scroll', onScroll)
      observer?.disconnect()
    }
  }, [hasRows, measure, visible.length])

  // Measure the row pitch from two adjacent rows — their height plus whatever
  // rule or gap separates them. Both are windowed rows, so this holds at any
  // scroll offset. A single row (or none) leaves the estimate in place.
  //
  // Re-measuring on `pitch` is what converges it: the first paint uses the
  // estimate, this corrects it, and the corrected pass finds nothing to change.
  // `viewport` catches a zoom or font-size change, which moves the pitch and
  // resizes the container together.
  useLayoutEffect(() => {
    perfMark('room-list:pitch-effect:start', { pitch, hasRows, viewport })
    const rows = list.current?.querySelectorAll<HTMLElement>('li.room-row')
    if (rows === undefined || rows.length < 2) {
      perfMark('room-list:pitch-effect:skip', { rows: rows?.length ?? 0 })
      return
    }
    const measured = rows[1].offsetTop - rows[0].offsetTop
    if (measured > 0 && Math.abs(measured - pitch) > 0.5) {
      perfMark('room-list:pitch-effect:update', { measured })
      setPitch(measured)
    }
    perfMark('room-list:pitch-effect:end', { measured })
  }, [pitch, hasRows, viewport])

  // `none` cannot window at all. `unknown` is the single pre-measure render:
  // it guesses a screenful rather than mounting every row, because the layout
  // effect that resolves it runs *after* this render has built its DOM.
  const { start, end, padTop, padBottom } =
    scrollHost === 'none'
      ? { start: 0, end: visible.length, padTop: 0, padBottom: 0 }
      : rowWindow(
          visible.length,
          pitch,
          scrollHost === 'unknown' ? 0 : scrollTop,
          scrollHost === 'unknown' ? ASSUMED_VIEWPORT : viewport,
          OVERSCAN,
        )
  perfMark('room-list:render', {
    visible: visible.length,
    start,
    end,
    scrollHost,
    hasRows,
  })
  useEffect(() => {
    perfMarkFrames('room-list:post-render')
  })

  /** Scroll row `index` into view, updating our own offset in the same tick so
   *  the next render already contains it (the scroll event lands later). */
  const revealRow = useCallback(
    (index: number) => {
      const container = scroller.current
      if (container === null) {
        return
      }
      const next = scrollToReveal(index, pitch, scrollTop, viewport)
      if (next === null) {
        return
      }
      container.scrollTop += next - scrollTop
      setScrollTop(next)
    },
    [pitch, scrollTop, viewport],
  )

  const linkAt = (index: number) =>
    list.current?.querySelector<HTMLAnchorElement>(
      `a.room-link[data-index="${index}"]`,
    ) ?? null

  const focusRow = (index: number) => {
    revealRow(index)
    const link = linkAt(index)
    if (link === null) {
      // Outside the window: `revealRow` has moved it in, so focus it once the
      // render that includes it has landed.
      setPendingFocus(index)
      return
    }
    link.focus()
    // jsdom has no scrollIntoView; the optional call keeps tests honest.
    link.scrollIntoView?.({ block: 'nearest' })
  }

  useEffect(() => {
    if (pendingFocus === null) {
      return
    }
    linkAt(pendingFocus)?.focus()
    // Cleared unconditionally: a row that still is not rendered is one we
    // cannot reach, and retrying would spin.
    setPendingFocus(null)
  }, [pendingFocus, start, end])

  // Ctrl-K may have to un-collapse the sidebar or leave a utility page first,
  // and `focus()` on a `display: none` element is silently a no-op. Defer to a
  // macrotask, which lands after the signal flush has re-rendered the shell —
  // `requestAnimationFrame` is not a safe substitute, since a page that is not
  // painting (a background tab, a headless browser) may not run it for a long
  // time. The flag clears inside the callback so the effect's cleanup cannot
  // cancel the timeout it just scheduled.
  const [focusFilter, setFocusFilter] = useState(false)
  useEffect(() => {
    if (!focusFilter) {
      return
    }
    const timer = setTimeout(() => {
      filterInput.current?.focus()
      filterInput.current?.select()
      setFocusFilter(false)
    })
    return () => clearTimeout(timer)
  }, [focusFilter])

  /**
   * Arrow keys rove real DOM focus across the room links rather than tracking a
   * selected index: `Enter` then activates the anchor natively, and screen
   * readers announce each room as it is reached. When an Invites row is
   * showing it sits above the list: ArrowDown from the filter (or from
   * nothing focused) lands there first, and ArrowUp off the first room
   * lands there too. ArrowUp off Invites returns to the filter.
   *
   * The roved position is the focused row's index into `visible`, read off the
   * DOM, because only the windowed rows exist to be focused — stepping past the
   * window's edge scrolls the next row in rather than running out of links.
   */
  const moveFocus = (delta: number) => {
    const verificationRows = [
      ...document.querySelectorAll<HTMLButtonElement>(
        '[data-verification-row]',
      ),
    ]
    const invitesLink =
      document.querySelector<HTMLAnchorElement>('a.invites-link')
    const active = document.activeElement
    const verificationIndex =
      active instanceof HTMLElement
        ? verificationRows.findIndex((row) => row === active)
        : -1
    if (verificationIndex >= 0) {
      if (delta < 0) {
        if (verificationIndex === 0) {
          filterInput.current?.focus()
          return
        }
        verificationRows[verificationIndex - 1]?.focus()
        return
      }
      if (verificationIndex < verificationRows.length - 1) {
        verificationRows[verificationIndex + 1]?.focus()
        return
      }
      if (invitesLink !== null) {
        invitesLink.focus()
        return
      }
      if (visible.length > 0) {
        focusRow(0)
      }
      return
    }
    if (
      active instanceof HTMLElement &&
      active.classList.contains('invites-link')
    ) {
      if (delta < 0) {
        if (verificationRows.length > 0) {
          verificationRows[verificationRows.length - 1]?.focus()
          return
        }
        filterInput.current?.focus()
        return
      }
      if (visible.length > 0) {
        focusRow(0)
      }
      return
    }
    if (visible.length === 0) {
      if (delta > 0) {
        if (verificationRows.length > 0) {
          verificationRows[0]?.focus()
          return
        }
        invitesLink?.focus()
        return
      }
      if (invitesLink !== null) {
        invitesLink.focus()
        return
      }
      if (verificationRows.length > 0) {
        verificationRows[verificationRows.length - 1]?.focus()
      }
      return
    }
    const attribute =
      active instanceof HTMLElement && active.classList.contains('room-link')
        ? active.getAttribute('data-index')
        : null
    const current = attribute === null ? -1 : Number(attribute)
    if (current < 0 && delta > 0) {
      if (verificationRows.length > 0) {
        verificationRows[0]?.focus()
        return
      }
      if (invitesLink !== null) {
        invitesLink.focus()
        return
      }
    }
    if (current < 0 && invitesLink !== null) {
      invitesLink.focus()
      return
    }
    if (current === 0 && delta < 0) {
      if (invitesLink !== null) {
        invitesLink.focus()
        return
      }
      if (verificationRows.length > 0) {
        verificationRows[verificationRows.length - 1]?.focus()
        return
      }
      filterInput.current?.focus()
      return
    }
    const index =
      current < 0
        ? delta > 0
          ? 0
          : visible.length - 1
        : Math.min(Math.max(current + delta, 0), visible.length - 1)
    focusRow(index)
  }

  /** Hand the keyboard back to the open room's composer (the TUI's Esc). */
  const focusComposer = () => {
    composerFocus.value += 1
  }

  /**
   * A mouse click on a row. In the single-pane layout the clicked link goes
   * away with the list, and the shell lands focus on the room title instead
   * (ADR 0062, WCR-17) — so the composer must not take it, as it must not on a
   * touch tap. Where the list stays beside the room it does take it.
   *
   * Enter (`activateRoom`) is deliberately not gated on the layout: whoever
   * pressed it is already typing, so the composer is where they carry on, and
   * it takes focus back from the title.
   */
  const activateRoomByPointer = (room: RoomDto, path: string) => {
    if (window.matchMedia(SINGLE_PANE_QUERY).matches) {
      navigateToRoom(room, path)
      return
    }
    activateRoom(room, path)
  }

  const activateRoom = (room: RoomDto, path?: string) => {
    navigateToRoom(room, path ?? roomListPath(room))
    setTimeout(focusComposer)
  }

  /**
   * Jump to the room `delta` away from the open one, wrapping at the ends.
   *
   * Stepping from the composer leaves the keyboard in the composer: the user
   * was typing, and the room changing under them should not cost them the
   * caret. The composer is keyed by room id, so the new room mounts a fresh one
   * whose focus baseline starts at the current `composerFocus` — bumping before
   * the route lands would therefore be swallowed. Defer past the mount, the
   * same reason Ctrl-K defers.
   */
  const stepRoom = (delta: number) => {
    if (visible.length === 0) {
      return
    }
    const fromComposer =
      document.activeElement instanceof Element &&
      document.activeElement.closest('.composer') !== null
    const current = visible.findIndex(
      (room) => roomKey(room) === activeRoom.value,
    )
    const index =
      current < 0
        ? delta > 0
          ? 0
          : visible.length - 1
        : (current + delta + visible.length) % visible.length
    const room = visible[index]
    clearBadgeOnOpen(rooms, threadUnread, room)
    // The row may be outside the window; keep the highlighted room on screen.
    revealRow(index)
    location.route(
      `/${room.account_id}/rooms/${encodeURIComponent(room.room_id)}`,
    )
    if (fromComposer) {
      setTimeout(focusComposer)
    }
  }

  useShortcuts(
    {
      'mod+k': (event) => {
        event.preventDefault()
        settings.sidebarCollapsed.value = false
        if (
          layoutMode(location.path, awaitingFirstAccount(accountStore)) ===
          'utility'
        ) {
          location.route('/')
        }
        setFocusFilter(true)
      },
      // `mod+shift+r` is browser reload, so the filter cycle uses a nearby
      // browser-safe fallback chord instead.
      'mod+shift+y': (event) => {
        event.preventDefault()
        // The name filter is outside the cycle, as in the TUI (ADR 0042), so
        // cycling a category has to drop it.
        setNameQuery(null)
        settings.roomFilter.value = nextIn(
          ROOM_FILTERS,
          settings.roomFilter.value,
        )
      },
      'mod+shift+s': (event) => {
        event.preventDefault()
        settings.roomSort.value = nextIn(ROOM_SORTS, settings.roomSort.value)
      },
      // Independent of the category cycle and the name filter, so neither is
      // touched here.
      'mod+alt+f': (event) => {
        event.preventDefault()
        settings.favoritesFirst.value = !settings.favoritesFirst.value
      },
      'mod+arrowup': (event) => {
        if (isApplePlatform()) {
          return
        }
        event.preventDefault()
        stepRoom(-1)
      },
      'mod+arrowdown': (event) => {
        if (isApplePlatform()) {
          return
        }
        event.preventDefault()
        stepRoom(1)
      },
      'mod+alt+arrowup': (event) => {
        if (!isApplePlatform()) {
          return
        }
        event.preventDefault()
        stepRoom(-1)
      },
      'mod+alt+arrowdown': (event) => {
        if (!isApplePlatform()) {
          return
        }
        event.preventDefault()
        stepRoom(1)
      },
    },
    // Every chord here carries a modifier, so it is safe from the composer.
    { whileTyping: true },
  )
  useShortcuts({
    '+': (event) => {
      event.preventDefault()
      settings.sidebarCollapsed.value = false
      if (
        layoutMode(location.path, awaitingFirstAccount(accountStore)) ===
        'utility'
      ) {
        location.route('/')
      }
      setTimeout(() => {
        if (actionsMenu.current === null) {
          return
        }
        actionsMenu.current.open = true
        firstRoomAction.current?.focus()
      })
    },
  })

  /**
   * Arrow/Escape handling shared by the filter input and the room links.
   *
   * Bare arrows only. Modified arrows are reserved for platform text
   * navigation and room stepping, and this handler runs first (it is bound
   * below `document`), so claiming a modified arrow here would rove focus
   * instead and hide the chord from `useShortcuts`, which ignores a
   * defaultPrevented event.
   */
  const onListKeyDown = (event: KeyboardEvent) => {
    if (hasModifier(event)) {
      return
    }
    if (event.key === 'ArrowDown') {
      event.preventDefault()
      moveFocus(1)
    } else if (event.key === 'ArrowUp') {
      event.preventDefault()
      moveFocus(-1)
    } else if (event.key === 'Escape') {
      event.preventDefault()
      if (event.target === filterInput.current && nameFilterValue !== '') {
        setNameQuery(null)
        return
      }
      focusComposer()
    } else if (event.key === 'Enter') {
      // Return in the filter opens the top match (the only one, when the query
      // is narrow) and hands its composer the keyboard.
      if (event.target === filterInput.current && visible.length > 0) {
        event.preventDefault()
        activateRoom(visible[0])
        return
      }
      const active =
        event.target instanceof HTMLElement &&
        event.target.classList.contains('room-link')
          ? event.target
          : null
      if (active === null) {
        return
      }
      const index = Number(active.dataset.index)
      const room = Number.isInteger(index) ? visible[index] : undefined
      // The row's href is a URL, with the base; the router takes the app path.
      const path = appPathOf(active.getAttribute('href') ?? '')
      if (room === undefined || path === null) {
        return
      }
      event.preventDefault()
      activateRoom(room, path)
    }
  }
  return (
    <>
      <ErrorBanner error={rooms.error} />
      <ErrorBanner error={favourites.error} />
      <ErrorBanner error={markReadError} />
      {/* The menu opens from any row, so its error follows the scroll. */}
      {roomMenuError.value !== null && (
        <div class="room-menu-error">
          <ErrorBanner error={roomMenuError} />
        </div>
      )}
      {roomMenu !== null && menuRoom !== undefined && (
        <RoomMenu
          key={`${roomMenu.key}:${roomMenu.anchor.x}:${roomMenu.anchor.y}`}
          room={menuRoom}
          title={roomTitle(menuRoom, rooms.titles.value)}
          anchor={roomMenu.anchor}
          onClose={closeRoomMenu}
          onError={(message) => (roomMenuError.value = message)}
          onStatus={(message) => (roomMenuStatus.value = message)}
          onLeave={() =>
            setLeaving({
              room: menuRoom,
              title: roomTitle(menuRoom, rooms.titles.value),
              target: roomMenu,
            })
          }
        />
      )}
      {leaving !== null && (
        <LeaveRoomPrompt
          key={leaving.target.key}
          room={leaving.room}
          title={leaving.title}
          onClose={closeLeavePrompt}
        />
      )}
      {markingRead !== null && (
        <MarkRoomsReadDialog
          count={markingRead.length}
          // The Rooms menu beside the button is always there. When this runs
          // the button is too, even if this same render is about to remove it.
          restoreTo={() =>
            markReadConfirmed.current
              ? (actionsMenu.current?.querySelector('summary') ?? null)
              : markReadButton.current
          }
          onCancel={() => setMarkingRead(null)}
          onConfirm={() => void markShownRead(markingRead)}
          onDontAskAgain={() => (settings.confirmMarkShownRead.value = false)}
        />
      )}
      {/* Always here: a live region is only announced for a change to it, and
          it must outlast the menu that reports through it. */}
      <div class="visually-hidden" role="status">
        {roomMenuStatus}
      </div>

      <div class="room-controls">
        <div class="room-filter-row">
          {/* The chord cycles the group rather than activating any one chip, so
            `aria-keyshortcuts` belongs here and not on the buttons. */}
          <div
            class="filter-group"
            role="group"
            aria-label="Filter"
            aria-keyshortcuts={keyAria(KEYS.cycleFilter)}
          >
            {FILTERS.map(({ value, label, shortLabel }) => (
              <button
                key={value}
                type="button"
                aria-label={label}
                title={`Show ${label} — ${hint('cycle filters', KEYS.cycleFilter)}`}
                class={
                  nameQuery === null && settings.roomFilter.value === value
                    ? 'chip active'
                    : 'chip'
                }
                onClick={() => {
                  setNameQuery(null)
                  settings.roomFilter.value = value
                }}
              >
                {shortLabel}
              </button>
            ))}
          </div>
          <button
            type="button"
            aria-pressed={favoritesFirst}
            title={hint('Keep favs at top', KEYS.toggleFavorites)}
            aria-keyshortcuts={keyAria(KEYS.toggleFavorites)}
            class="favorites-toggle"
            onClick={() => (settings.favoritesFirst.value = !favoritesFirst)}
          >
            Favs
          </button>
        </div>
        <span class="name-filter-shell">
          <input
            ref={filterInput}
            class="name-filter"
            type="search"
            placeholder="Filter by name…"
            aria-label="Filter by name"
            title={hint('Filter rooms by name', KEYS.filterRooms)}
            aria-keyshortcuts={keyAria(KEYS.filterRooms)}
            value={nameFilterValue}
            onInput={(event) => setNameQuery(event.currentTarget.value)}
            onBlur={() => {
              if (nameQuery?.trim() === '') setNameQuery(null)
              settings.flush()
            }}
            onKeyDown={onListKeyDown}
          />
          {nameFilterValue !== '' && (
            <button
              type="button"
              class="name-filter-clear"
              aria-label="Clear room filter"
              title="Clear room filter"
              // Keep focus (and the on-screen keyboard) in the input: a tap
              // that blurs it first can reflow the sidebar under the finger
              // and drop the click.
              onMouseDown={(event) => event.preventDefault()}
              onClick={() => {
                setNameQuery(null)
                filterInput.current?.focus()
              }}
            >
              ×
            </button>
          )}
        </span>
        <div class="room-control-row">
          <button
            type="button"
            disabled={!favourites.canReorder.value}
            class={
              reordering ? 'room-reorder-toggle active' : 'room-reorder-toggle'
            }
            aria-pressed={reordering}
            title={hint(
              !favoritesFirst
                ? 'Enable Favs to reorder favorites'
                : favoritesByActivity
                  ? 'Favorites are sorted by recent activity (Settings → General → Rooms)'
                  : reordering
                    ? 'Done reordering favorites'
                    : 'Reorder favorites',
              KEYS.reorderFavorites,
            )}
            aria-label={
              reordering ? 'Done reordering favorites' : 'Reorder favorites'
            }
            aria-keyshortcuts={keyAria(KEYS.reorderFavorites)}
            onClick={favourites.toggleReordering}
          >
            {reordering ? 'Done' : 'Reorder'}
          </button>
          <label class="sort-select">
            <span class="room-sort-label" aria-hidden="true">
              Sort
            </span>
            <select
              aria-label="Sort"
              title={hint('Cycle sort order', KEYS.cycleSort)}
              aria-keyshortcuts={keyAria(KEYS.cycleSort)}
              value={settings.roomSort.value}
              onChange={(event) =>
                (settings.roomSort.value = event.currentTarget
                  .value as RoomSort)
              }
            >
              {SORTS.map(({ value, label }) => (
                <option key={value} value={value}>
                  {label}
                </option>
              ))}
            </select>
          </label>
          <div class="room-control-end">
            {unreadShown.length > 0 && (
              <button
                ref={markReadButton}
                type="button"
                class="room-mark-read"
                title="Mark shown rooms as read"
                aria-label="Mark shown rooms as read"
                onClick={() => {
                  if (!settings.confirmMarkShownRead.peek()) {
                    // The button is about to go, and would take the focus.
                    actionsMenu.current?.querySelector('summary')?.focus()
                    void markShownRead(unreadShown)
                    return
                  }
                  markReadConfirmed.current = false
                  setMarkingRead(unreadShown)
                }}
              >
                <svg viewBox="0 0 24 24" aria-hidden="true" focusable="false">
                  <path
                    d="m2 13 4.5 4.5L15 8m-4 8 1.5 1.5L22 8"
                    fill="none"
                    stroke="currentColor"
                    stroke-linecap="round"
                    stroke-linejoin="round"
                    stroke-width="2"
                  />
                </svg>
              </button>
            )}
            <details
              class="room-actions-menu"
              ref={actionsMenu}
              onToggle={(event) => setActionsMenuOpen(event.currentTarget.open)}
              onKeyDown={(event) => {
                if (event.key === 'Escape' && actionsMenu.current?.open) {
                  event.preventDefault()
                  actionsMenu.current.open = false
                }
              }}
            >
              <summary
                title={`Room actions (${keyLabel(KEYS.roomActions)}; ${SLASH_COMMAND.join}, ${SLASH_COMMAND.dm}, ${SLASH_COMMAND.create}, ${SLASH_COMMAND.find})`}
                aria-label="Rooms"
                aria-keyshortcuts={keyAria(KEYS.roomActions)}
              >
                <span class="room-actions-plus" aria-hidden="true" />
                <span class="room-actions-label">Rooms</span>
              </summary>
              <div class="room-actions-popover">
                <a ref={firstRoomAction} href={appUrl('/rooms/discover#join')}>
                  Join
                </a>
                <a href={appUrl('/rooms/dm#dm')}>DM</a>
                <a href={appUrl('/rooms/create#create')}>Create</a>
                <a href={appUrl('/rooms/discover#find')}>Find</a>
              </div>
            </details>
          </div>
        </div>
        {showAccountFilter && (
          <AccountSelect
            value={accountFilter}
            entries={activeAccountEntries}
            onChange={setAccountFilter}
          />
        )}
      </div>

      {selectedSpace !== null && (
        <div class="space-scope">
          <p class="space-scope-title">
            {selectedSpaceRoom === undefined
              ? 'Selected space'
              : roomTitle(selectedSpaceRoom, roomTitles)}
          </p>
          <div class="space-scope-actions">
            {/* Joined spaces are filtered out of the list below, so this is the
                only way to reach a space's own timeline, topic or leave
                action. */}
            {selectedSpaceRoom !== undefined && (
              <button
                type="button"
                class="ghost"
                onClick={() =>
                  navigateToRoom(
                    selectedSpaceRoom,
                    localRoomPath(
                      selectedSpaceRoom.account_id,
                      selectedSpaceRoom.room_id,
                      null,
                    ),
                  )
                }
              >
                Open space room
              </button>
            )}
            <button
              type="button"
              class="ghost"
              onClick={() => (spaces.selected.value = null)}
            >
              Show all rooms
            </button>
          </div>
          {spaceScope === 'loading' && (
            <p class="muted">Loading space rooms…</p>
          )}
          {spaceScopeError !== undefined && (
            <p class="error" role="alert">
              {spaceScopeError}{' '}
              <button
                type="button"
                class="ghost"
                onClick={() =>
                  selectedSpaceRoom !== undefined &&
                  spaces.refresh(selectedSpaceRoom)
                }
                disabled={selectedSpaceRoom === undefined}
              >
                Retry
              </button>
            </p>
          )}
        </div>
      )}

      {/* Restored rows are honest about being unconfirmed without behaving
          like a loading state: nothing is dimmed, disabled, or moved, because
          a cached list that flinches on every load is worse than the 1.3 s
          wait it replaces (ADR 0085 phase 2). `aria-live="polite"` lets a
          screen reader hear the update settle without interrupting. */}
      {verification.inbox.value.length > 0 && (
        <div class="verification-band">
          {verification.inbox.value.map((flow) => {
            const key = flowKey(flow)
            return (
              <VerificationCard
                key={key}
                flow={flow}
                title={flowLabels.title(flow)}
                account={flowLabels.account(flow)}
                onOpen={() => verification.open(key)}
                linkProps={{
                  'data-verification-row': true,
                  'data-verification-key': key,
                  onKeyDown: onListKeyDown,
                }}
              />
            )
          })}
        </div>
      )}
      {invites.count.value > 0 && (
        <a
          href={appUrl('/invites')}
          class="room-link invites-link"
          data-invites="true"
          aria-current={location.path === '/invites' ? 'page' : undefined}
          onKeyDown={onListKeyDown}
        >
          <span class="room-copy">
            <span class="room-title">
              <span class="room-title-main">
                <span class="room-name">Invites</span>
                <span
                  class="badge unread-count"
                  aria-label={`${invites.count.value} pending invites`}
                >
                  {invites.count.value}
                </span>
              </span>
            </span>
          </span>
        </a>
      )}

      {rooms.stale.value && (
        <p class="room-list-stale muted" aria-live="polite">
          Updating…
        </p>
      )}

      {rooms.loading.value ? (
        <p>Loading rooms…</p>
      ) : allRooms.length === 0 ? (
        <p>
          No rooms yet. Rooms appear once an account is added and its sync has
          stored events.
        </p>
      ) : visible.length === 0 ? (
        spaceScope === 'loading' || spaceScope === 'failed' ? null : (
          <p>No rooms match the current filter.</p>
        )
      ) : (
        <ul
          class={`room-list${listDragging ? ' room-list-dragging' : ''}${reordering ? ' reordering-rooms' : ''}`}
          ref={list}
          onKeyDown={onListKeyDown}
          style={{ paddingTop: `${padTop}px`, paddingBottom: `${padBottom}px` }}
        >
          {/* Rows are keyed siblings of one array. Wrapping each in a fragment
              to host the separator put the key on the fragment instead, so
              Preact matched rows by position and rebuilt the whole list on
              every re-sort rather than moving the nodes it already had. */}
          {visible.slice(start, end).map((room, offset) => {
            const index = start + offset
            return (
              <RoomRow
                key={roomKey(room)}
                room={room}
                index={index}
                // The rule between two rows belongs to the lower one. The first
                // room has the list's own border above it, and the first
                // unpinned and first low-priority rooms have separators.
                rule={
                  index > 0 &&
                  index !== favouriteCount &&
                  index !== lowPriorityStart
                }
                visibleKeys={visibleKeys}
                favouriteCount={favouriteCount}
                visibleLength={visible.length}
                reordering={reordering}
                canReorder={favourites.canReorder.value}
                listDragging={listDragging}
                dragSource={() => dragKey.current}
                onDragKey={(key) => {
                  dragKey.current = key
                  setListDragging(key !== null)
                }}
                onMoved={(key) => {
                  focusAfterMove.current = key
                }}
                accountLabel={
                  showAccountFilter && accountFilter === 'all'
                    ? labels.get(room.account_id)
                    : undefined
                }
                onNavigate={navigateToRoom}
                onPointerActivate={activateRoomByPointer}
                hold={hold}
                touchFirst={coarsePointer}
                menuOpen={roomMenu?.key === roomKey(room)}
                onMenu={(anchor, fromButton = false) => {
                  // So that copying a second link is a change too.
                  roomMenuStatus.value = ''
                  setRoomMenu({ key: roomKey(room), index, anchor, fromButton })
                }}
              />
            )
          })}
          {/* Out of flow, so every row keeps the same pitch no matter where the
              pinned section ends — the windowing math depends on that. */}
          {favouriteCount > 0 && favouriteCount < visible.length && (
            <li
              class="room-separator"
              role="separator"
              aria-label="unpinned rooms"
              style={{ top: `${favouriteCount * pitch}px` }}
              onDragOver={(event) => {
                if (dragKey.current !== null) {
                  event.preventDefault()
                }
              }}
              onDrop={(event) => {
                event.preventDefault()
                const source = dragKey.current
                dragKey.current = null
                setListDragging(false)
                if (source !== null) {
                  favourites.move(
                    source,
                    favouriteCount,
                    visibleKeys,
                    favouriteCount,
                  )
                }
              }}
            >
              {/* Every unpinned room is low priority, so the two boundaries
                  are one line and this one carries the label. */}
              {lowPriorityStart === favouriteCount && <LowPriorityLabel />}
            </li>
          )}
          {/* Not a drop target: dropping there would only unpin, which the
              favourite separator already offers. */}
          {lowPriorityStart > 0 &&
            lowPriorityStart < visible.length &&
            lowPriorityStart !== favouriteCount && (
              <li
                class="room-separator room-separator-low-priority"
                role="separator"
                aria-label="low priority rooms"
                style={{ top: `${lowPriorityStart * pitch}px` }}
              >
                <LowPriorityLabel />
              </li>
            )}
        </ul>
      )}
    </>
  )
}

/**
 * The line alone looked like any row rule. It is not read: the separator's
 * own `aria-label` already names the boundary.
 */
function LowPriorityLabel() {
  return (
    <span class="room-separator-label" aria-hidden="true">
      Low priority
    </span>
  )
}

/** The filtered and sorted rooms, optionally promoting favorites. */
function visibleRooms(
  allRooms: RoomDto[],
  context: {
    accountFilter: string
    nameQuery: string | null
    roomFilter: RoomFilter
    roomSort: RoomSort
    favoritesFirst: boolean
    favoritesByActivity: boolean
    pinnedRooms: readonly string[]
    roomTitles: ReadonlyMap<string, string>
    hasUnread: (room: RoomDto) => boolean
  },
): RoomDto[] {
  const {
    accountFilter,
    nameQuery,
    roomFilter,
    roomSort,
    favoritesFirst,
    favoritesByActivity,
    pinnedRooms,
    roomTitles,
    hasUnread,
  } = context
  const title = (room: RoomDto) => roomTitle(room, roomTitles)
  const filter: ActiveFilter =
    nameQuery !== null
      ? { kind: 'name', query: nameQuery }
      : { kind: roomFilter }

  const scoped =
    accountFilter === 'all'
      ? allRooms
      : allRooms.filter((room) => room.account_id === accountFilter)
  // `unreadKeys` rather than per-room counts: this runs in the list's own
  // render, and subscribing it to every room's count would put a full
  // filter+sort behind every incoming message. The set changes only when a
  // room crosses 0 ↔ unread, which is exactly when this filter's output can.
  const filtered = filterRooms(scoped, filter, {
    hasUnread: (_key, room) => hasUnread(room),
    title,
  })
  return sortRooms(
    filtered,
    pinnedRooms,
    roomSort,
    title,
    favoritesFirst,
    favoritesByActivity,
  )
}

/**
 * One row: the name on its own line above a muted account/activity line. The
 * two were side by side until the sidebar shrank them — a nowrap `.room-meta`
 * cannot give up any width, so the name absorbed the whole shortfall and was
 * clipped to nothing once a second account put a user id in the meta.
 */
/** A row's app path (ADR 0144 § 4); its link is `appUrl` of this. */
function roomListPath(room: RoomDto): string {
  return `/${room.account_id}/rooms/${encodeURIComponent(room.room_id)}`
}

function RoomRow({
  room,
  accountLabel,
  index,
  rule,
  visibleKeys,
  favouriteCount,
  visibleLength,
  reordering,
  canReorder,
  listDragging,
  dragSource,
  onDragKey,
  onMoved,
  onNavigate,
  onPointerActivate,
  hold,
  touchFirst,
  menuOpen,
  onMenu,
}: {
  room: RoomDto
  /** The account to attribute this row to, or `undefined` to omit it. */
  accountLabel?: string
  /** Position in the full filtered list — the handle arrow-key roving uses. */
  index: number
  /** Draw the hairline above this row (see the caller). */
  rule: boolean
  visibleKeys: readonly string[]
  favouriteCount: number
  visibleLength: number
  reordering: boolean
  canReorder: boolean
  listDragging: boolean
  dragSource: () => string | null
  onDragKey: (key: string | null) => void
  onMoved: (key: string) => void
  /**
   * A touch tap on the row: navigate, leaving focus alone. Touch scroll
   * gestures stay the browser's.
   */
  onNavigate: (room: RoomDto, path: string) => void
  /**
   * A mouse click on the row: navigate, then hand the keyboard to the new
   * room's composer. Touch taps keep `onNavigate`, which leaves focus alone so
   * the soft keyboard does not open over a room the user only meant to read.
   */
  onPointerActivate: (room: RoomDto, path: string) => void
  /** The list's one touch hold, which opens the held row's menu. */
  hold: TouchHold
  /** Touch is the primary input, so a hold is for the menu, not a drag. */
  touchFirst: boolean
  menuOpen: boolean
  /** Open this row's menu at `anchor`, from the row or from its button. */
  onMenu: (anchor: MenuAnchor, fromButton?: boolean) => void
}) {
  const { rooms, settings, favourites, activeRoom, threadUnread } =
    useServices()
  const key = roomKey(room)
  const pinned = isFavourite(room) || settings.pinnedRooms.value.includes(key)
  // Reads this room's own count signal, so a count update elsewhere leaves
  // this row alone.
  const count = rooms.unreadCount(key)
  const messages = rooms.unreadMessageCount(key)
  // Computed, so a thread in another room leaves this row alone too.
  const hasUnreadThread = useComputed(() =>
    threadUnread.roomKeys.value.has(key),
  ).value
  // Any unread message bolds the row. Only a room with nothing to badge gets
  // the activity dot in the badge's place: a muted one (issue #1310), or one
  // whose receipt passed a thread reply that nobody opened (#1766).
  const unread = count > 0 || messages > 0 || hasUnreadThread
  const activity = unread && count === 0
  const title = roomTitle(room, rooms.titles.value)
  const path = roomListPath(room)
  // A touch hold is the browser's drag gesture too. It opens the menu, so on a
  // touch device a row drags only in reorder mode, and never as a bare link.
  // Where a mouse is the primary pointer the row stays draggable, and
  // `onDragStart` refuses the drags a finger starts.
  const draggable =
    touchFirst && !reordering ? false : canReorder ? true : undefined
  const setRoomLink = useCallback(
    (link: HTMLAnchorElement | null) => {
      // Preact clears the reflected boolean property to false when this
      // prop disappears. Remove its attribute to restore native link drag.
      if (draggable === undefined) link?.removeAttribute('draggable')
    },
    [draggable],
  )
  const lastPointer = useRef('')
  /** The finger whose hold opened the menu, until it lifts. */
  const heldPointer = useRef<number | null>(null)
  const menuWasOpen = useRef(false)
  const suppressNextClick = useRef(false)
  const suppressClickTimer = useRef<number | null>(null)
  const touchTap = useRef<{
    pointerId: number
    startX: number
    startY: number
    moved: boolean
  } | null>(null)
  /**
   * When the last touch on this row ended as a tap, so the `click` that
   * follows it opens the room as a touch tap rather than as a mouse click.
   */
  const touchTapAt = useRef<number | null>(null)
  const previewEnabled = settings.previewRoom.value
  const preview = previewEnabled ? rooms.preview(key) : undefined
  /** The room the user is reading. `aria-current` is both the state and the CSS hook. */
  const open = activeRoom.value === key

  const suppressSyntheticClick = () => {
    suppressNextClick.current = true
    if (suppressClickTimer.current !== null) {
      window.clearTimeout(suppressClickTimer.current)
    }
    suppressClickTimer.current = window.setTimeout(() => {
      suppressNextClick.current = false
      suppressClickTimer.current = null
    }, 700)
  }

  const clearSyntheticClickSuppression = () => {
    suppressNextClick.current = false
    if (suppressClickTimer.current !== null) {
      window.clearTimeout(suppressClickTimer.current)
      suppressClickTimer.current = null
    }
  }

  useEffect(
    () => () => {
      if (suppressClickTimer.current !== null) {
        window.clearTimeout(suppressClickTimer.current)
      }
    },
    [],
  )

  useEffect(() => {
    if (previewEnabled) {
      perfMark('room-row:hydrate-preview', { key })
      rooms.hydratePreview(room)
    }
  }, [key, previewEnabled, rooms, room])
  const showPreview = previewEnabled && preview !== undefined
  // Per rendered row, like the preview: the list is windowed, so this asks
  // for the DMs on screen rather than every DM in the account (issue #992).
  // The cleanup drops the read if it has not started when the row scrolls
  // away.
  useEffect(() => rooms.hydrateDmAvatar(room), [rooms, room])

  const moveBy = (toIndex: number, debounce: boolean) => {
    favourites.move(key, toIndex, visibleKeys, favouriteCount, {
      debounce,
    })
    onMoved(key)
  }

  return (
    <li
      class={rule ? 'room-row rule' : 'room-row'}
      onDragOver={(event) => {
        if (listDragging) {
          event.preventDefault()
        }
      }}
      onDrop={(event) => {
        if (!listDragging) return
        event.preventDefault()
        // The list remembers the dragged room. The drop's own text is not
        // reliable: Android's WebView replaces the key `dragstart` sets with
        // the link's text and URL, which matches no room.
        const source = dragSource()
        onDragKey(null)
        if (source !== null) {
          favourites.move(source, index, visibleKeys, favouriteCount)
        }
      }}
    >
      <a
        href={appUrl(path)}
        class={`room-link${unread ? ' room-unread' : ''}${menuOpen ? ' menu-open' : ''}`}
        draggable={draggable}
        ref={setRoomLink}
        data-index={index}
        data-room-key={key}
        onDragStart={(event) => {
          if (!reordering && lastPointer.current === 'touch') {
            event.preventDefault()
            return
          }
          if (!canReorder) return
          onDragKey(key)
          // Firefox starts no drag unless `dragstart` sets data. The drop
          // ignores it and uses the key held above.
          event.dataTransfer?.setData('text/plain', key)
          if (event.dataTransfer !== null) {
            event.dataTransfer.effectAllowed = 'move'
          }
        }}
        onDragEnd={() => onDragKey(null)}
        onContextMenu={(event) => {
          if (
            lastPointer.current === 'touch' ||
            ('pointerType' in event && event.pointerType === 'touch')
          ) {
            // Android's own long-press menu. The hold opens ours.
            if (!reordering) event.preventDefault()
            return
          }
          event.preventDefault()
          onMenu({ x: event.clientX, y: event.clientY })
        }}
        onKeyDown={(event) => {
          if (KEYS.contextMenu.chords.includes(chordOf(event))) {
            event.preventDefault()
            const rect = event.currentTarget.getBoundingClientRect()
            onMenu({ x: rect.left, y: rect.bottom, above: rect.top })
            return
          }
          if (!canReorder) return
          if (!event.altKey || event.ctrlKey || event.metaKey) {
            return
          }
          if (event.key !== 'ArrowUp' && event.key !== 'ArrowDown') {
            return
          }
          event.preventDefault()
          moveBy(index + (event.key === 'ArrowUp' ? -1 : 1), true)
        }}
        aria-current={open ? 'page' : undefined}
        aria-keyshortcuts={keyAria(KEYS.contextMenu)}
        onPointerDown={(pointerEvent) => {
          lastPointer.current = pointerEvent.pointerType
          heldPointer.current = null
          touchTapAt.current = null
          if (pointerEvent.pointerType === 'mouse') {
            return
          }
          touchTap.current = {
            pointerId: pointerEvent.pointerId,
            startX: pointerEvent.clientX,
            startY: pointerEvent.clientY,
            moved: false,
          }
          hold.clear()
          if (reordering) return
          const link = pointerEvent.currentTarget
          const { pointerId, clientX } = pointerEvent
          hold.start(pointerEvent, () => {
            // Reorder mode can begin during the hold, by keyboard or by a
            // second pointer.
            if (!link.isConnected || favourites.reordering.peek()) return
            touchTap.current = null
            heldPointer.current = pointerId
            const rect = link.getBoundingClientRect()
            onMenu({
              x: clientX,
              y: rect.bottom,
              above: rect.top,
              touch: true,
            })
          })
        }}
        onPointerMove={(pointerEvent) => {
          hold.move(pointerEvent)
          const tap = touchTap.current
          if (
            tap === null ||
            tap.pointerId !== pointerEvent.pointerId ||
            tap.moved
          ) {
            return
          }
          const dx = pointerEvent.clientX - tap.startX
          const dy = pointerEvent.clientY - tap.startY
          if (Math.hypot(dx, dy) > TOUCH_TAP_SLOP_PX) {
            tap.moved = true
            suppressSyntheticClick()
          }
        }}
        onPointerCancel={(pointerEvent) => {
          hold.end(pointerEvent)
          heldPointer.current = null
          touchTap.current = null
          suppressSyntheticClick()
        }}
        onPointerUp={(pointerEvent) => {
          hold.end(pointerEvent)
          if (heldPointer.current === pointerEvent.pointerId) {
            // The click that ends a hold must not open the room.
            heldPointer.current = null
            suppressSyntheticClick()
            return
          }
          const tap = touchTap.current
          touchTap.current = null
          if (
            pointerEvent.pointerType === 'mouse' ||
            tap === null ||
            tap.pointerId !== pointerEvent.pointerId
          ) {
            return
          }
          const dx = pointerEvent.clientX - tap.startX
          const dy = pointerEvent.clientY - tap.startY
          if (tap.moved || Math.hypot(dx, dy) > TOUCH_TAP_SLOP_PX) {
            suppressSyntheticClick()
            return
          }
          // The tap's `click` opens the room. Opening it here, on `pointerup`,
          // swapped the list for the room before that click arrived, and
          // Android's WebView hit-tests a tap's click when it dispatches it:
          // it landed on whatever the room put under the finger, often a link
          // preview card, which opened its URL. A `preventDefault` here does
          // not stop that click; only `touchend`'s would.
          touchTapAt.current = pointerEvent.timeStamp
        }}
        onClickCapture={(click) => {
          if (!suppressNextClick.current) {
            return
          }
          click.preventDefault()
          click.stopPropagation()
          clearSyntheticClickSuppression()
        }}
        onClick={(click) => {
          if (suppressNextClick.current) {
            click.preventDefault()
            clearSyntheticClickSuppression()
            return
          }
          const tappedAt = touchTapAt.current
          touchTapAt.current = null
          if (!hasModifier(click)) {
            click.preventDefault()
            click.stopPropagation()
            // A tap's click carries `detail` 1 (measured in Chromium and
            // WebKit). A click with none came from no pointer, such as a
            // screen reader's activation, so a tap whose own click never
            // arrived must not claim it.
            if (
              tappedAt !== null &&
              click.detail > 0 &&
              click.timeStamp - tappedAt < TOUCH_TAP_CLICK_WINDOW_MS
            ) {
              onNavigate(room, path)
            } else {
              onPointerActivate(room, path)
            }
            return
          }
          clearBadgeOnOpen(rooms, threadUnread, room)
        }}
      >
        <RoomAvatar
          accountId={room.account_id}
          mxcUrl={roomListAvatarUrl(room, rooms.dmAvatar(key))}
          title={title}
          color={roomAvatarColor(key)}
        />
        <span class="room-copy">
          <span class="room-title">
            <span class="room-title-main">
              {/* The name needs its own box: `text-overflow` ellipsizes a block's
                inline content, never a flex item, so the badges cannot share it. */}
              <span class="room-name">{title}</span>
              <RoomNotificationGlyph room={room} />
              {isLikelyDm(room) && <span class="badge dm">DM</span>}
              {count > 0 && (
                <span class="badge unread-count" aria-label={`${count} unread`}>
                  {count}
                </span>
              )}
              {activity && (
                <span
                  class="room-activity-dot"
                  role="img"
                  aria-label={messages > 0 ? 'new messages' : 'unread thread'}
                />
              )}
            </span>
            {showPreview && (
              <span class="room-title-meta muted">
                {accountLabel !== undefined && <>{accountLabel} · </>}
                {relativeTime(room.last_activity_ts)}
              </span>
            )}
          </span>
          {showPreview ? (
            <span class="room-preview muted">
              {preview.senderDisplay}: {preview.body}
            </span>
          ) : (
            <span class="room-meta muted">
              {accountLabel !== undefined && <>{accountLabel} · </>}
              {relativeTime(room.last_activity_ts)}
            </span>
          )}
        </span>
      </a>
      {/* Hidden by CSS until the row is hovered or focused. On touch, where a
          hold opens the same menu, it is for screen readers, which find it by
          swiping, and for an attached keyboard. */}
      {!reordering && (
        <button
          type="button"
          class="ghost room-menu-button"
          aria-haspopup="menu"
          aria-expanded={menuOpen}
          aria-label={`Actions for ${title}`}
          title={hint('Room actions', KEYS.contextMenu)}
          // An open menu closes on this press, before the click arrives, so
          // the click must know not to open it again.
          onPointerDown={() => (menuWasOpen.current = menuOpen)}
          onClick={(event) => {
            const wasOpen = menuWasOpen.current
            menuWasOpen.current = false
            if (wasOpen && event.detail > 0) return
            const rect = event.currentTarget.getBoundingClientRect()
            onMenu({ x: rect.left, y: rect.bottom, above: rect.top }, true)
          }}
        >
          <span aria-hidden="true">⋯</span>
        </button>
      )}
      {reordering && (
        <span class="room-reorder">
          <button
            type="button"
            class="ghost room-move"
            disabled={index === 0}
            aria-label={`Move ${title} up`}
            title={`Move ${title} up`}
            onClick={() => moveBy(index - 1, false)}
          >
            ▲
          </button>
          <button
            type="button"
            class="ghost room-move"
            disabled={index === visibleLength - 1}
            aria-label={`Move ${title} down`}
            title={`Move ${title} down`}
            onClick={() => moveBy(index + 1, false)}
          >
            ▼
          </button>
        </span>
      )}
      <button
        type="button"
        class="ghost pin"
        aria-pressed={pinned}
        aria-label={
          pinned
            ? `Unpin ${title}`
            : canReorder
              ? `Pin ${title} to top`
              : `Add ${title} to favorites`
        }
        title={
          pinned ? 'Unpin' : canReorder ? 'Pin to top' : 'Add to favorites'
        }
        onClick={() => (pinned ? favourites.unpin(key) : favourites.pin(key))}
      >
        {pinned ? '★' : '☆'}
      </button>
    </li>
  )
}

/**
 * A component of its own so the per-room unread subscriptions it needs live
 * here: reading counts in `RoomList` would re-render the whole list for an
 * event in one room (see the single-row render test).
 */
function AccountSelect({
  value,
  entries,
  onChange,
}: {
  value: string
  entries: ReadonlyArray<readonly [string, string]>
  onChange: (value: string) => void
}) {
  const { rooms } = useServices()
  // Unread notifications per account, over every room the account is in; the
  // total is what "All accounts" covers.
  const byAccount = new Map<string, number>()
  let total = 0
  for (const room of rooms.rooms.value) {
    if (!entries.some(([id]) => id === room.account_id)) continue
    const count = rooms.unreadCount(roomKey(room))
    byAccount.set(
      room.account_id,
      (byAccount.get(room.account_id) ?? 0) + count,
    )
    total += count
  }
  const label = (text: string, count: number) =>
    count > 0 ? `${text} (${count} unread)` : text
  // With one account selected, the others' unread would otherwise be invisible.
  // "All accounts" already covers everything, so it never flags. A value that
  // names no listed account (the filter resets a render later) flags nothing.
  const elsewhere =
    value !== 'all' && entries.some(([id]) => id === value)
      ? total - (byAccount.get(value) ?? 0)
      : 0
  const selectId = useId()
  const badgeId = `${selectId}-elsewhere`
  const others = entries.length - 1 === 1 ? 'account' : 'accounts'
  const elsewhereText = `${elsewhere} unread in other ${others}`
  // The badge sits beside the caption, not inside the <label>, so the select's
  // accessible name stays "Account"; `aria-describedby` announces the count.
  return (
    <span class="sort-select account-select">
      <label for={selectId}>Account</label>
      {elsewhere > 0 && (
        <span
          id={badgeId}
          class="badge unread-count account-unread-elsewhere"
          role="img"
          aria-label={elsewhereText}
          title={elsewhereText}
        >
          {elsewhere > 99 ? '99+' : elsewhere}
        </span>
      )}
      <select
        id={selectId}
        aria-describedby={elsewhere > 0 ? badgeId : undefined}
        class={elsewhere > 0 ? 'has-unread-elsewhere' : undefined}
        value={value}
        onChange={(event) => onChange(event.currentTarget.value)}
      >
        <option value="all">{label('All accounts', total)}</option>
        {entries.map(([id, userId]) => (
          <option key={id} value={id}>
            {label(userId, byAccount.get(id) ?? 0)}
          </option>
        ))}
      </select>
    </span>
  )
}
