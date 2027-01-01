import type { RefObject } from 'preact'
import { useEffect, useId, useRef, useState } from 'preact/hooks'
import { inBackground } from '../api/client'
import { appUrl } from '../app-base'
import { localRoomPath, localThreadEventPath } from '../matrix-to'
import {
  closedPoll,
  sameAnswers,
  topAnswers,
  type PollAnswerDto,
  type PollDto,
} from '../polls'
import { useServices } from '../services'
import { pollKey, type PollRef } from '../stores/polls'
import type { TimelineEvent } from '../stores/timeline'
import { SendTrustRecovery } from './SendTrustRecovery'
import { useKeptFocus } from './use-kept-focus'

function counted(count: number, one: string, many: string): string {
  return `${count} ${count === 1 ? one : many}`
}

/** How often an open poll asks whether the server takes votes, until it says. */
export const VOTING_SUPPORT_RETRY_MS = 30_000

const votesLabel = (count: number) => counted(count, 'vote', 'votes')

function IncompleteNote({ poll }: { poll: PollDto }) {
  if (poll.undecryptable_count === 0) return null
  return (
    <p class="poll-note">
      Results may be incomplete.{' '}
      {counted(
        poll.undecryptable_count,
        'message that may be a vote',
        'messages that may be votes',
      )}{' '}
      could not be decrypted.
    </p>
  )
}

/**
 * One poll, counted by the server (ADR 0155), with its voting controls while
 * it is open. A poll that allows one answer votes on the press. One that
 * allows several collects them first, since each vote is a message to the
 * whole room.
 */
export function PollCard({
  event,
  poll,
  resolveName,
}: {
  event: TimelineEvent
  poll: PollDto
  resolveName?: (userId: string) => string
}) {
  const { capabilities, polls } = useServices()
  const questionId = useId()
  const card = useRef<HTMLElement>(null)
  const ref: PollRef = {
    accountId: event.account_id,
    roomId: event.room_id,
    eventId: poll.event_id,
  }
  const [draft, setDraft] = useState<readonly string[] | null>(null)

  const closed = poll.closed_at != null
  const votable = !closed && capabilities.polls.value === true
  // Only once the server has said so: not while it has yet to answer.
  const unsupported = !closed && capabilities.polls.value === false
  const unknown = !closed && capabilities.polls.value === null
  useEffect(() => {
    if (!unknown) return
    // The question asked at sign-in may still fail, so once is not enough.
    capabilities.refresh()
    const timer = setInterval(capabilities.refresh, VOTING_SUPPORT_RETRY_MS)
    return () => clearInterval(timer)
  }, [capabilities, unknown])
  const hidden = !closed && poll.kind === 'undisclosed'
  const most = Math.min(poll.max_selections, poll.answers.length)
  const several = most > 1

  const vote = polls.votes.value.get(pollKey(ref))
  const sending = vote?.phase === 'sending'
  const mine =
    !closed && vote !== undefined && vote.phase !== 'failed'
      ? vote.answers
      : poll.my_answers
  // An edit of the poll can take away an answer that was picked here.
  const picked =
    votable && several && draft !== null
      ? draft.filter((id) => poll.answers.some((answer) => answer.id === id))
      : mine
  const changed = !sameAnswers(picked, mine)

  const send = (answers: readonly string[]) => {
    setDraft(null)
    inBackground(polls.vote(ref, answers, poll.my_answers))
  }
  const press = (id: string) => {
    if (sending) return
    if (!several) {
      if (!mine.includes(id)) send([id])
    } else if (picked.includes(id)) {
      setDraft(picked.filter((other) => other !== id))
    } else if (picked.length < most) {
      setDraft([...picked, id])
    }
  }

  const top = topAnswers(poll)
  return (
    <section class="poll" aria-labelledby={questionId} ref={card} tabIndex={-1}>
      <p class="poll-question" id={questionId}>
        {poll.question}
      </p>
      {votable && several && (
        <p class="poll-note">Choose up to {most} answers.</p>
      )}
      <ul class="poll-answers" role="list">
        {poll.answers.map((answer) => (
          <li key={answer.id}>
            <PollAnswer
              answer={answer}
              voterCount={poll.voter_count}
              picked={picked.includes(answer.id)}
              top={top.includes(answer)}
              unavailable={
                sending ||
                (several &&
                  picked.length >= most &&
                  !picked.includes(answer.id))
              }
              onPress={votable ? () => press(answer.id) : undefined}
            />
          </li>
        ))}
      </ul>
      {votable && (several || mine.length > 0) && (
        <div class="poll-controls">
          {several && changed && picked.length > 0 && (
            <button
              type="button"
              aria-disabled={sending}
              onClick={() => {
                if (!sending) send(picked)
              }}
            >
              {mine.length === 0 ? 'Vote' : 'Change vote'}
            </button>
          )}
          {several && changed && (
            <button type="button" class="ghost" onClick={() => setDraft(null)}>
              Cancel
            </button>
          )}
          {mine.length > 0 && (
            <button
              type="button"
              class="ghost"
              aria-disabled={sending}
              onClick={() => {
                if (!sending) send([])
              }}
            >
              Remove vote
            </button>
          )}
        </div>
      )}
      {hidden && (
        <p class="poll-note">
          Results are hidden until the poll ends.
          {votable &&
            ' Votes are not anonymous: people in this room can find out who voted for what.'}
        </p>
      )}
      <p class="poll-note">
        {closed && 'Poll ended · '}
        {poll.voter_count === 0
          ? 'No votes'
          : `${counted(poll.voter_count, 'person', 'people')} voted`}
      </p>
      <IncompleteNote poll={poll} />
      {unsupported && (
        <p class="poll-note">
          You can’t vote here yet: this Axon server doesn’t support it.
        </p>
      )}
      <p class="poll-note" role="status">
        {sending ? 'Sending your vote…' : ''}
      </p>
      {!closed && capabilities.polls.value === true && (
        <EndPoll
          pollRef={ref}
          creator={event.sender}
          hidden={hidden}
          card={card}
        />
      )}
      {vote?.phase === 'failed' && (
        <div class="poll-problem" role="alert">
          {vote.trustFailure !== undefined ? (
            <SendTrustRecovery
              accountId={ref.accountId}
              roomId={ref.roomId}
              failure={vote.trustFailure}
              onRetry={() => polls.vote(ref, vote.answers, poll.my_answers)}
            />
          ) : (
            <span class="error">{vote.message}</span>
          )}{' '}
          {votable && (
            <button
              type="button"
              class="ghost"
              onClick={() => send(vote.answers)}
            >
              Retry vote
            </button>
          )}
          <button
            type="button"
            class="ghost"
            onClick={() => polls.dismissVote(ref)}
          >
            Dismiss
          </button>
        </div>
      )}
      {poll.kind === 'disclosed' && poll.voter_count > 0 && (
        <PollVoters pollRef={ref} poll={poll} resolveName={resolveName} />
      )}
    </section>
  )
}

/** For what replaces a pressed button, whose focus goes with it. */
const takeFocus = (element: HTMLElement | null) => element?.focus()

/**
 * Ends an open poll, for those who may: whoever started it, and anyone who can
 * redact other people's messages in the room. An end cannot be taken back
 * here, so it is asked for twice.
 */
function EndPoll({
  pollRef,
  creator,
  hidden,
  card,
}: {
  pollRef: PollRef
  creator: string
  /** Ending it shows results nobody has seen. */
  hidden: boolean
  /** Outlasts these buttons, also once the poll has ended. */
  card: RefObject<HTMLElement>
}) {
  const { accounts, polls, redactPower, rooms } = useServices()
  const { accountId, roomId } = pollRef
  const [confirming, setConfirming] = useState(false)
  const cancelled = useRef(false)
  const ownUserId =
    accounts.accounts.value.find((row) => row.account_id === accountId)
      ?.user_id ??
    rooms.rooms.value.find(
      (room) => room.account_id === accountId && room.room_id === roomId,
    )?.account_user_id
  const own = ownUserId === creator
  useEffect(() => {
    if (!own) redactPower.ensure(accountId, roomId)
  }, [own, redactPower, accountId, roomId])

  const ending = polls.endings.value.get(pollKey(pollRef))
  const mayEnd = own || redactPower.mayRedactOthers(accountId, roomId) === true
  const busy = ending !== undefined && ending.phase !== 'failed'
  const keepFocus = useKeptFocus(
    card,
    busy ? 'busy' : (ending?.phase ?? 'open'),
  )
  // An end already sent still says how it went.
  if (!mayEnd && ending === undefined) return null
  const end = () => {
    keepFocus()
    setConfirming(false)
    return polls.end(pollRef)
  }
  return (
    <>
      <p class="poll-note" role="status">
        {busy ? 'Ending the poll…' : ''}
      </p>
      {ending?.phase === 'failed' ? (
        <div class="poll-problem" role="alert">
          {ending.trustFailure !== undefined ? (
            <SendTrustRecovery
              accountId={accountId}
              roomId={roomId}
              failure={ending.trustFailure}
              onRetry={end}
            />
          ) : (
            <span class="error">{ending.message}</span>
          )}{' '}
          <button
            type="button"
            class="ghost"
            onClick={() => inBackground(end())}
          >
            Try again
          </button>
          <button
            type="button"
            class="ghost"
            onClick={() => {
              keepFocus()
              polls.dismissEnd(pollRef)
            }}
          >
            Dismiss
          </button>
        </div>
      ) : busy ? null : confirming ? (
        // The question takes the focus, not an answer to it: the Enter that
        // asked can still be down, and would press the button it repeats on.
        <div
          class="poll-controls"
          role="group"
          aria-label="End this poll?"
          tabIndex={-1}
          ref={takeFocus}
        >
          <p class="poll-note">
            End this poll for everyone? Nobody can vote after that
            {hidden && ', and everyone sees the results'}.
          </p>
          <button
            type="button"
            class="danger"
            onClick={() => inBackground(end())}
          >
            End for everyone
          </button>
          <button
            type="button"
            class="ghost"
            onClick={() => {
              cancelled.current = true
              setConfirming(false)
            }}
          >
            Keep open
          </button>
        </div>
      ) : (
        <div class="poll-controls">
          <button
            type="button"
            class="ghost"
            ref={(element) => {
              // Once: it can come back later, while the focus is elsewhere.
              if (element === null || !cancelled.current) return
              cancelled.current = false
              takeFocus(element)
            }}
            onClick={() => setConfirming(true)}
          >
            End poll
          </button>
        </div>
      )}
    </>
  )
}

function PollAnswer({
  answer,
  voterCount,
  picked,
  top,
  unavailable,
  onPress,
}: {
  answer: PollAnswerDto
  voterCount: number
  picked: boolean
  top: boolean
  unavailable: boolean
  /** Absent when the poll cannot be voted in here. */
  onPress?: () => void
}) {
  const share =
    answer.count == null || voterCount === 0
      ? 0
      : Math.min(1, answer.count / voterCount)
  const content = (
    <>
      <span class="poll-answer-mark" aria-hidden="true">
        {picked ? '✓' : ''}
      </span>
      <span class="poll-answer-text">
        {answer.text}
        {picked && onPress === undefined && (
          <span class="badge poll-answer-badge">Your vote</span>
        )}
        {top && <span class="badge poll-answer-badge">Most votes</span>}
      </span>
      {answer.count != null && (
        <span class="poll-answer-count">{votesLabel(answer.count)}</span>
      )}
      {answer.count != null && (
        <span
          class="poll-answer-bar"
          aria-hidden="true"
          style={{ width: `${share * 100}%` }}
        />
      )}
    </>
  )
  const className = `poll-answer${picked ? ' picked' : ''}${top ? ' top' : ''}`
  return onPress === undefined ? (
    <div class={className}>{content}</div>
  ) : (
    <button
      type="button"
      class={className}
      aria-pressed={picked}
      // Not `disabled`, which would drop the focus a keyboard vote left here.
      aria-disabled={unavailable}
      onClick={() => {
        if (!unavailable) onPress()
      }}
    >
      {content}
    </button>
  )
}

/** Who voted for what, read when asked for: timeline rows do not carry it. */
function PollVoters({
  pollRef: { accountId, roomId, eventId },
  poll,
  resolveName = (userId) => userId,
}: {
  pollRef: PollRef
  poll: PollDto
  resolveName?: (userId: string) => string
}) {
  const { polls } = useServices()
  const listId = useId()
  const [open, setOpen] = useState(false)
  const [fetched, setFetched] = useState<PollDto | null>(null)
  const [failed, setFailed] = useState(false)
  const [attempt, setAttempt] = useState(0)
  const listed = poll.answers.some(({ voters }) => voters != null)
  useEffect(() => {
    // Each new `poll` is a new result, so the names are read again with it.
    if (!open || listed) return
    let current = true
    setFailed(false)
    inBackground(
      polls.read({ accountId, roomId, eventId }).then((read) => {
        if (!current) return
        if (read == null) setFailed(true)
        else setFetched(read)
      }),
    )
    return () => {
      current = false
    }
  }, [open, listed, poll, attempt, polls, accountId, roomId, eventId])
  const shown = listed ? poll : fetched

  return (
    <div class="poll-voters">
      <button
        type="button"
        class="ghost"
        aria-expanded={open}
        aria-controls={listId}
        onClick={() => setOpen(!open)}
      >
        {open ? 'Hide who voted' : 'Show who voted'}
      </button>
      <div id={listId} hidden={!open}>
        {open && failed && !listed ? (
          <p class="error" role="alert">
            Could not load who voted.{' '}
            <button
              type="button"
              class="ghost"
              onClick={() => setAttempt(attempt + 1)}
            >
              Retry
            </button>
          </p>
        ) : open && shown === null ? (
          <p class="poll-note">Loading…</p>
        ) : (
          open && (
            <dl>
              {shown?.answers.map(({ id, text, count, voters }) => {
                const names = (voters ?? []).map(resolveName)
                const more = (count ?? 0) - names.length
                return (
                  <div key={id}>
                    <dt>{text}</dt>
                    <dd>
                      {names.length > 0
                        ? names.join(', ')
                        : more > 0
                          ? votesLabel(more)
                          : 'No votes'}
                      {names.length > 0 && more > 0 && `, and ${more} more`}
                    </dd>
                  </div>
                )
              })}
            </dl>
          )
        )}
      </div>
    </div>
  )
}

/**
 * The closing row of a poll, worded from the poll and never from the event,
 * whose text its sender chose.
 */
export function PollEnd({ event }: { event: TimelineEvent }) {
  const poll = closedPoll(event)
  if (poll === null) {
    return <span class="muted placeholder">poll end (not confirmed)</span>
  }
  const top = topAnswers(poll)
  const path =
    poll.thread_root == null
      ? localRoomPath(event.account_id, event.room_id, poll.event_id)
      : localThreadEventPath(
          event.account_id,
          event.room_id,
          poll.thread_root,
          poll.event_id,
        )
  return (
    <div class="poll-end">
      <p>
        Poll ended: <a href={appUrl(path)}>{poll.question}</a>
      </p>
      {top.length > 0 ? (
        <p>
          {top.length === 1 ? 'Most votes: ' : 'Tied for most votes: '}
          <strong>{top.map(({ text }) => text).join(', ')}</strong> (
          {votesLabel(top[0].count ?? 0)}
          {top.length > 1 && ' each'})
        </p>
      ) : (
        poll.voter_count === 0 &&
        poll.undecryptable_count === 0 && <p class="poll-note">No votes</p>
      )}
      <IncompleteNote poll={poll} />
    </div>
  )
}
