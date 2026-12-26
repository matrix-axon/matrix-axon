import { useId } from 'preact/hooks'
import type { JSX } from 'preact'
import { useServices } from '../services'
import {
  flowKey,
  flowStageLabel,
  type VerificationFlow,
} from '../stores/verification'

/**
 * One open verification, in the room list and in the verification panel. The
 * whole card opens the flow. In a narrow column the name, the account and the
 * badge with the button each get a line of their own; they share a line where
 * they fit (`.verification-row` in index.css).
 */
export function VerificationCard({
  flow,
  title,
  account,
  onOpen,
  linkProps,
}: {
  flow: VerificationFlow
  title: string
  account: string | null
  onOpen: () => void
  linkProps?: JSX.HTMLAttributes<HTMLButtonElement> &
    Record<`data-${string}`, string | boolean>
}) {
  const { verification } = useServices()
  const badgeId = useId()
  const key = flowKey(flow)
  return (
    <div class="verification-row">
      <button
        type="button"
        class="verification-link"
        aria-describedby={badgeId}
        {...linkProps}
        onClick={onOpen}
      >
        <span class="verification-name">{title}</span>
        {account !== null && (
          <span class="verification-account muted"> {account}</span>
        )}
      </button>
      <div class="verification-actions">
        <span class="badge" id={badgeId}>
          {flowStageLabel(flow)}
        </span>
        {flow.stage === 'done' ? (
          <button
            type="button"
            class="ghost"
            onClick={() => verification.dismissTerminal(key)}
          >
            Dismiss
          </button>
        ) : (
          <button
            type="button"
            class="ghost"
            onClick={() => void verification.requestCancel(key)}
          >
            Decline
          </button>
        )}
      </div>
    </div>
  )
}
