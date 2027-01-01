import { computed, signal, type ReadonlySignal } from '@preact/signals'
import type { ApiClient } from '../api/client'
import type { components } from '../api/schema'
import {
  sendProblem,
  sendUnanswered,
  type SendProblem,
} from '../api/send-trust'
import { randomId } from '../random-id'

/** Where a new poll goes: a room, or a thread in it. */
export interface NewPollScope {
  accountId: string
  roomId: string
  threadRoot?: string
}

/** What the user has filled in. */
export interface PollForm {
  question: string
  /** One per field, including blank ones, which are not sent. */
  answers: readonly string[]
  kind: components['schemas']['PollKindDto']
  /** As picked. More than there are answers means all of them. */
  maxSelections: number
}

export interface NewPoll {
  form: PollForm
  /** The event it replies to. */
  replyTo?: string
  sending: boolean
  /** Why the last try failed, until the next one. */
  problem?: SendProblem
}

/**
 * Polls not sent yet, one per room or thread (ADR 0155 step 4).
 *
 * What the user typed lives here and not in the dialog, so that it survives a
 * failed send, a closed dialog and a change of room. It is gone after a send
 * that worked, a discard, a sign-out or a reload.
 */
export interface NewPollsStore {
  drafts: ReadonlySignal<ReadonlyMap<string, NewPoll>>
  /** The scope whose dialog is open, as `newPollKey` names it. */
  open: ReadonlySignal<string | null>
  /**
   * Open the dialog on the scope's draft, or on a new one. `question` and
   * `replyTo` replace the draft's when given. False while its poll is being
   * sent.
   */
  start(
    scope: NewPollScope,
    given?: { question?: string; replyTo?: string },
  ): boolean
  /** Close the scope's dialog. A draft with nothing typed is forgotten. */
  close(scope: NewPollScope): void
  change(scope: NewPollScope, update: (form: PollForm) => PollForm): void
  /** Close the dialog and send the draft. Resolves to whether it was sent. */
  send(scope: NewPollScope): Promise<boolean>
  discard(scope: NewPollScope): void
  /** Forget everything, as at sign-out. */
  reset(): void
}

/** The server's limits, which are the MSC's (`MAX_ANSWERS`, ADR 0155). */
export const MIN_POLL_ANSWERS = 2
export const MAX_POLL_ANSWERS = 20

const EMPTY_FORM: PollForm = {
  question: '',
  answers: ['', ''],
  kind: 'disclosed',
  maxSelections: 1,
}

export function newPollKey(scope: NewPollScope): string {
  return `${scope.accountId}\0${scope.roomId}\0${scope.threadRoot ?? ''}`
}

/** The answers that would be sent. */
export function filledAnswers(form: PollForm): string[] {
  return form.answers.map((answer) => answer.trim()).filter(Boolean)
}

/** What the form still needs before it can be sent, or `null`. */
export function formProblem(form: PollForm): string | null {
  if (form.question.trim() === '') return 'Enter a question.'
  if (filledAnswers(form).length < MIN_POLL_ANSWERS)
    return `Enter at least ${MIN_POLL_ANSWERS} answers.`
  return null
}

const isBlank = (form: PollForm) =>
  form.question.trim() === '' && filledAnswers(form).length === 0

export function createNewPollsStore(api: ApiClient): NewPollsStore {
  const drafts = signal<ReadonlyMap<string, NewPoll>>(new Map())
  const open = signal<string | null>(null)
  /**
   * The last request for each draft. Sent again unchanged, it keeps its
   * transaction, so that the server can join it to a first send that worked
   * without our hearing of it.
   */
  const attempts = new Map<string, { request: string; txnId: string }>()
  /** Bumped by `reset`, so that nothing from before it is applied. */
  let generation = 0

  function set(key: string, draft: NewPoll | null): void {
    const next = new Map(drafts.peek())
    if (draft === null) {
      next.delete(key)
      attempts.delete(key)
    } else {
      next.set(key, draft)
    }
    drafts.value = next
  }

  function closeDialog(key: string): void {
    if (open.peek() === key) open.value = null
  }

  return {
    drafts: computed(() => drafts.value),
    open: computed(() => open.value),

    start(scope, given = {}) {
      const key = newPollKey(scope)
      const draft = drafts.peek().get(key)
      if (draft?.sending === true) return false
      const form = draft?.form ?? EMPTY_FORM
      set(key, {
        ...draft,
        sending: false,
        form: { ...form, question: given.question ?? form.question },
        replyTo: given.replyTo ?? draft?.replyTo,
      })
      open.value = key
      return true
    },

    close(scope) {
      const key = newPollKey(scope)
      if (open.peek() !== key) return
      open.value = null
      const draft = drafts.peek().get(key)
      if (draft === undefined) return
      if (isBlank(draft.form)) set(key, null)
      // The reply belongs to this opening, unless a send of it failed.
      else if (draft.problem === undefined)
        set(key, { ...draft, replyTo: undefined })
    },

    change(scope, update) {
      const key = newPollKey(scope)
      const draft = drafts.peek().get(key)
      if (draft !== undefined && !draft.sending)
        set(key, { ...draft, form: update(draft.form) })
    },

    async send(scope) {
      const key = newPollKey(scope)
      const draft = drafts.peek().get(key)
      if (draft === undefined || draft.sending) return false
      const { form, replyTo } = draft
      if (formProblem(form) !== null) return false
      const answers = filledAnswers(form)
      const body = {
        question: form.question.trim(),
        answers,
        kind: form.kind,
        max_selections: Math.min(form.maxSelections, answers.length),
        reply_to: replyTo,
        thread_root: scope.threadRoot,
      }
      const request = JSON.stringify(body)
      const last = attempts.get(key)
      const txnId = last?.request === request ? last.txnId : randomId()
      attempts.set(key, { request, txnId })
      closeDialog(key)
      set(key, { form, replyTo, sending: true })
      const started = generation
      let problem: SendProblem
      try {
        const { data, error, response } = await api.POST(
          '/v1/accounts/{account_id}/rooms/{room_id}/polls',
          {
            params: {
              path: { account_id: scope.accountId, room_id: scope.roomId },
            },
            body: { ...body, txn_id: txnId },
          },
        )
        if (generation !== started) return false
        if (data !== undefined) {
          set(key, null)
          return true
        }
        problem = sendProblem('Your poll', response.status, error)
      } catch (cause) {
        if (generation !== started) return false
        problem = sendUnanswered('Your poll', cause)
      }
      set(key, { form, replyTo, sending: false, problem })
      return false
    },

    discard(scope) {
      const key = newPollKey(scope)
      if (drafts.peek().get(key)?.sending === true) return
      closeDialog(key)
      set(key, null)
    },

    reset() {
      generation += 1
      attempts.clear()
      // Guarded, because this runs in an effect (`connectPolls`).
      if (drafts.peek().size > 0) drafts.value = new Map()
      if (open.peek() !== null) open.value = null
    },
  }
}
