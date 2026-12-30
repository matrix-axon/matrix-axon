import type { PollDto } from '../polls'
import type { TimelineEvent } from '../stores/timeline'

export const POLL_ACCOUNT = '11111111-1111-4111-8111-111111111111'
export const POLL_ROOM = '!room:hs'

/** An open, disclosed poll with one vote, by someone else, for "Red". */
export function pollDto(overrides: Partial<PollDto> = {}): PollDto {
  return {
    event_id: '$poll',
    question: 'Which color?',
    kind: 'disclosed',
    max_selections: 1,
    answers: [
      { id: 'red', text: 'Red', count: 1 },
      { id: 'blue', text: 'Blue', count: 0 },
      { id: 'green', text: 'Green', count: 0 },
    ],
    voter_count: 1,
    my_answers: [],
    undecryptable_count: 0,
    closed_at: null,
    end_event_id: null,
    thread_root: null,
    ...overrides,
  } as PollDto
}

export function pollStart(overrides: Record<string, unknown> = {}) {
  return {
    account_id: POLL_ACCOUNT,
    room_id: POLL_ROOM,
    event_id: '$poll',
    sender: '@alice:hs',
    origin_ts: 1000,
    arrival_order: 1000,
    type: 'org.matrix.msc3381.poll.start',
    state_key: null,
    body: 'Which color?\n1. Red\n2. Blue\n3. Green',
    content: {},
    relates_to: null,
    redacted: false,
    edited: false,
    edit_count: 0,
    ...overrides,
  } as unknown as TimelineEvent
}

/** What a hostile sender could put in an end. Nothing may ever show it. */
export const END_LIE = 'Blue won by a landslide'

export function pollEnd(overrides: Record<string, unknown> = {}) {
  return pollStart({
    event_id: '$end',
    origin_ts: 2000,
    arrival_order: 2000,
    type: 'org.matrix.msc3381.poll.end',
    body: null,
    content: {
      msgtype: 'm.text',
      body: END_LIE,
      formatted_body: `<b>${END_LIE}</b>`,
      format: 'org.matrix.custom.html',
    },
    relates_to: { rel_type: 'm.reference', event_id: '$poll' },
    ...overrides,
  })
}

/** The poll once `$end` closed it. */
export function closedPollDto(overrides: Partial<PollDto> = {}): PollDto {
  return pollDto({ closed_at: 2000, end_event_id: '$end', ...overrides })
}
