import { describe, expect, it } from 'vitest'
import { parseMedia } from './media/parse-media'
import {
  closedPoll,
  pollIdOf,
  pollText,
  sameAnswers,
  topAnswers,
} from './polls'
import { threadRootId } from './stores/threads'
import { closedPollDto, pollDto, pollEnd, pollStart } from './test/polls'

describe('poll events', () => {
  it('names the poll of a start and of an end, in both spellings', () => {
    expect(pollIdOf(pollStart())).toBe('$poll')
    expect(pollIdOf(pollStart({ type: 'm.poll.start' }))).toBe('$poll')
    expect(pollIdOf(pollEnd())).toBe('$poll')
    expect(pollIdOf(pollEnd({ type: 'm.poll.end' }))).toBe('$poll')
    expect(pollIdOf(pollEnd({ relates_to: null }))).toBeNull()
    expect(pollIdOf(pollStart({ type: 'm.room.message' }))).toBeNull()
  })

  it('accepts only the end the server says closed the poll', () => {
    expect(closedPoll(pollEnd({ poll: closedPollDto() }))).not.toBeNull()
    expect(closedPoll(pollEnd())).toBeNull()
    expect(closedPoll(pollEnd({ poll: pollDto() }))).toBeNull()
    expect(
      closedPoll(pollEnd({ poll: closedPollDto({ end_event_id: '$other' }) })),
    ).toBeNull()
  })

  it('words an end from its poll and never from the event', () => {
    expect(pollText(pollEnd({ poll: closedPollDto() }))).toBe(
      'Poll ended: Which color?',
    )
    expect(pollText(pollEnd({ body: 'a lie' }))).toBe(
      'Poll end (not confirmed)',
    )
    expect(pollText(pollStart({ poll: pollDto() }))).toBe('Poll: Which color?')
    expect(pollText(pollStart({ type: 'm.room.message' }))).toBeNull()
  })

  it('takes no media from an end that claims to be an image', () => {
    const content = { msgtype: 'm.image', body: 'a lie', url: 'mxc://hs/x' }
    expect(parseMedia(pollEnd({ content }))).toBeNull()
  })

  it('puts an end in the thread of its poll', () => {
    expect(threadRootId(pollEnd({ poll: closedPollDto() }))).toBeNull()
    expect(
      threadRootId(pollEnd({ poll: closedPollDto({ thread_root: '$root' }) })),
    ).toBe('$root')
  })
})

describe('topAnswers', () => {
  const texts = (poll: Parameters<typeof topAnswers>[0]) =>
    topAnswers(poll).map(({ id }) => id)

  it('names the most voted answers, ties included, once closed', () => {
    expect(texts(closedPollDto())).toEqual(['red'])
    const answers = [
      { id: 'red', text: 'Red', count: 2 },
      { id: 'blue', text: 'Blue', count: 2 },
    ]
    expect(texts(closedPollDto({ answers }))).toEqual(['red', 'blue'])
  })

  it('names none while open, without votes, or with unreadable votes', () => {
    expect(texts(pollDto())).toEqual([])
    expect(texts(closedPollDto({ undecryptable_count: 1 }))).toEqual([])
    const answers = [{ id: 'red', text: 'Red', count: 0 }]
    expect(texts(closedPollDto({ answers }))).toEqual([])
  })
})

it('compares answers in any order', () => {
  expect(sameAnswers(['a', 'b'], ['b', 'a'])).toBe(true)
  expect(sameAnswers(['a'], ['a', 'b'])).toBe(false)
  expect(sameAnswers([], [])).toBe(true)
})
