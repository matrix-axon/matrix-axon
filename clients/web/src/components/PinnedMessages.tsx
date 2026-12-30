import { appUrl } from '../app-base'
import { formatTimelineDay } from '../calendar-day'
import {
  textWithSpoilersWithheld,
  withoutReplyFallback,
} from '../linked-events'
import { localRoomPath } from '../matrix-to'
import { pollText } from '../polls'
import type { MembersStore } from '../stores/members'
import type { EventDto } from '../stores/timeline'
import { SenderMismatchWarning } from './SenderMismatchWarning'

const TIMELINE_PINS_ID = 'timeline-pinned-messages'

export interface PinnedMessagesToggleProps {
  expanded: boolean
  onToggle: () => void
}

export function PinnedMessagesToggle({
  expanded,
  onToggle,
}: PinnedMessagesToggleProps) {
  const label = expanded ? 'Hide pinned messages' : 'Show pinned messages'
  return (
    <button
      type="button"
      class="pinned-messages-toggle"
      title={label}
      aria-label={label}
      aria-expanded={expanded}
      aria-controls={TIMELINE_PINS_ID}
      onClick={onToggle}
    >
      <svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true">
        <path
          d="m16 3 5 5-2 1-3 3v2l-2 2-2.5-2.5L5 20l-1 1 1-3 5.5-5.5L8 10l2-2h2l3-3 1-2Z"
          fill="currentColor"
        />
      </svg>
    </button>
  )
}

interface PinnedMessageListProps {
  events: readonly EventDto[]
  members: MembersStore
}

export function PinnedMessageList({ events, members }: PinnedMessageListProps) {
  return (
    <ul class="pinned-message-list" role="list">
      {events.map((event) => {
        const sender = members.displayName(event.sender)
        const preview = pinnedMessagePreview(event)
        const text = preview.replace(/\s+/g, ' ').trim()
        const excerpt = text.match(/^.{0,80}/u)?.[0] ?? text
        const description = excerpt === text ? text : `${excerpt.trimEnd()}…`
        return (
          <li key={event.event_id}>
            <strong title={event.sender}>{sender}</strong>
            <SenderMismatchWarning event={event} />
            <p>{preview}</p>
            <div class="pinned-message-footer">
              <span>{formatTimelineDay(event.origin_ts)}</span>
              <a
                aria-label={`Jump to message from ${sender}. ${description}`}
                href={appUrl(
                  localRoomPath(
                    event.account_id,
                    event.room_id,
                    event.event_id,
                  ),
                )}
              >
                Jump to message
              </a>
            </div>
          </li>
        )
      })}
    </ul>
  )
}

export function TimelinePinnedMessages({
  events,
  members,
  open,
  error,
}: PinnedMessageListProps & { open: boolean; error: string | null }) {
  return (
    <section
      class="timeline-pinned-messages"
      id={TIMELINE_PINS_ID}
      aria-labelledby="timeline-pinned-heading"
      hidden={!open}
    >
      {open && (
        <>
          <h2 id="timeline-pinned-heading">Pinned messages</h2>
          {error !== null && (
            <p class="error" role="alert">
              {error}
            </p>
          )}
          <PinnedMessageList events={events} members={members} />
        </>
      )}
    </section>
  )
}

function pinnedMessagePreview(event: EventDto): string {
  if (event.redacted) return 'Message deleted'
  if (event.type === 'm.room.encrypted' && event.content == null) {
    return 'Message could not be decrypted'
  }
  const poll = pollText(event)
  if (poll !== null) return poll
  const content = event.content as Record<string, unknown> | null | undefined
  const body =
    event.body ?? (typeof content?.body === 'string' ? content.body : '')
  const preview =
    textWithSpoilersWithheld(content) ??
    withoutReplyFallback(body, content ?? {}).trim()
  if (preview) return preview

  if (event.type === 'm.sticker') return 'Sticker'
  switch (content?.msgtype) {
    case 'm.image':
      return 'Image'
    case 'm.audio':
      return 'Audio message'
    case 'm.video':
      return 'Video'
    case 'm.file':
      return 'Attachment'
    default:
      return 'Message'
  }
}
