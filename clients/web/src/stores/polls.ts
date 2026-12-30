import { computed, signal, type ReadonlySignal } from '@preact/signals'
import {
  apiErrorCode,
  apiErrorMessage,
  inBackground,
  requestFailureMessage,
  type ApiClient,
} from '../api/client'
import { sendTrustFailure, type SendTrustFailure } from '../api/send-trust'
import { perfMark } from '../perf'
import type { PollDto } from '../polls'
import { randomId } from '../random-id'
import { semaphore } from '../semaphore'

/** A poll, by its start event. */
export interface PollRef {
  accountId: string
  roomId: string
  eventId: string
}

/** A view of polls that wants them kept current. */
export interface PollHolder {
  holdsPoll(ref: PollRef): boolean
  /** `null`: there is no such poll any more, as when its start was deleted. */
  applyPoll(ref: PollRef, poll: PollDto | null): void
}

/**
 * A vote this client sent. `sent` lasts until a read of the poll shows it,
 * which takes one trip through the homeserver's sync.
 */
export interface PollVote {
  phase: 'sending' | 'sent' | 'failed'
  answers: readonly string[]
  /** Kept for a retry, so that the server can join it to a first send. */
  txnId: string
  message?: string
  trustFailure?: SendTrustFailure
}

/**
 * Keeps the polls on screen current, and votes (ADR 0155 sections 6 and 7).
 *
 * Poll data lives on the event rows, where the timeline reads put it. This
 * store holds none: it reads a poll again when `poll.changed` names it and
 * hands the result to every holder, so that a poll shown in the room and in a
 * thread is read once.
 *
 * Freshness: `poll.changed` while connected. After a reconnect the views load
 * their newest page again, and ask here for the polls outside it.
 */
export interface PollsStore {
  attach(holder: PollHolder): () => void
  /** A `poll.changed` frame named this poll. */
  changed(ref: PollRef): void
  /** Read the poll again and give the result to its holders. */
  refresh(ref: PollRef): void
  /** The point in the stream of changes that `changedSince` compares with. */
  mark(): number
  /**
   * Whether the poll changed after `mark`, so that a page requested then may
   * hold an older result than the one it replaces.
   */
  changedSince(ref: PollRef, mark: number): boolean
  /** One read, with voters. `null`: no such poll. `undefined`: it failed. */
  read(ref: PollRef): Promise<PollDto | null | undefined>
  /** Votes not yet seen in a read, by `pollKey`. */
  votes: ReadonlySignal<ReadonlyMap<string, PollVote>>
  /** Replace the account's vote; no answers withdraws it. */
  vote(ref: PollRef, answers: readonly string[]): Promise<void>
  /** Forget a failed vote. */
  dismissVote(ref: PollRef): void
  /** Forget everything, as at sign-out. */
  reset(): void
}

export function pollKey({ accountId, roomId, eventId }: PollRef): string {
  return `${accountId}\0${roomId}\0${eventId}`
}

/** The least time between two reads of one poll, while votes pour in. */
export const POLL_READ_SPACING_MS = 500
/** How long to wait before the one retry of a read that failed. */
export const POLL_READ_RETRY_MS = 5_000
/** How long a sent vote is shown before what the server says wins. */
export const SENT_VOTE_MS = 15_000
/** Reads in flight at once, across all polls. */
const POLL_READS = 2
/** Changed polls remembered for `changedSince`. */
const REMEMBERED_CHANGES = 200

export function createPollsStore(api: ApiClient): PollsStore {
  const holders = new Set<PollHolder>()
  const reads = semaphore(POLL_READS)
  /** Polls being read, and whether each changed again meanwhile. */
  const jobs = new Map<string, { again: boolean }>()
  /** When each poll last changed, least recent first. */
  const changes = new Map<string, number>()
  let changeCount = 0
  /** The newest change dropped from `changes`. */
  let forgotten = 0
  const votes = signal<ReadonlyMap<string, PollVote>>(new Map())
  /** Bumped by `reset`, so that nothing from before it is applied. */
  let generation = 0

  const isHeld = (ref: PollRef) =>
    [...holders].some((holder) => holder.holdsPoll(ref))

  async function read(ref: PollRef): Promise<PollDto | null | undefined> {
    const poll = await reads.run(async () => {
      try {
        const { data, response } = await api.GET(
          '/v1/accounts/{account_id}/events/{event_id}/poll',
          {
            params: {
              path: { account_id: ref.accountId, event_id: ref.eventId },
            },
          },
        )
        if (data !== undefined) return data.data
        return response.status === 404 ? null : undefined
      } catch {
        return undefined
      }
    })
    perfMark('poll:read', {
      roomId: ref.roomId,
      pollId: ref.eventId,
      ok: poll !== undefined,
    })
    return poll
  }

  function refresh(ref: PollRef): void {
    const key = pollKey(ref)
    const running = jobs.get(key)
    if (running !== undefined) {
      running.again = true
      return
    }
    const job = { again: false }
    jobs.set(key, job)
    inBackground(
      keepReading(ref, job).finally(() => {
        if (jobs.get(key) === job) jobs.delete(key)
      }),
    )
  }

  /**
   * Read until the poll has not changed since the read began. The first read
   * goes out at once; a burst of votes after it shares the next one.
   */
  async function keepReading(
    ref: PollRef,
    job: { again: boolean },
  ): Promise<void> {
    const started = generation
    for (let failed = false; ;) {
      job.again = false
      const poll = await read(ref)
      if (generation !== started) return
      if (poll === undefined) {
        // One retry, unless a change has asked for another read anyway.
        if (failed && !job.again) return
        failed = true
      } else {
        failed = false
        for (const holder of holders) holder.applyPoll(ref, poll)
        if (!job.again) return
      }
      await new Promise((resolve) =>
        setTimeout(resolve, failed ? POLL_READ_RETRY_MS : POLL_READ_SPACING_MS),
      )
      if (generation !== started || !isHeld(ref)) return
    }
  }

  function setVote(key: string, vote: PollVote | null): void {
    const next = new Map(votes.peek())
    if (vote === null) next.delete(key)
    else next.set(key, vote)
    votes.value = next
  }

  return {
    attach(holder) {
      holders.add(holder)
      return () => {
        holders.delete(holder)
      }
    },

    changed(ref) {
      const key = pollKey(ref)
      changeCount += 1
      changes.delete(key)
      changes.set(key, changeCount)
      if (changes.size > REMEMBERED_CHANGES) {
        const [oldest, at] = changes.entries().next().value!
        changes.delete(oldest)
        forgotten = at
      }
      if (isHeld(ref)) refresh(ref)
    },

    refresh,
    mark: () => changeCount,
    changedSince: (ref, mark) =>
      (changes.get(pollKey(ref)) ?? forgotten) > mark,
    read,

    votes: computed(() => votes.value),

    async vote(ref, answers) {
      const key = pollKey(ref)
      const last = votes.peek().get(key)
      // One at a time: the homeserver orders votes as they reach it, so two in
      // flight could leave the earlier one standing.
      if (last?.phase === 'sending') return
      const txnId =
        last?.phase === 'failed' &&
        JSON.stringify(last.answers) === JSON.stringify(answers)
          ? last.txnId
          : randomId()
      const started = generation
      const settle = (vote: PollVote) => {
        if (generation !== started) return
        setVote(key, vote)
        refresh(ref)
      }
      setVote(key, { phase: 'sending', answers, txnId })
      try {
        const { data, error, response } = await api.POST(
          '/v1/accounts/{account_id}/rooms/{room_id}/polls/{event_id}/votes',
          {
            params: {
              path: {
                account_id: ref.accountId,
                room_id: ref.roomId,
                event_id: ref.eventId,
              },
            },
            body: { answer_ids: [...answers], txn_id: txnId },
          },
        )
        if (data === undefined) {
          settle({
            phase: 'failed',
            answers,
            txnId,
            message:
              apiErrorCode(error) === 'poll_closed'
                ? 'The poll has ended, so your vote was not sent.'
                : response.status >= 500 || response.status === 409
                  ? `Your vote may not have been sent: ${apiErrorMessage(error)}`
                  : `Your vote was not sent: ${apiErrorMessage(error)}`,
            trustFailure: sendTrustFailure(response.status, error),
          })
          return
        }
      } catch (cause) {
        settle({
          phase: 'failed',
          answers,
          txnId,
          message: `Your vote may not have been sent: ${requestFailureMessage(cause)}`,
        })
        return
      }
      const sent: PollVote = { phase: 'sent', answers, txnId }
      settle(sent)
      setTimeout(() => {
        // A vote from another device can replace this one before any read
        // shows it.
        if (votes.peek().get(key) === sent) setVote(key, null)
      }, SENT_VOTE_MS)
    },

    dismissVote(ref) {
      const key = pollKey(ref)
      if (votes.peek().get(key)?.phase === 'failed') setVote(key, null)
    },

    reset() {
      generation += 1
      jobs.clear()
      changes.clear()
      forgotten = changeCount
      // Guarded, because this runs in an effect (`connectPolls`).
      if (votes.peek().size > 0) votes.value = new Map()
    },
  }
}
