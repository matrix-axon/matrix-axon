import type { components } from './api/schema'

export type SenderMismatchEvent = Pick<
  components['schemas']['LinkedEventDto'],
  'content' | 'redacted' | 'sender_mismatch' | 'sender_trust'
>

export function hasSenderMismatch(event: SenderMismatchEvent): boolean {
  return (
    !event.redacted &&
    event.content != null &&
    (event.sender_mismatch === true ||
      event.sender_trust === 'mismatched_sender')
  )
}
