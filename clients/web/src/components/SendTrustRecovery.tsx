import { useId, useLayoutEffect, useRef, useState } from 'preact/hooks'
import {
  apiErrorMessage,
  inBackground,
  requestFailureMessage,
} from '../api/client'
import {
  acknowledgeIdentity,
  type IdentityChange,
  type SendTrustFailure,
} from '../api/send-trust'
import { appUrl } from '../app-base'
import { encryptionRecoverySettingsPath } from '../settings-paths'
import { useServices } from '../services'
import { useShortcuts } from '../shortcuts'
import type { TimelineStore } from '../stores/timeline'
import { AccountTrustActions } from './AccountTrustActions'
import { BodyPortal } from './BodyPortal'
import { useModalFocus } from './use-modal-focus'

export interface SendTrustRecoveryProps {
  accountId: string
  roomId: string
  failure: SendTrustFailure
  onRetry: () => void | Promise<unknown>
  disabled?: boolean
}

export function SendTrustRecovery({
  accountId,
  roomId,
  failure,
  onRetry,
  disabled,
}: SendTrustRecoveryProps) {
  const { accounts } = useServices()
  const [review, setReview] = useState<SendTrustFailure | null>(null)
  if (failure.code === 'verified_user_changed_identity') {
    return (
      <span class="send-trust-recovery">
        <span>
          A previously verified identity changed. Verify the affected members
          again or review the changes.
        </span>
        {failure.userIds.length > 0 && (
          <button
            type="button"
            class="ghost"
            disabled={disabled}
            onClick={() => setReview(failure)}
          >
            Review blocked send
          </button>
        )}
        {review === failure && (
          <BlockedSendReview
            accountId={accountId}
            roomId={roomId}
            userIds={failure.userIds}
            onClose={() => setReview(null)}
            onRetry={onRetry}
          />
        )}
      </span>
    )
  }
  const account = accounts.accounts.value.find(
    (row) => row.account_id === accountId,
  )
  return (
    <span class="send-trust-recovery">
      {failure.code === 'cross_signing_not_set_up' ? (
        <>
          <span>
            Set up encryption recovery for this Matrix account, then retry.
          </span>
          {account?.state === 'active' && (
            <a href={appUrl(encryptionRecoverySettingsPath(accountId))}>
              Set up encryption recovery
            </a>
          )}
        </>
      ) : (
        <span>Verify or recover this Axon device, then retry.</span>
      )}
      {account?.state === 'active' && <AccountTrustActions account={account} />}
    </span>
  )
}

export function ReactionTrustRecovery({
  timeline,
  accountId,
  roomId,
}: {
  timeline: TimelineStore
  accountId: string
  roomId: string
}) {
  const blocked = timeline.reactionTrustFailure.value
  if (blocked === null) return null
  return (
    <div class="trust-warning">
      <SendTrustRecovery
        accountId={accountId}
        roomId={roomId}
        failure={blocked.failure}
        onRetry={blocked.retry}
      />
      <button
        type="button"
        class="ghost"
        onClick={() => inBackground(blocked.retry())}
      >
        Retry reaction
      </button>
      <button
        type="button"
        class="ghost"
        onClick={() => (timeline.reactionTrustFailure.value = null)}
      >
        Dismiss
      </button>
    </div>
  )
}

function BlockedSendReview({
  accountId,
  roomId,
  userIds,
  onClose,
  onRetry,
}: {
  accountId: string
  roomId: string
  userIds: readonly string[]
  onClose: () => void
  onRetry: () => void | Promise<unknown>
}) {
  const { api, roomDetails } = useServices()
  const titleId = useId()
  const { containerRef } = useModalFocus<HTMLDivElement>()
  const closeButton = useRef<HTMLButtonElement>(null)
  const lifetime = useRef<AbortController | null>(null)
  const withdrawing = useRef(false)
  const [changes, setChanges] = useState<IdentityChange[] | null>(null)
  const [busy, setBusy] = useState(false)
  const [problem, setProblem] = useState<string | null>(null)

  useLayoutEffect(() => {
    const controller = new AbortController()
    lifetime.current = controller
    const load = async () => {
      try {
        const { data, error } = await api.GET(
          '/v1/accounts/{account_id}/rooms/{room_id}/info',
          {
            params: { path: { account_id: accountId, room_id: roomId } },
            signal: controller.signal,
          },
        )
        if (controller.signal.aborted) return
        if (data === undefined) {
          setProblem(apiErrorMessage(error))
          return
        }
        const matching = userIds.flatMap((id) => {
          const change = data.data.identity_changes?.find(
            (candidate) =>
              candidate.user_id === id &&
              candidate.kind === 'verification_violation',
          )
          return change === undefined ? [] : [change]
        })
        if (matching.length !== userIds.length) {
          setProblem(
            'The identity changes no longer match this send. Close this dialog and retry the send to check again.',
          )
          return
        }
        setChanges(matching)
      } catch (cause) {
        if (!controller.signal.aborted) setProblem(requestFailureMessage(cause))
      }
    }
    void load()
    return () => controller.abort()
  }, [api, accountId, roomId, userIds])

  useLayoutEffect(() => {
    if (problem !== null) closeButton.current?.focus()
  }, [problem])

  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        if (!withdrawing.current) onClose()
      },
    },
    { whileTyping: true, capture: true },
  )

  const withdrawAndSend = async () => {
    const signal = lifetime.current?.signal
    if (
      signal === undefined ||
      signal.aborted ||
      withdrawing.current ||
      changes === null
    )
      return
    withdrawing.current = true
    setBusy(true)
    let withdrawn = 0
    try {
      for (const change of changes) {
        const result = await acknowledgeIdentity(api, accountId, change, signal)
        if (signal.aborted) return
        if (!result.ok) {
          throw new Error(
            `Could not withdraw verification for ${change.user_id}. ${result.message}`,
          )
        }
        withdrawn++
      }
    } catch (cause) {
      if (!signal.aborted) {
        const progress =
          withdrawn > 0
            ? `Verification withdrawn for ${withdrawn} of ${changes.length} members. `
            : ''
        setChanges(null)
        setProblem(
          `${progress}${requestFailureMessage(cause)} Close this dialog and retry the send to check again.`,
        )
      }
      return
    } finally {
      roomDetails.refreshInfo(accountId, roomId)
      withdrawing.current = false
      if (!signal.aborted) setBusy(false)
    }
    if (!signal.aborted) {
      onClose()
      await onRetry()
    }
  }

  return (
    <BodyPortal>
      <div
        ref={containerRef}
        class="overlay"
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
      >
        <div class="overlay-panel room-identity-review">
          <div class="overlay-head">
            <h2 id={titleId}>Review blocked send</h2>
            <button
              ref={closeButton}
              type="button"
              class="ghost"
              aria-disabled={busy}
              onClick={() => {
                if (!withdrawing.current) onClose()
              }}
            >
              Close
            </button>
          </div>
          {problem !== null ? (
            <p role="alert" class="error">
              {problem}
            </p>
          ) : changes === null ? (
            <p role="status">Checking changed identities…</p>
          ) : (
            <>
              <p>
                Withdrawing verification accepts these members’ new identities
                as unverified across this account. You can close this dialog and
                verify them again instead.
              </p>
              <ul>
                {changes.map((change) => (
                  <li key={change.user_id}>{change.user_id}</li>
                ))}
              </ul>
              <button
                type="button"
                aria-disabled={busy}
                onClick={() => inBackground(withdrawAndSend())}
              >
                {busy
                  ? 'Withdrawing verification…'
                  : 'Withdraw verification and send'}
              </button>
            </>
          )}
        </div>
      </div>
    </BodyPortal>
  )
}
