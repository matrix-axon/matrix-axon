import { useServices } from '../services'
import { flowKey } from '../stores/verification'
import { BodyPortal } from './BodyPortal'
import { useFlowLabels } from './use-flow-labels'
import { useModalFocus } from './use-modal-focus'
import { VerificationCard } from './VerificationCard'
import { useShortcuts } from '../shortcuts'

export function VerificationInboxPanel({ onClose }: { onClose: () => void }) {
  const { verification } = useServices()
  const { containerRef } = useModalFocus<HTMLDivElement>()
  const inbox = verification.inbox.value
  const labels = useFlowLabels(inbox)

  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        onClose()
      },
    },
    { whileTyping: true, capture: true },
  )

  return (
    <BodyPortal>
      <div
        ref={containerRef}
        class="overlay unread-threads-overlay"
        role="dialog"
        aria-modal="true"
        aria-labelledby="verification-inbox-title"
      >
        <div class="overlay-panel unread-threads-panel">
          <div class="overlay-head">
            <h2 id="verification-inbox-title">Device verification</h2>
            <button type="button" class="ghost" onClick={onClose}>
              Close
            </button>
          </div>
          {inbox.length === 0 ? (
            <p class="muted">No pending verification requests.</p>
          ) : (
            <ul class="verification-inbox-list">
              {inbox.map((flow) => {
                const key = flowKey(flow)
                return (
                  <li key={key}>
                    <VerificationCard
                      flow={flow}
                      title={labels.title(flow)}
                      account={labels.account(flow)}
                      onOpen={() => {
                        verification.open(key)
                        onClose()
                      }}
                    />
                  </li>
                )
              })}
            </ul>
          )}
        </div>
      </div>
    </BodyPortal>
  )
}
