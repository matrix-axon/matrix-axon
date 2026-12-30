import { useEffect, useRef, useState } from 'preact/hooks'
import type { ApiClient } from '../api/client'
import {
  textWithSpoilersWithheld,
  withoutReplyFallback,
} from '../linked-events'
import { observeVisible } from '../media/intersection'
import { semaphore } from '../semaphore'
import { useServices } from '../services'
import { localpart } from '../stores/room-list'
import { samePortal, type EventDto } from '../stores/timeline'
import { SenderMismatchWarning } from './SenderMismatchWarning'

const MESSAGE_COUNT = 2
// Leave room for state events and events that share the hit's timestamp.
const PAGE_SIZE = 24
// Each visible hit can read both sides in parallel, up to four reads in flight.
const contextReads = semaphore(2)

interface ContextWindow {
  before: EventDto[] | null
  after: EventDto[] | null
}

type ContextAnchor = Pick<
  EventDto,
  'account_id' | 'room_id' | 'event_id' | 'origin_ts'
>

function isContextMessage(event: EventDto): boolean {
  return (
    event.state_key == null &&
    !event.redacted &&
    (event.type === 'm.room.message' ||
      event.type === 'm.sticker' ||
      event.type === 'm.room.encrypted' ||
      event.type === 'm.poll.start' ||
      event.type === 'org.matrix.msc3381.poll.start')
  )
}

export function searchMessageText(event: EventDto): string {
  return (
    textWithSpoilersWithheld(event.content, { preserveLineBreaks: true }) ??
    withoutReplyFallback(event.body ?? '', event.content ?? {})
  )
}

async function readContext(
  api: ApiClient,
  anchor: ContextAnchor,
  signal: AbortSignal,
): Promise<ContextWindow> {
  async function page(
    position: { at_ts: number } | { after_event_id: string },
  ) {
    try {
      const { data } = await api.GET(
        '/v1/accounts/{account_id}/rooms/{room_id}/timeline',
        {
          signal,
          params: {
            path: { account_id: anchor.account_id, room_id: anchor.room_id },
            query: { ...position, display_order: true, limit: PAGE_SIZE },
          },
        },
      )
      const result = data?.data
      return result &&
        Array.isArray(result.events) &&
        result.events.length <= PAGE_SIZE
        ? result
        : null
    } catch {
      // A failed read should leave the hit and the opposite side usable.
      return null
    }
  }

  const [older, newer] = await Promise.all([
    page({ at_ts: anchor.origin_ts }),
    page({ after_event_id: anchor.event_id }),
  ])
  // Both pages arrive newest first. Locate the exact hit in the date page
  // because events sharing its timestamp may precede it in the response.
  const index =
    older?.events.findIndex((event) => event.event_id === anchor.event_id) ?? -1
  const before =
    older === null || index < 0
      ? null
      : older.events
          .slice(index + 1)
          .filter(isContextMessage)
          .slice(0, MESSAGE_COUNT)
          .reverse()
  // The boundary can move if Axon discovers a bridge portal while reading.
  const sameOrder =
    older === null ||
    samePortal(older.portal_history ?? null, newer?.portal_history ?? null)
  // Older Axon servers ignore after_event_id and return the latest page.
  // A full latest page carries a cursor. A short one includes the anchor if
  // it still exists. A genuine forward page has neither.
  const after =
    newer !== null &&
    sameOrder &&
    newer.next_cursor == null &&
    !newer.events.some(
      (event) =>
        event.event_id === anchor.event_id ||
        (newer.portal_history == null && event.origin_ts < anchor.origin_ts),
    )
      ? newer.events.filter(isContextMessage).slice(-MESSAGE_COUNT).reverse()
      : null
  return { before, after }
}

/** Context is a popup snapshot. Re-enabling it fetches fresh timeline pages. */
export function useSearchResultContext(
  event: EventDto,
  session: symbol | null,
) {
  const { api } = useServices()
  const ref = useRef<HTMLLIElement>(null)
  const [loaded, setLoaded] = useState<{
    session: symbol
    context: ContextWindow
  } | null>(null)
  const { account_id, room_id, event_id, origin_ts } = event

  useEffect(() => {
    const row = ref.current
    if (session === null || row === null) return
    const controller = new AbortController()
    const load = () => {
      void contextReads.run(async () => {
        if (controller.signal.aborted) return
        const context = await readContext(
          api,
          { account_id, room_id, event_id, origin_ts },
          controller.signal,
        )
        if (!controller.signal.aborted) setLoaded({ session, context })
      })
    }
    let stopObserving: (() => void) | undefined
    if (typeof IntersectionObserver === 'undefined') load()
    else stopObserving = observeVisible(row, load)
    return () => {
      stopObserving?.()
      controller.abort()
    }
  }, [api, account_id, room_id, event_id, origin_ts, session])

  return { ref, context: loaded?.session === session ? loaded.context : null }
}

export function SearchContextStatus({
  context,
}: {
  context: ContextWindow | null
}) {
  let message: string
  if (context === null) message = 'Loading context…'
  else if (context.before === null && context.after === null)
    message = 'Context unavailable.'
  else if (context.before === null || context.after === null)
    message = 'Some context is unavailable.'
  else if (context.before.length === 0 && context.after.length === 0)
    message = 'No messages found in this context window.'
  else return null
  return <p class="search-context-status">{message}</p>
}

export function SearchContextMessages({
  messages,
  label,
  onOpenDetails,
}: {
  messages: EventDto[] | null | undefined
  label: string
  onOpenDetails: (event: EventDto, trigger: HTMLButtonElement) => void
}) {
  if (!messages?.length) return null
  return (
    <ul class="search-context-messages" aria-label={label} role="list">
      {messages.map((event) => {
        const body = searchMessageText(event)
        return (
          <li key={event.event_id}>
            <strong>{localpart(event.sender)}</strong>{' '}
            <span class="search-context-body">
              {body.trim() ||
                (event.type === 'm.room.encrypted'
                  ? 'Unable to decrypt message'
                  : 'Message unavailable')}
            </span>
            <SenderMismatchWarning
              event={event}
              onOpenDetails={(trigger) => onOpenDetails(event, trigger)}
            />
          </li>
        )
      })}
    </ul>
  )
}
