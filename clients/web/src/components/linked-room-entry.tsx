import { useLayoutEffect, useRef, useState } from 'preact/hooks'
import type { components } from '../api/schema'
import { joinRoomError } from '../room-entry'
import { useServices } from '../services'
import { useShortcuts } from '../shortcuts'
import type { SpaceBrowseStore } from '../stores/space-browse'
import { BodyPortal } from './BodyPortal'
import { RoomPreview, useRoomPreview } from './RoomPreview'
import { useModalFocus } from './use-modal-focus'
import type { BrowseDestination, BrowseEntry } from './SpaceBrowsePanel'

type EntryTarget = BrowseDestination &
  (
    | { action: BrowseEntry; via?: undefined }
    | { action?: undefined; via: readonly string[]; previewed: boolean }
  )

/** Shared room entry for relationships in Room Information and both browse surfaces. */
export function useLinkedRoomEntry(
  accountId: string,
  rootId: string,
  browse: SpaceBrowseStore,
  onOpen: (roomId: string) => void,
) {
  const { rooms, invites } = useServices()
  const scope = useRef<object | null>(null)
  const key = accountId + '\0' + rootId
  const [pending, setPending] = useState<{
    key: string
    target: EntryTarget
    opener: HTMLElement | null
  } | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [directError, setDirectError] = useState<string | null>(null)
  const [knockNotice, setKnockNotice] = useState<string | null>(null)
  useLayoutEffect(() => {
    scope.current = {}
    setPending(null)
    setBusy(false)
    setError(null)
    setDirectError(null)
    setKnockNotice(null)
    return () => {
      scope.current = null
    }
  }, [key])

  function request(target: EntryTarget, opener?: HTMLElement) {
    setError(null)
    setDirectError(null)
    const active = opener ?? document.activeElement
    setPending({
      key,
      target,
      opener: active instanceof HTMLElement ? active : null,
    })
  }

  async function confirm(target: EntryTarget) {
    const owner = scope.current
    const action = target.action
    if (action !== undefined) {
      if (
        rooms.rooms
          .peek()
          .some(
            (room) =>
              room.account_id === accountId && room.room_id === target.roomId,
          )
      ) {
        setPending(null)
        onOpen(target.roomId)
        return
      }
      if (
        action.kind === 'accept' &&
        !invites.invites
          .peek()
          .some(
            (invite) =>
              invite.account_id === accountId &&
              invite.room_id === target.roomId,
          )
      ) {
        setError('This invite is no longer available.')
        return
      }
      if (
        !browse.state
          .peek()
          ?.links.some((link) => link.child_room_id === target.roomId)
      ) {
        setError('This room is no longer in the browse results.')
        return
      }
    }
    setBusy(true)
    setError(null)
    const result =
      action?.kind === 'accept'
        ? await invites.accept(action.invite)
        : action?.kind === 'knock'
          ? await rooms.knockRoom(accountId, target.roomId, null, action.via)
          : await rooms.joinRoom(
              accountId,
              target.roomId,
              action?.via ?? target.via,
            )
    if (scope.current !== owner) return
    setBusy(false)
    if (!result.ok) {
      const message =
        (action === undefined || action.kind === 'join') && 'code' in result
          ? joinRoomError(target.label, result)
          : result.message
      if (action === undefined) {
        setPending(null)
        setDirectError(message)
      } else if (
        action.kind !== 'accept' &&
        action.via.length === 0 &&
        'code' in result &&
        result.code === 'not_found'
      ) {
        setError(
          `Could not find ${target.label}. This space link has no routing hints. Try a Matrix link from someone in the room.`,
        )
      } else {
        setError(message)
      }
      return
    }
    setPending(null)
    if (action?.kind === 'knock') {
      setKnockNotice(`Knock sent to ${target.label}.`)
      return
    }
    onOpen(
      'roomId' in result && typeof result.roomId === 'string'
        ? result.roomId
        : target.roomId,
    )
  }

  const target = pending?.key === key ? pending.target : null
  return {
    request,
    directError,
    setDirectError,
    knockNotice,
    dialog:
      target === null ? null : (
        <JoinLinkedRoomDialog
          label={target.label}
          accountId={accountId}
          roomId={target.roomId}
          seed={target.discovered ?? null}
          previewed={
            target.action === undefined
              ? target.previewed
              : target.discovered != null
          }
          action={target.action?.kind ?? 'join'}
          error={error}
          busy={busy}
          opener={pending?.opener ?? null}
          onCancel={() => {
            if (!busy) setPending(null)
          }}
          onConfirm={() => void confirm(target)}
        />
      ),
  }
}

const ROOM_ENTRY_COPY = {
  join: {
    verb: 'Join',
    title: 'Join this room?',
    description:
      'Opening it joins the room with this account, which other members can see.',
    confirm: 'Join and open',
    pending: 'Joining…',
  },
  accept: {
    verb: 'Accept invite to',
    title: 'Accept this invite?',
    description: 'Accepting the invite joins the room with this account.',
    confirm: 'Accept and open',
    pending: 'Accepting…',
  },
  knock: {
    verb: 'Knock on',
    title: 'Ask to join this room?',
    description: 'A knock asks the room’s members to invite this account.',
    confirm: 'Send knock',
    pending: 'Sending…',
  },
} as const

interface JoinLinkedRoomDialogProps {
  label: string
  accountId: string
  roomId: string
  seed: components['schemas']['DiscoveredRoomDto'] | null
  previewed: boolean
  action: BrowseEntry['kind']
  error: string | null
  busy: boolean
  opener: HTMLElement | null
  onCancel: () => void
  onConfirm: () => void
}

/**
 * A relationship link to a room this account has not joined can only be opened
 * by joining it, which is a membership change the link's label does not imply.
 *
 * Opened from a space child, it previews the room (decision 8): seeded from
 * the row's `discovered` summary, then from one `/discovery` read, which the
 * store keeps fresh while the dialog is open and aborts when it closes.
 */
function JoinLinkedRoomDialog(props: JoinLinkedRoomDialogProps) {
  return (
    <BodyPortal>
      <JoinLinkedRoomDialogContent {...props} />
    </BodyPortal>
  )
}

function JoinLinkedRoomDialogContent({
  label,
  accountId,
  roomId,
  seed,
  previewed,
  action,
  error,
  busy,
  opener,
  onCancel,
  onConfirm,
}: JoinLinkedRoomDialogProps) {
  const cancel = useRef<HTMLButtonElement>(null)
  const { containerRef } = useModalFocus<HTMLDivElement>({
    initialFocus: () => cancel.current,
    restoreTo: () => opener,
  })
  useRoomPreview(accountId, roomId, previewed)
  const copy = ROOM_ENTRY_COPY[action]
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
    <div
      ref={containerRef}
      class="overlay"
      role="dialog"
      aria-modal="true"
      aria-label={`${copy.verb} ${label}`}
    >
      <div class="overlay-panel leave-room-dialog">
        <h2>{copy.title}</h2>
        <p>
          {action === 'join' && 'You have not joined '}
          <strong>{label}</strong> (<code>{roomId}</code>). {copy.description}
        </p>
        {previewed && (
          <RoomPreview accountId={accountId} roomId={roomId} seed={seed} />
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
            ref={cancel}
            disabled={busy}
            onClick={onCancel}
          >
            Cancel
          </button>
          <button type="button" disabled={busy} onClick={onConfirm}>
            {busy ? copy.pending : copy.confirm}
          </button>
        </div>
      </div>
    </div>
  )
}
