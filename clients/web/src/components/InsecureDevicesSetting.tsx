import { useId, useLayoutEffect, useRef, useState } from 'preact/hooks'
import {
  apiErrorCode,
  apiErrorMessage,
  requestFailureMessage,
} from '../api/client'
import type { components } from '../api/schema'
import { appUrl } from '../app-base'
import { localRoomPath } from '../matrix-to'
import { useServices } from '../services'
import { useShortcuts } from '../shortcuts'
import type { Account } from '../stores/accounts'
import { AccountTrustActions } from './AccountTrustActions'
import { BodyPortal } from './BodyPortal'
import { SettingStatusBadge } from './SettingStatusBadge'
import { useModalFocus } from './use-modal-focus'

type Impact = components['schemas']['InsecureDeviceImpactDto']

export function InsecureDevicesButton({
  account,
  disabled,
  label = 'Exclude insecure devices',
  onRecover,
  recoveryTarget,
}: {
  account: Account
  disabled: boolean
  label?: string
  onRecover: () => void
  recoveryTarget: () => HTMLInputElement | null
}) {
  const [open, setOpen] = useState(false)
  const opener = useRef<HTMLButtonElement>(null)
  const recovering = useRef(false)
  const enabled = account.exclude_insecure_devices
  if (
    enabled === undefined ||
    account.state === 'deleting' ||
    (account.state !== 'active' && !enabled)
  )
    return null

  return (
    <>
      <button
        ref={opener}
        type="button"
        aria-haspopup="dialog"
        disabled={disabled}
        onClick={() => {
          recovering.current = false
          setOpen(true)
        }}
      >
        {label}
      </button>
      {open && (
        <InsecureDevicesDialog
          account={account}
          disabled={disabled}
          onClose={() => setOpen(false)}
          restoreTo={() =>
            (recovering.current ? recoveryTarget() : null) ?? opener.current
          }
          onRecover={() => {
            recovering.current = true
            setOpen(false)
            onRecover()
          }}
        />
      )}
    </>
  )
}

function InsecureDevicesDialog({
  account,
  disabled,
  onClose,
  onRecover,
  restoreTo,
}: {
  account: Account
  disabled: boolean
  onClose: () => void
  onRecover: () => void
  restoreTo: () => HTMLElement | null
}) {
  const { accounts, api, rooms } = useServices()
  const titleId = useId()
  const roomsId = useId()
  const { containerRef } = useModalFocus<HTMLDivElement>({ restoreTo })
  const closeButton = useRef<HTMLButtonElement>(null)
  const read = useRef<AbortController | null>(null)
  const saving = useRef(false)
  const impactSummary = useRef<HTMLParagraphElement>(null)
  const [busy, setBusy] = useState<'read' | 'write' | null>(null)
  const [impact, setImpact] = useState<Impact | null>(null)
  const [showRooms, setShowRooms] = useState(false)
  const [problem, setProblem] = useState<{
    message: string
    code: string | null
  } | null>(null)
  const enabled = account.exclude_insecure_devices
  const accountId = account.account_id
  const path = { account_id: accountId }
  const active = account.state === 'active'
  const working = disabled || busy !== null
  useLayoutEffect(() => {
    if (busy !== null) return
    if (impact !== null) impactSummary.current?.focus()
    else closeButton.current?.focus()
  }, [busy, impact])
  useLayoutEffect(() => () => read.current?.abort(), [])

  const close = () => {
    if (!saving.current) onClose()
  }
  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        close()
      },
    },
    { whileTyping: true, capture: true },
  )

  const readImpact = async () => {
    if (read.current !== null || saving.current) return
    const controller = new AbortController()
    read.current = controller
    setBusy('read')
    setProblem(null)
    setShowRooms(false)
    try {
      const { data, error } = await api.GET(
        '/v1/accounts/{account_id}/exclude_insecure_devices/impact',
        { params: { path }, signal: controller.signal },
      )
      if (controller.signal.aborted) return
      if (data !== undefined) setImpact(data.data)
      else
        setProblem({
          message: apiErrorMessage(error),
          code: apiErrorCode(error),
        })
    } catch (cause) {
      if (!controller.signal.aborted)
        setProblem({ message: requestFailureMessage(cause), code: null })
    } finally {
      read.current = null
      if (!controller.signal.aborted) setBusy(null)
    }
  }

  const save = async (reviewed: Impact | null) => {
    if (saving.current || read.current !== null) return
    saving.current = true
    setBusy('write')
    setProblem(null)
    try {
      const { data, error, response } = await api.PUT(
        '/v1/accounts/{account_id}/exclude_insecure_devices',
        {
          params: { path },
          body:
            reviewed === null
              ? { enabled: false }
              : {
                  enabled: true,
                  acknowledgement_token: reviewed.acknowledgement_token,
                },
        },
      )
      if (data !== undefined) {
        setImpact(null)
        await accounts.refresh()
        return
      }
      const code = apiErrorCode(error)
      if (
        response.status === 409 &&
        code === 'impact_acknowledgement_required'
      ) {
        const currentImpact =
          error && 'impact' in error ? (error.impact ?? null) : null
        setShowRooms(false)
        setImpact(currentImpact)
        setProblem({
          message:
            currentImpact === null
              ? 'Select Review impact again to check which rooms would be affected.'
              : 'The impact changed. Review the current impact before enabling.',
          code,
        })
      } else {
        setImpact(null)
        setProblem({ message: apiErrorMessage(error), code })
      }
    } catch (cause) {
      setImpact(null)
      setProblem({ message: requestFailureMessage(cause), code: null })
      // The server may have saved the setting before the connection dropped.
      await accounts.refresh()
    } finally {
      saving.current = false
      setBusy(null)
    }
  }

  const roomName = (roomId: string) => {
    const room = rooms.rooms.value.find(
      (row) => row.account_id === accountId && row.room_id === roomId,
    )
    return room?.display_name ?? room?.name ?? roomId
  }
  const controls = (
    <>
      <div role="status">
        {busy !== null && (
          <p>{busy === 'read' ? 'Checking affected rooms…' : 'Saving…'}</p>
        )}
      </div>
      {problem !== null && (
        <p class="error" role="alert">
          {problem.message}
        </p>
      )}
      {active &&
        !working &&
        (problem?.code === 'own_device_not_cross_signed' ||
          problem?.code === 'own_identity_not_verified') && (
          <AccountTrustActions
            account={account}
            onVerify={onClose}
            onRecover={onRecover}
          />
        )}
      {enabled ? (
        <button
          type="button"
          disabled={working}
          onClick={() => void save(null)}
        >
          Turn off
        </button>
      ) : (
        active &&
        impact !== null && (
          <div class="card-actions">
            <button
              type="button"
              disabled={working}
              onClick={() => void save(impact)}
            >
              Enable
            </button>
            <button
              type="button"
              class="ghost"
              disabled={working}
              onClick={() => {
                setImpact(null)
                setProblem(null)
              }}
            >
              Cancel
            </button>
          </div>
        )
      )}
      <p>
        If enabled, Axon will stop sharing room keys with devices that have not
        been cross-signed and may refuse new messages from them. This means
        users who have unverified devices will no longer see your messages in
        encrypted rooms. This behavior is required by a Matrix specification
        change called{' '}
        <a
          href="https://github.com/matrix-org/matrix-spec-proposals/blob/main/proposals/4153-invisible-crypto.md"
          target="_blank"
          rel="noopener noreferrer"
        >
          MSC4153
        </a>
        , part of the &quot;Invisible Crypto&quot; initiative.
      </p>
      <p>
        Messages decrypted before you enable this feature will stay visible.
      </p>
      {active &&
        (impact === null ? (
          <button
            type="button"
            disabled={working}
            onClick={() => void readImpact()}
          >
            Review impact
          </button>
        ) : (
          <>
            <p ref={impactSummary} tabIndex={-1}>
              {impact.rooms.length === 1
                ? '1 room has'
                : `${impact.rooms.length} rooms have`}{' '}
              members with affected devices. Select &quot;Show Rooms&quot; to
              show affected rooms and the members of those rooms with unverified
              devices.
            </p>
            <button
              type="button"
              aria-expanded={showRooms}
              aria-controls={roomsId}
              onClick={() => setShowRooms(!showRooms)}
            >
              {showRooms ? 'Hide rooms' : 'Show rooms'}
            </button>
            <div id={roomsId} hidden={!showRooms}>
              {showRooms &&
                (impact.rooms.length === 0 ? (
                  <p>No affected rooms found in Axon’s device lists.</p>
                ) : (
                  <ul>
                    {impact.rooms.map((room) => (
                      <li key={room.room_id}>
                        <a
                          href={appUrl(
                            localRoomPath(accountId, room.room_id, null),
                          )}
                        >
                          {roomName(room.room_id)}
                        </a>
                        <ul>
                          {room.member_user_ids.map((userId) => (
                            <li key={userId}>{userId}</li>
                          ))}
                        </ul>
                      </li>
                    ))}
                  </ul>
                ))}
            </div>
          </>
        ))}
    </>
  )

  return (
    <BodyPortal>
      <div
        ref={containerRef}
        class="overlay"
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
      >
        <div class="overlay-panel insecure-devices-dialog">
          <div class="overlay-head">
            <div class="insecure-devices-heading">
              <h2 id={titleId}>Exclude insecure devices</h2>
              <SettingStatusBadge
                label="Exclude insecure devices status"
                status={enabled ? 'On' : 'Off'}
              />
            </div>
            <button
              ref={closeButton}
              type="button"
              class="ghost"
              aria-disabled={busy === 'write'}
              onClick={close}
            >
              Close
            </button>
          </div>
          <p class="muted">{account.user_id}</p>
          {controls}
        </div>
      </div>
    </BodyPortal>
  )
}
