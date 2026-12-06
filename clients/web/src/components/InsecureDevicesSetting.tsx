import { useLayoutEffect, useRef, useState } from 'preact/hooks'
import {
  apiErrorCode,
  apiErrorMessage,
  requestFailureMessage,
} from '../api/client'
import type { components } from '../api/schema'
import { useServices } from '../services'
import type { Account } from '../stores/accounts'
import { AccountTrustActions } from './AccountTrustActions'

type Impact = components['schemas']['InsecureDeviceImpactDto']

export function InsecureDevicesSetting({
  account,
  disabled,
  onRecover,
}: {
  account: Account
  disabled: boolean
  onRecover: () => void
}) {
  const { accounts, api, rooms } = useServices()
  const inFlight = useRef(false)
  const impactSummary = useRef<HTMLParagraphElement>(null)
  const [busy, setBusy] = useState<'read' | 'write' | null>(null)
  const [impact, setImpact] = useState<Impact | null>(null)
  const [problem, setProblem] = useState<{
    message: string
    code: string | null
  } | null>(null)
  const enabled = account.exclude_insecure_devices
  const accountId = account.account_id
  const path = { account_id: accountId }
  const active = account.state === 'active'
  useLayoutEffect(() => {
    if (impact !== null) impactSummary.current?.focus()
  }, [impact])
  if (
    enabled === undefined ||
    account.state === 'deleting' ||
    (!active && !enabled)
  )
    return null

  const readImpact = async () => {
    if (inFlight.current) return
    inFlight.current = true
    setBusy('read')
    setProblem(null)
    try {
      const { data, error } = await api.GET(
        '/v1/accounts/{account_id}/exclude_insecure_devices/impact',
        { params: { path } },
      )
      if (data !== undefined) setImpact(data.data)
      else
        setProblem({
          message: apiErrorMessage(error),
          code: apiErrorCode(error),
        })
    } catch (cause) {
      setProblem({ message: requestFailureMessage(cause), code: null })
    } finally {
      inFlight.current = false
      setBusy(null)
    }
  }

  const save = async (reviewed: Impact | null) => {
    if (inFlight.current) return
    inFlight.current = true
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
        setImpact(error && 'impact' in error ? (error.impact ?? null) : null)
        setProblem({
          message:
            'The impact changed. Review the current impact before enabling.',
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
      inFlight.current = false
      setBusy(null)
    }
  }

  const roomName = (roomId: string) => {
    const room = rooms.rooms.value.find(
      (row) => row.account_id === accountId && row.room_id === roomId,
    )
    return room?.display_name ?? room?.name ?? roomId
  }
  return (
    <fieldset
      class="insecure-devices-setting"
      disabled={disabled || busy !== null}
    >
      <legend>Exclude insecure devices</legend>
      <p role="status">
        {busy === 'read'
          ? 'Checking affected rooms…'
          : busy === 'write'
            ? 'Saving…'
            : enabled
              ? 'On'
              : 'Off'}
      </p>
      {problem !== null && (
        <p class="error" role="alert">
          {problem.message}
        </p>
      )}
      {active &&
        (problem?.code === 'own_device_not_cross_signed' ||
          problem?.code === 'own_identity_not_verified') && (
          <AccountTrustActions account={account} onRecover={onRecover} />
        )}
      {enabled ? (
        <button type="button" onClick={() => void save(null)}>
          Turn off
        </button>
      ) : impact === null ? (
        <button type="button" onClick={() => void readImpact()}>
          Review impact
        </button>
      ) : (
        active && (
          <div>
            <p ref={impactSummary} tabIndex={-1}>
              Axon will stop sharing room keys with devices that have not been
              cross-signed and may refuse new messages from them. Previously
              decrypted messages stay visible.
            </p>
            {impact.rooms.length === 0 ? (
              <p>No affected rooms found in Axon’s device lists.</p>
            ) : (
              <>
                <p>
                  These encrypted rooms have members with affected devices. Bots
                  and bridges in this list may stop working.
                </p>
                <ul>
                  {impact.rooms.map((room) => (
                    <li key={room.room_id}>
                      <strong>{roomName(room.room_id)}</strong>
                      <ul>
                        {room.member_user_ids.map((userId) => (
                          <li key={userId}>{userId}</li>
                        ))}
                      </ul>
                    </li>
                  ))}
                </ul>
              </>
            )}
            <button type="button" onClick={() => void save(impact)}>
              Turn on
            </button>{' '}
            <button
              type="button"
              class="ghost"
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
    </fieldset>
  )
}
