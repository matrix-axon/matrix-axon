import type { ComponentChildren } from 'preact'
import { useEffect, useRef, useState } from 'preact/hooks'
import { notificationSettingsChanged } from '../api/frames'
import { copyText } from '../copy-text'
import { matrixToRoomLink } from '../matrix-to'
import { useServices } from '../services'
import { markRoomReadMessage } from '../stores/mark-read'
import {
  isLikelyDm,
  roomKey,
  roomPlacement,
  type RoomDto,
} from '../stores/room-list'
import type { RoomNotificationResult } from '../stores/room-notification-mode'
import {
  ContextMenu,
  type MenuAnchor,
  type MenuCloseReason,
} from './ContextMenu'

/** How long "Link copied" shows before the menu closes. */
const COPIED_VISIBLE_MS = 900

/**
 * A room row's menu (ADR 0145 § 5): the settings Room Information and the
 * slash commands also write, marking the room read (ADR 0153), a matrix.to link
 * to it, and leaving it.
 *
 * A toggle closes the menu at once and the row shows the result. Favorite and
 * low priority are optimistic and report a failure through the favourites
 * store; mute and direct message wait for the server, so theirs goes to
 * `onError`, which outlives the menu.
 */
export function RoomMenu({
  room,
  title,
  anchor,
  onClose,
  onLeave,
  onError,
  onStatus,
}: {
  room: RoomDto
  title: string
  anchor: MenuAnchor
  onClose: (reason: MenuCloseReason) => void
  /** Ask whether to leave. The menu has closed, so the caller asks. */
  onLeave: () => void
  onError: (message: string | null) => void
  /**
   * Say `message` to a screen reader. The region is the caller's: a menu
   * item's content is presentational, and the menu closes too soon.
   */
  onStatus: (message: string) => void
}) {
  const { favourites, live, markRead, roomNotificationMode, rooms, settings } =
    useServices()
  const { account_id: accountId, room_id: roomId } = room
  const key = roomKey(room)
  const placement = roomPlacement(room, settings.pinnedRooms.value)
  const favourite = placement === 'favourite'
  const lowPriority = placement === 'low_priority'
  const direct = isLikelyDm(room)

  // The list carries the mode, except from a server older than v0.3.12 or one
  // that has not captured this room yet. Then the menu asks for it, and Mute
  // waits for the answer: a guess would mute a muted room again. A change made
  // elsewhere, or a reconnect that may have missed one, asks again. A listed
  // mode needs neither, because the list re-reads itself on both.
  const listed = room.notification_mode ?? null
  const [asked, setAsked] = useState<RoomNotificationResult | null>(null)
  const [changes, setChanges] = useState(0)
  const reconnects = live.reconnects.value
  useEffect(() => {
    if (listed !== null) return
    return live.subscribe((frame) => {
      if (notificationSettingsChanged(frame) && frame.accountId === accountId)
        setChanges((count) => count + 1)
    })
  }, [live, accountId, listed])
  useEffect(() => {
    if (listed !== null) return
    let open = true
    setAsked(null)
    void roomNotificationMode.read(accountId, roomId).then((result) => {
      if (open) setAsked(result)
    })
    return () => {
      open = false
    }
  }, [roomNotificationMode, accountId, roomId, listed, changes, reconnects])
  const mode = listed ?? (asked?.ok === true ? asked.value.mode : null)
  const muted = mode === 'mute'

  const report = async (
    write: Promise<{ ok: true } | { ok: false; message: string }>,
  ) => {
    onError(null)
    const result = await write
    if (!result.ok) onError(`${title}: ${result.message}`)
  }

  const markRoomRead = async () => {
    onClose('done')
    onError(null)
    // Emptied, so that marking the same room again is announced again.
    onStatus('')
    const result = await markRead.markRoomRead(room)
    if (result === null) return
    const { text, failed } = markRoomReadMessage(result, title)
    if (failed) onError(text)
    else onStatus(text)
  }

  const [copied, setCopied] = useState<'idle' | 'copied' | 'failed'>('idle')
  const closeTimer = useRef<number | null>(null)
  const mounted = useRef(true)
  useEffect(
    () => () => {
      mounted.current = false
      if (closeTimer.current !== null) window.clearTimeout(closeTimer.current)
    },
    [],
  )
  const copyLink = async () => {
    const ok = await copyText(matrixToRoomLink(room), 'room-link-click')
    if (!mounted.current) return
    setCopied(ok ? 'copied' : 'failed')
    onStatus(ok ? 'Link copied' : 'Could not copy link')
    if (closeTimer.current !== null) window.clearTimeout(closeTimer.current)
    closeTimer.current = ok
      ? window.setTimeout(() => onClose('done'), COPIED_VISIBLE_MS)
      : null
  }

  return (
    <ContextMenu
      label={`Actions for ${title}`}
      anchor={anchor}
      onClose={onClose}
    >
      <MenuToggle
        icon={MUTE_ICON}
        checked={mode === null ? 'mixed' : muted}
        waiting={mode === null && asked === null}
        onToggle={() => {
          if (mode === null) {
            // The read failed, so there is no telling which way to toggle.
            // Opening the menu again reads again.
            if (asked?.ok === false) onError(`${title}: ${asked.message}`)
            onClose('done')
            return
          }
          // Unmuting returns the room to the account default, as `/unmute`
          // does.
          void report(
            roomNotificationMode.set(
              accountId,
              roomId,
              muted ? 'default' : 'mute',
            ),
          )
          onClose('done')
        }}
      >
        Mute
      </MenuToggle>
      <MenuToggle
        icon={FAVORITE_ICON}
        checked={favourite}
        onToggle={() => {
          if (favourite) favourites.unpin(key)
          else favourites.pin(key)
          onClose('done')
        }}
      >
        Favorite
      </MenuToggle>
      <MenuToggle
        icon={LOW_PRIORITY_ICON}
        checked={lowPriority}
        onToggle={() => {
          favourites.setLowPriority(key, !lowPriority)
          onClose('done')
        }}
      >
        Low priority
      </MenuToggle>
      <MenuToggle
        icon={DIRECT_ICON}
        checked={direct}
        onToggle={() => {
          void report(rooms.setDirect(accountId, roomId, !direct))
          onClose('done')
        }}
      >
        Direct message
      </MenuToggle>
      <div class="room-menu-separator" role="separator" />
      <button
        type="button"
        class="ghost room-menu-item"
        role="menuitem"
        // Not from a cached list, whose counts may stand for many messages the
        // user has not been told about (ADR 0153).
        aria-disabled={rooms.confirmed.value ? undefined : 'true'}
        onClick={rooms.confirmed.value ? () => void markRoomRead() : undefined}
      >
        <MenuIcon>{MARK_READ_ICON}</MenuIcon>
        <span class="room-menu-label">Mark read</span>
      </button>
      <button
        type="button"
        class="ghost room-menu-item"
        role="menuitem"
        onClick={() => void copyLink()}
      >
        <MenuIcon>{LINK_ICON}</MenuIcon>
        <span class="room-menu-label">
          {copied === 'copied'
            ? 'Link copied'
            : copied === 'failed'
              ? 'Could not copy link'
              : 'Copy link'}
        </span>
      </button>
      <div class="room-menu-separator" role="separator" />
      <button
        type="button"
        class="ghost room-menu-item room-menu-leave"
        role="menuitem"
        onClick={() => {
          onClose('done')
          onLeave()
        }}
      >
        <MenuIcon>{LEAVE_ICON}</MenuIcon>
        <span class="room-menu-label">Leave room</span>
      </button>
    </ContextMenu>
  )
}

function MenuToggle({
  icon,
  checked,
  waiting = false,
  onToggle,
  children,
}: {
  icon: ComponentChildren
  /** `mixed` while the current state is unknown. */
  checked: boolean | 'mixed'
  /**
   * The current state is still being read, so the item does nothing yet. It
   * keeps its place in the arrow-key order, which `disabled` would not.
   */
  waiting?: boolean
  onToggle: () => void
  children: ComponentChildren
}) {
  return (
    <button
      type="button"
      class="ghost room-menu-item"
      role="menuitemcheckbox"
      aria-checked={checked}
      aria-disabled={waiting ? 'true' : undefined}
      onClick={waiting ? undefined : onToggle}
    >
      <MenuIcon>{icon}</MenuIcon>
      <span class="room-menu-label">{children}</span>
      <span class="room-menu-check" aria-hidden="true">
        {checked === true ? '✓' : ''}
      </span>
    </button>
  )
}

function MenuIcon({ children }: { children: ComponentChildren }) {
  return (
    <svg
      class="room-menu-icon"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="2"
      stroke-linecap="round"
      stroke-linejoin="round"
      aria-hidden="true"
      focusable="false"
    >
      {children}
    </svg>
  )
}

/** The struck-through bell a muted row shows. */
const MUTE_ICON = (
  <>
    <path d="M6 16v-5a6 6 0 1 1 12 0v5l2 2H4l2-2Z" />
    <path d="M10 20a2 2 0 0 0 4 0" />
    <path d="M3 3l18 18" />
  </>
)
const FAVORITE_ICON = (
  <path d="m12 3 2.8 5.7 6.2.9-4.5 4.4 1.1 6.2-5.6-2.9-5.6 2.9 1.1-6.2L3 9.6l6.2-.9Z" />
)
const LOW_PRIORITY_ICON = (
  <>
    <path d="M12 3v12" />
    <path d="m7 10 5 5 5-5" />
    <path d="M5 21h14" />
  </>
)
const DIRECT_ICON = (
  <>
    <circle cx="12" cy="8" r="4" />
    <path d="M4 21a8 8 0 0 1 16 0" />
  </>
)
/** Two ticks. */
const MARK_READ_ICON = (
  <>
    <path d="m2 13 5 5L18 7" />
    <path d="m12.5 17 1 1L22 9.5" />
  </>
)
const LINK_ICON = (
  <>
    <path d="M10 13a5 5 0 0 0 7.5.5l3-3a5 5 0 0 0-7-7l-1.8 1.7" />
    <path d="M14 11a5 5 0 0 0-7.5-.5l-3 3a5 5 0 0 0 7 7l1.7-1.7" />
  </>
)

/** An arrow going out of a door. */
const LEAVE_ICON = (
  <>
    <path d="M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4" />
    <path d="m16 17 5-5-5-5" />
    <path d="M21 12H9" />
  </>
)
