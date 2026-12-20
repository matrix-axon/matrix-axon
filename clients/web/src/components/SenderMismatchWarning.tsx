import { useEffect, useRef, useState } from 'preact/hooks'
import { hasSenderMismatch, type SenderMismatchEvent } from '../sender-mismatch'
import { useServices } from '../services'
import { useShortcuts } from '../shortcuts'
import { BodyPortal } from './BodyPortal'
import { useModalFocus } from './use-modal-focus'

const WARNING = "Encrypted by another user's device, such as a bridge."

interface WarningProps {
  event: SenderMismatchEvent & {
    sender: string
    event_id: string
    room_id: string
    account_id?: string
  }
  /** Linked events are read under this account and omit it in the response. */
  accountId?: string
  /** Split placements share an ID so the dialog can restore focus after a switch. */
  slot?: { groupId: string; style: 'icon' | 'text' }
  /** Lets a parent dialog suspend its own focus trap while details are open. */
  onOpenDetails?: (trigger: HTMLButtonElement) => void
}

export function SenderMismatchWarning(props: WarningProps) {
  return hasSenderMismatch(props.event) ? <WarningControl {...props} /> : null
}

function WarningControl({
  event,
  slot,
  accountId = event.account_id,
  onOpenDetails,
}: WarningProps) {
  const { settings } = useServices()
  const compact = settings.compactSenderMismatch.value
  const [open, setOpen] = useState(false)
  const trigger = useRef<HTMLButtonElement>(null)
  const style = compact ? 'icon' : 'text'
  const restoreTo = () => {
    if (slot === undefined) return trigger.current
    const visibleStyle = settings.compactSenderMismatch.value ? 'icon' : 'text'
    return document.getElementById(`${slot.groupId}-${visibleStyle}`)
  }

  return (
    <>
      {(slot === undefined || slot.style === style) && (
        <span
          class={`sender-mismatch-warning${compact ? ' compact' : ''}`}
          role="note"
        >
          <button
            id={
              slot === undefined ? undefined : `${slot.groupId}-${slot.style}`
            }
            ref={trigger}
            class="sender-mismatch-trigger"
            type="button"
            aria-haspopup="dialog"
            aria-label={WARNING}
            title={compact ? WARNING : 'Show encryption details'}
            onClick={(click) => {
              click.stopPropagation()
              if (onOpenDetails === undefined) setOpen(true)
              else onOpenDetails(click.currentTarget)
            }}
          >
            {compact ? (
              <svg viewBox="0 0 24 24" aria-hidden="true" focusable="false">
                <path
                  d="M12 3 3 20h18L12 3Zm0 6v4m0 3h.01"
                  fill="none"
                  stroke="currentColor"
                  stroke-linecap="round"
                  stroke-linejoin="round"
                  stroke-width="2"
                />
              </svg>
            ) : (
              WARNING
            )}
          </button>
        </span>
      )}
      {open && (
        <EncryptionDetails
          key={`${accountId ?? ''}\0${event.room_id}\0${event.event_id}`}
          accountId={accountId}
          roomId={event.room_id}
          sender={event.sender}
          onClose={() => setOpen(false)}
          restoreTo={restoreTo}
        />
      )}
    </>
  )
}

export function SenderMismatchPreference({
  descriptionId,
}: {
  descriptionId?: string
}) {
  const { settings } = useServices()
  return (
    <label class="setting-row">
      <input
        type="checkbox"
        aria-describedby={descriptionId}
        checked={settings.compactSenderMismatch.value}
        onChange={(event) =>
          (settings.compactSenderMismatch.value = event.currentTarget.checked)
        }
      />
      Use an icon for sender-mismatch warnings
    </label>
  )
}

export function EncryptionDetails({
  accountId,
  roomId,
  sender,
  onClose,
  restoreTo,
}: {
  accountId: string | undefined
  roomId: string
  sender: string
  onClose: () => void
  restoreTo: () => HTMLElement | null
}) {
  const { api } = useServices()
  const { containerRef } = useModalFocus<HTMLDivElement>({ restoreTo })
  const [roomBridge, setRoomBridge] = useState<string | null>(null)

  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        event.stopImmediatePropagation()
        onClose()
      },
    },
    { whileTyping: true, capture: true },
  )

  // The current room selection is useful context, but it is mutable and
  // the verification bundle does not identify the encrypting account.
  useEffect(() => {
    if (accountId === undefined) return
    const request = new AbortController()
    void api
      .GET('/v1/accounts/{account_id}/rooms/{room_id}/bridge', {
        params: { path: { account_id: accountId, room_id: roomId } },
        signal: request.signal,
      })
      .then(
        ({ data }) => {
          if (!request.signal.aborted)
            setRoomBridge(data?.data.bridge_user_id ?? null)
        },
        () => {
          // The message-level details are available even if room configuration isn't.
        },
      )
    return () => request.abort()
  }, [accountId, api, roomId])

  return (
    <BodyPortal>
      <div
        ref={containerRef}
        class="overlay"
        role="dialog"
        aria-modal="true"
        aria-label="Encryption details"
      >
        <div class="overlay-panel sender-mismatch-dialog">
          <div class="overlay-head">
            <h2>Encryption details</h2>
            <button type="button" class="ghost" onClick={onClose}>
              Close
            </button>
          </div>
          <p>{WARNING}</p>
          <dl class="sender-mismatch-details">
            <dt>Sender named on the message</dt>
            <dd>{sender}</dd>
            <dt>Encrypting account</dt>
            <dd>Unavailable for this message</dd>
            {roomBridge !== null && (
              <>
                <dt>Currently selected room bridge</dt>
                <dd>{roomBridge}</dd>
              </>
            )}
          </dl>
          <SenderMismatchPreference />
        </div>
      </div>
    </BodyPortal>
  )
}
