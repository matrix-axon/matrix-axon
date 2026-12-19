import { hasSenderMismatch, type SenderMismatchEvent } from '../sender-mismatch'

export function SenderMismatchWarning({
  event,
}: {
  event: SenderMismatchEvent
}) {
  return hasSenderMismatch(event) ? (
    <span class="sender-mismatch-warning" role="note">
      Encrypted by another user's device, such as a bridge.
    </span>
  ) : null
}
