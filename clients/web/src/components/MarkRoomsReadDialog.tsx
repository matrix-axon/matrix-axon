import { useShortcuts } from '../shortcuts'
import { roomCount } from '../stores/mark-read'
import { BodyPortal } from './BodyPortal'
import { useModalFocus } from './use-modal-focus'

/**
 * The question before rooms are marked read unopened (ADR 0153), from the room
 * list and from Settings. A read receipt cannot be taken back, and other
 * people in the rooms see it.
 */
export function MarkRoomsReadDialog({
  count,
  restoreTo,
  onCancel,
  onConfirm,
}: {
  count: number
  /** Where the focus goes on close, when the opener may be gone by then. */
  restoreTo?: () => HTMLElement | null
  onCancel: () => void
  onConfirm: () => void
}) {
  const { containerRef } = useModalFocus<HTMLDivElement>({ restoreTo })
  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        onCancel()
      },
    },
    { whileTyping: true, capture: true },
  )
  const title = `Mark ${roomCount(count)} as read?`
  return (
    <BodyPortal>
      <div
        ref={containerRef}
        class="overlay"
        role="dialog"
        aria-modal="true"
        aria-label={title}
      >
        <div class="overlay-panel mark-rooms-read-dialog">
          <h2>{title}</h2>
          <p>
            This can&apos;t be undone. Other people will see that you have read
            their messages.
          </p>
          <div class="dialog-actions">
            <button type="button" class="ghost" onClick={onCancel}>
              Cancel
            </button>
            <button type="button" onClick={onConfirm}>
              Mark as read
            </button>
          </div>
        </div>
      </div>
    </BodyPortal>
  )
}
