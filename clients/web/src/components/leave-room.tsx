import { useEffect, useMemo, useState } from 'preact/hooks'
import { useServices } from '../services'
import { useShortcuts } from '../shortcuts'
import type { MemberDto, RoomDto } from '../stores/room-list'
import { BodyPortal } from './BodyPortal'
import { useModalFocus } from './use-modal-focus'

/** Whether nobody but `ownUserId` is joined, so nobody could invite them back. */
export function isOnlyJoinedMember(
  members: Iterable<MemberDto>,
  ownUserId: string,
): boolean {
  let joinedOwn = false
  for (const member of members) {
    if (member.membership !== 'join') continue
    if (member.user_id !== ownUserId) return false
    joinedOwn = true
  }
  return joinedOwn
}

/**
 * The confirmation every way of leaving a room shares: Room Information, the
 * room list's menu, and `/leave` for the last joined member.
 *
 * It is this app's own dialog, never `window.confirm`: the packaged apps
 * (Android aside) replace that with a call the shell does not permit, which
 * rejects without asking anything.
 */
export function LeaveRoomDialog({
  roomTitle,
  onlyJoinedMember,
  busy = false,
  error = null,
  notice = null,
  onCancel,
  onConfirm,
}: {
  roomTitle: string
  /** `null` until known. The room cannot be left before then. */
  onlyJoinedMember: boolean | null
  busy?: boolean
  error?: string | null
  /** Replaces the question once there is nothing left to confirm. */
  notice?: string | null
  onCancel: () => void
  onConfirm: () => void
}) {
  const { containerRef } = useModalFocus<HTMLDivElement>()
  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        onCancel()
      },
    },
    { whileTyping: true, capture: true },
  )
  return (
    <BodyPortal>
      <div
        ref={containerRef}
        class="overlay"
        role="dialog"
        aria-modal="true"
        aria-label={`Leave ${roomTitle}`}
      >
        <div class="overlay-panel leave-room-dialog">
          <h2>Leave {roomTitle}?</h2>
          {notice !== null ? (
            <p role="status">{notice}</p>
          ) : (
            <p>
              {onlyJoinedMember === null
                ? 'Checking who else is in this room…'
                : onlyJoinedMember
                  ? 'You are the only joined member in this room. If you leave, there may be no one left to invite you back.'
                  : 'You will stop receiving messages from this room. You may need another invite to return.'}
            </p>
          )}
          {error !== null && (
            <p class="error" role="alert">
              {error}
            </p>
          )}
          <div class="dialog-actions">
            <button
              type="button"
              class="ghost"
              disabled={busy}
              onClick={onCancel}
            >
              {notice === null ? 'Cancel' : 'Close'}
            </button>
            {notice === null && (
              <button
                type="button"
                class="danger"
                disabled={busy || onlyJoinedMember === null}
                onClick={onConfirm}
              >
                {busy ? 'Leaving…' : 'Leave room'}
              </button>
            )}
          </div>
        </div>
      </div>
    </BodyPortal>
  )
}

/**
 * `LeaveRoomDialog` for a room that need not be open, from the room list's
 * menu. It checks the member list, leaves, and reports failures itself.
 */
export function LeaveRoomPrompt({
  room,
  title,
  onClose,
}: {
  room: RoomDto
  title: string
  onClose: (left: boolean) => void
}) {
  const { memberStores, rooms } = useServices()
  const {
    account_id: accountId,
    room_id: roomId,
    account_user_id: ownUserId,
  } = room
  const members = useMemo(
    () => memberStores.acquire(accountId, roomId),
    [memberStores, accountId, roomId],
  )
  const [onlyJoinedMember, setOnlyJoinedMember] = useState<boolean | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)

  useEffect(() => {
    let open = true
    void members.refresh().then(() => {
      if (!open) return
      const failure = members.error.peek()
      if (failure !== null) {
        setError(`Could not refresh room members: ${failure}`)
        return
      }
      setOnlyJoinedMember(
        isOnlyJoinedMember(members.members.peek().values(), ownUserId),
      )
    })
    return () => {
      open = false
    }
  }, [members, ownUserId])

  const leave = async () => {
    setError(null)
    setBusy(true)
    const result = await rooms.leaveRoom(accountId, roomId)
    setBusy(false)
    if (result.ok) {
      onClose(true)
    } else if (result.pending === true) {
      // Still running on the homeserver (ADR 0121 step 4), so not a failure.
      setNotice(result.message)
    } else {
      setError(`Could not leave room: ${result.message}`)
    }
  }

  return (
    <LeaveRoomDialog
      roomTitle={title}
      onlyJoinedMember={onlyJoinedMember}
      busy={busy}
      error={error}
      notice={notice}
      onCancel={() => {
        if (!busy) onClose(false)
      }}
      onConfirm={() => void leave()}
    />
  )
}
