import { computed, signal, type ReadonlySignal } from '@preact/signals'
import {
  apiErrorCode,
  apiErrorMessage,
  inBackground,
  isTransientStatus,
  requestFailureMessage,
  type ApiClient,
} from '../api/client'
import { sendTrustFailure, type SendTrustFailure } from '../api/send-trust'
import { perfMark } from '../perf'
import { sameAnswers, type PollDto } from '../polls'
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
 * A vote this client sent. `sent` lasts `SENT_VOTE_MS`, time for the vote to
 * come back through the homeserver's sync. `failed` lasts until the user
 * retries or dismisses it, or the server shows that the vote arrived after all.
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
 * their newest page again, and ask here for every other poll they hold,
 * whether or not that page came or could be used.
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
  /**
   * A timeline page showed these as the account's answers, as a read here
   * does: it can settle a vote that failed.
   */
  seen(ref: PollRef, answers: readonly string[]): void
  /** The last vote in each poll, while it says more than the poll does. */
  votes: ReadonlySignal<ReadonlyMap<string, PollVote>>
  /**
   * Replace the account's vote; no answers withdraws it. `current` is what the
   * server last showed as the account's answers.
   */
  vote(
    ref: PollRef,
    answers: readonly string[],
    current: readonly string[],
  ): Promise<void>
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
/** The wait after a read that failed. It doubles with each failure in a row. */
export const POLL_READ_RETRY_MS = 5_000
/** The longest of those waits. */
export const POLL_READ_RETRY_MAX_MS = 60_000
/** How long a sent vote is shown before what the server says wins. */
export const SENT_VOTE_MS = 15_000
/** Reads in flight at once, across all polls. */
const POLL_READS = 2
/** Changed polls remembered for `changedSince`. */
const REMEMBERED_CHANGES = 200

/** The reading of one poll. */
interface PollJob {
  /** It changed again since the last read began. */
  again: boolean
  /** End the wait after a failed read. */
  wake: () => void
}

export function createPollsStore(api: ApiClient): PollsStore {
  const holders = new Set<PollHolder>()
  const reads = semaphore(POLL_READS)
  const jobs = new Map<string, PollJob>()
  /** When each poll last changed, least recent first. */
  const changes = new Map<string, number>()
  let changeCount = 0
  /** The newest change dropped from `changes`. */
  let forgotten = 0
  const votes = signal<ReadonlyMap<string, PollVote>>(new Map())
  /**
   * The polls whose last vote differs from an answer the server gave at or
   * after its sending. Only then does a matching answer show that the vote
   * arrived. Otherwise it may be older than the vote: when a first vote has not
   * synced and its removal fails, the server still shows no vote.
   */
  const outdated = new Set<string>()
  /** Bumped by `reset`, so that nothing from before it is applied. */
  let generation = 0

  const isHeld = (ref: PollRef) =>
    [...holders].some((holder) => holder.holdsPoll(ref))

  /** `retry`: the failure says nothing about the poll, so ask again. */
  async function readOnce(
    ref: PollRef,
  ): Promise<{ poll: PollDto | null } | { poll: undefined; retry: boolean }> {
    const result = await reads.run(async () => {
      try {
        const { data, response } = await api.GET(
          '/v1/accounts/{account_id}/events/{event_id}/poll',
          {
            params: {
              path: { account_id: ref.accountId, event_id: ref.eventId },
            },
          },
        )
        if (data !== undefined) return { poll: data.data }
        if (response.status === 404) return { poll: null }
        return { poll: undefined, retry: isTransientStatus(response.status) }
      } catch {
        return { poll: undefined, retry: true }
      }
    })
    perfMark('poll:read', {
      roomId: ref.roomId,
      pollId: ref.eventId,
      ok: result.poll !== undefined,
    })
    return result
  }

  function refresh(ref: PollRef): void {
    const key = pollKey(ref)
    const running = jobs.get(key)
    if (running !== undefined) {
      running.again = true
      running.wake()
      return
    }
    const job: PollJob = { again: false, wake: () => {} }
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
   *
   * A read that fails is tried again for as long as something shows the poll:
   * a live end stays hidden, and its room unread, until one succeeds.
   */
  async function keepReading(ref: PollRef, job: PollJob): Promise<void> {
    const started = generation
    for (let failures = 0; ;) {
      job.again = false
      const result = await readOnce(ref)
      if (generation !== started) return
      if (result.poll !== undefined) {
        failures = 0
        for (const holder of holders) holder.applyPoll(ref, result.poll)
        if (result.poll !== null) seen(ref, result.poll.my_answers)
        if (!job.again) return
      } else if (result.retry) {
        failures += 1
      } else if (!job.again) {
        return
      }
      if (failures > 0 && !job.again) {
        // A change meanwhile ends the wait: the server may well be back.
        await new Promise<void>((resolve) => {
          const timer = setTimeout(
            resolve,
            Math.min(
              POLL_READ_RETRY_MS * 2 ** (failures - 1),
              POLL_READ_RETRY_MAX_MS,
            ),
          )
          job.wake = () => {
            clearTimeout(timer)
            resolve()
          }
        })
        job.wake = () => {}
      }
      if (job.again) {
        await new Promise((resolve) =>
          setTimeout(resolve, POLL_READ_SPACING_MS),
        )
      }
      if (generation !== started || !isHeld(ref)) return
    }
  }

  function setVote(key: string, vote: PollVote | null): void {
    const next = new Map(votes.peek())
    if (vote === null) next.delete(key)
    else next.set(key, vote)
    votes.value = next
  }

  function seen(ref: PollRef, answers: readonly string[]): void {
    const key = pollKey(ref)
    const last = votes.peek().get(key)
    if (last === undefined) return
    if (!sameAnswers(last.answers, answers)) outdated.add(key)
    else if (last.phase === 'failed' && outdated.has(key)) setVote(key, null)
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
    read: async (ref) => (await readOnce(ref)).poll,

    seen,
    votes: computed(() => votes.value),

    async vote(ref, answers, current) {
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
      if (sameAnswers(answers, current)) outdated.delete(key)
      else outdated.add(key)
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
      for (const job of jobs.values()) job.wake()
      jobs.clear()
      changes.clear()
      outdated.clear()
      forgotten = changeCount
      // Guarded, because this runs in an effect (`connectPolls`).
      if (votes.peek().size > 0) votes.value = new Map()
    },
  }
}
