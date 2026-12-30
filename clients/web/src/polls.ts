import type { components } from './api/schema'

export type PollDto = components['schemas']['PollDto']
export type PollAnswerDto = components['schemas']['PollAnswerDto']

/**
 * Matrix poll event types, unstable first, as `crates/axon-core/src/poll.rs`
 * lists them (ADR 0155). Everything else about a poll is in the server's
 * `poll` object; nothing in this client reads a poll's own content.
 */
const START_TYPES = ['org.matrix.msc3381.poll.start', 'm.poll.start']
const RESPONSE_TYPES = ['org.matrix.msc3381.poll.response', 'm.poll.response']
const END_TYPES = ['org.matrix.msc3381.poll.end', 'm.poll.end']

/** What these helpers need of an event: a timeline row or a linked event. */
interface PollEvent {
  event_id: string
  type: string
  body?: string | null
  relates_to?: unknown
  poll?: PollDto | null
}

export function isPollStart(event: { type: string }): boolean {
  return START_TYPES.includes(event.type)
}

/** A vote, which has no row of its own. */
export function isPollResponse(event: { type: string }): boolean {
  return RESPONSE_TYPES.includes(event.type)
}

export function isPollEnd(event: { type: string }): boolean {
  return END_TYPES.includes(event.type)
}

/** Any of the three, whose own text and media are never shown. */
export function isPollEvent(event: { type: string }): boolean {
  return isPollStart(event) || isPollResponse(event) || isPollEnd(event)
}

/** The start event of the poll this event starts or ends, else `null`. */
export function pollIdOf(event: PollEvent): string | null {
  if (isPollStart(event)) return event.event_id
  if (!isPollEnd(event)) return null
  const relation = event.relates_to as
    { rel_type?: unknown; event_id?: unknown } | null | undefined
  return relation?.rel_type === 'm.reference' &&
    typeof relation.event_id === 'string'
    ? relation.event_id
    : null
}

/**
 * The poll this end event closed, or `null` for one that closed nothing: sent
 * by someone who may not close the poll, a second end, or one whose poll Axon
 * cannot read. Anyone can send an end that says anything, so only this decides
 * whether it is shown.
 */
export function closedPoll(event: PollEvent): PollDto | null {
  return isPollEnd(event) && event.poll?.end_event_id === event.event_id
    ? event.poll
    : null
}

/**
 * One line for a poll event in a quote, a link card or a pinned message, or
 * `null` for any other event. An end is worded from its poll, never from the
 * event's own text.
 */
export function pollText(event: PollEvent): string | null {
  if (isPollStart(event)) {
    if (event.poll != null) return `Poll: ${event.poll.question}`
    const text = event.body?.trim()
    return text === undefined || text === '' ? 'Poll' : text
  }
  if (!isPollEnd(event)) return null
  const poll = closedPoll(event)
  return poll === null
    ? 'Poll end (not confirmed)'
    : `Poll ended: ${poll.question}`
}

/** Whether two answer lists hold the same answers, in any order. */
export function sameAnswers(
  a: readonly string[],
  b: readonly string[],
): boolean {
  const left = new Set(a)
  const right = new Set(b)
  return left.size === right.size && [...left].every((id) => right.has(id))
}

/**
 * The answers with the most votes, once the poll has closed. Empty while it is
 * open, with no votes, and when some votes could not be decrypted, since those
 * could change the result. The server's closing text follows the same rule.
 */
export function topAnswers(poll: PollDto): PollAnswerDto[] {
  if (poll.closed_at == null || poll.undecryptable_count > 0) return []
  const most = Math.max(0, ...poll.answers.map(({ count }) => count ?? 0))
  return most === 0 ? [] : poll.answers.filter(({ count }) => count === most)
}
