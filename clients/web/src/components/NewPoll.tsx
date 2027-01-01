import {
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'preact/hooks'
import { inBackground } from '../api/client'
import { useServices } from '../services'
import { useShortcuts } from '../shortcuts'
import {
  filledAnswers,
  formProblem,
  MAX_POLL_ANSWERS,
  MIN_POLL_ANSWERS,
  newPollKey,
  type NewPoll,
  type NewPollScope,
  type PollForm,
} from '../stores/new-polls'
import { BodyPortal } from './BodyPortal'
import { SendTrustRecovery } from './SendTrustRecovery'
import { useKeptFocus } from './use-kept-focus'
import type { ComposerAction } from './use-message-composer'
import { useModalFocus } from './use-modal-focus'

/**
 * What a composer needs to create polls (ADR 0155 step 4): the dialog while it
 * is open and, above the composer, a poll that is being sent or that failed.
 * The poll itself is in the `newPolls` store, which keeps it across both.
 */
export function NewPollArea({
  accountId,
  roomId,
  threadRoot,
  action,
  setAction,
  onMutation,
}: NewPollScope & {
  action: ComposerAction | null
  setAction: (action: ComposerAction | null) => void
  onMutation?: () => void
}) {
  const { newPolls } = useServices()
  const scope = useMemo(
    () => ({ accountId, roomId, threadRoot }),
    [accountId, roomId, threadRoot],
  )
  const area = useRef<HTMLDivElement>(null)
  // The dialog belongs to the composer it was opened from.
  useEffect(() => () => newPolls.close(scope), [newPolls, scope])

  const key = newPollKey(scope)
  const poll = newPolls.drafts.value.get(key)
  const open = newPolls.open.value === key
  const problem = poll?.problem
  const keepFocus = useKeptFocus(
    area,
    poll?.sending ? 'sending' : problem ? 'failed' : 'none',
  )

  const send = () => {
    keepFocus()
    return newPolls.send(scope).then((sent) => {
      if (sent) onMutation?.()
    })
  }
  const retry = async () => {
    // A failed poll can have been emptied in the dialog since.
    if (poll !== undefined && formProblem(poll.form) === null) await send()
    else newPolls.start(scope)
  }
  const discard = () => {
    keepFocus()
    newPolls.discard(scope)
  }
  return (
    // Always here, so that the focus has somewhere to be once the poll is gone.
    <div class="new-poll-area" ref={area} tabIndex={-1}>
      {poll !== undefined && open ? (
        <NewPollDialog
          poll={poll}
          onChange={(update) => newPolls.change(scope, update)}
          onClose={() => newPolls.close(scope)}
          onDiscard={discard}
          onSend={() => {
            // As for a message, the reply banner goes with the send. A poll that
            // failed earlier can be a reply to something else.
            if (
              action?.kind === 'reply' &&
              action.event.event_id === poll.replyTo
            )
              setAction(null)
            inBackground(send())
          }}
          restoreTo={() => area.current}
        />
      ) : null}
      {poll !== undefined && (poll.sending || problem !== undefined) && (
        <div
          class="new-poll-status"
          role={problem === undefined ? 'status' : 'alert'}
        >
          {problem === undefined ? (
            <span>Sending your poll…</span>
          ) : (
            <>
              {problem.trustFailure !== undefined ? (
                <SendTrustRecovery
                  accountId={accountId}
                  roomId={roomId}
                  failure={problem.trustFailure}
                  onRetry={retry}
                />
              ) : (
                <span class="error">{problem.message}</span>
              )}
              <span class="muted new-poll-question">{poll.form.question}</span>
              <span class="new-poll-status-actions">
                <button type="button" onClick={() => inBackground(retry())}>
                  Retry
                </button>
                <button
                  type="button"
                  class="ghost"
                  onClick={() => newPolls.start(scope)}
                >
                  Edit poll
                </button>
                <button type="button" class="ghost" onClick={discard}>
                  Discard
                </button>
              </span>
            </>
          )}
        </div>
      )}
    </div>
  )
}

function NewPollDialog({
  poll: { form, replyTo, problem },
  onChange,
  onClose,
  onDiscard,
  onSend,
  restoreTo,
}: {
  poll: NewPoll
  onChange: (update: (form: PollForm) => PollForm) => void
  onClose: () => void
  onDiscard: () => void
  onSend: () => void
  /** Takes the focus on close if what opened the dialog is gone. */
  restoreTo: () => HTMLElement | null
}) {
  const titleId = useId()
  const questionId = useId()
  const problemId = useId()
  const question = useRef<HTMLInputElement>(null)
  const answers = useRef<HTMLFieldSetElement>(null)
  const opener = useRef(document.activeElement)
  const [tried, setTried] = useState(false)
  /** The answer field to focus once it has rendered. */
  const [focusAnswer, setFocusAnswer] = useState<number | null>(null)
  const { containerRef } = useModalFocus<HTMLDivElement>({
    initialFocus: () => question.current,
    restoreTo: () => (opener.current?.isConnected ? null : restoreTo()),
  })
  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        onClose()
      },
    },
    { whileTyping: true, capture: true },
  )

  const answerFields = () => [
    ...(answers.current?.querySelectorAll<HTMLInputElement>('input') ?? []),
  ]
  // Before the next keystroke can arrive, which an effect after paint is not.
  useLayoutEffect(() => {
    if (focusAnswer === null) return
    answerFields()[focusAnswer]?.focus()
    setFocusAnswer(null)
  }, [focusAnswer])

  const filled = filledAnswers(form).length
  const choices = Math.max(MIN_POLL_ANSWERS, filled)
  const missing = tried ? formProblem(form) : null
  const change = (part: Partial<PollForm>) =>
    onChange((current) => ({ ...current, ...part }))
  const addAnswer = () => {
    if (form.answers.length >= MAX_POLL_ANSWERS) return
    onChange((current) => ({ ...current, answers: [...current.answers, ''] }))
    setFocusAnswer(form.answers.length)
  }
  /**
   * Enter moves on through the text fields and does nothing on the checkbox:
   * only the button sends to the room.
   */
  const onEnter = (go: () => void) => (event: KeyboardEvent) => {
    if (event.key !== 'Enter' || event.isComposing || event.keyCode === 229)
      return
    event.preventDefault()
    go()
  }

  return (
    <BodyPortal>
      <div
        ref={containerRef}
        class="overlay"
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
      >
        <form
          class="overlay-panel new-poll-dialog"
          onSubmit={(event) => {
            event.preventDefault()
            if (formProblem(form) === null) {
              onSend()
              return
            }
            setTried(true)
            if (form.question.trim() === '') question.current?.focus()
            else
              answerFields()
                .find(({ value }) => !value.trim())
                ?.focus()
          }}
        >
          <div class="overlay-head">
            <h2 id={titleId}>New poll</h2>
            <button type="button" class="ghost" onClick={onClose}>
              Close
            </button>
          </div>
          {replyTo !== undefined && (
            <p class="muted">This poll will be sent as a reply.</p>
          )}
          <label for={questionId}>Question</label>
          <input
            ref={question}
            id={questionId}
            type="text"
            autocomplete="off"
            enterkeyhint="next"
            value={form.question}
            aria-describedby={missing === null ? undefined : problemId}
            onInput={(event) => change({ question: event.currentTarget.value })}
            onKeyDown={onEnter(() => setFocusAnswer(0))}
          />
          <fieldset ref={answers} class="new-poll-answers">
            <legend>Answers</legend>
            {form.answers.map((answer, index) => (
              <div class="new-poll-answer" key={index}>
                <input
                  type="text"
                  autocomplete="off"
                  enterkeyhint="next"
                  aria-label={`Answer ${index + 1}`}
                  value={answer}
                  onInput={(event) => {
                    const { value } = event.currentTarget
                    onChange((current) => ({
                      ...current,
                      answers: current.answers.map((other, i) =>
                        i === index ? value : other,
                      ),
                    }))
                  }}
                  onKeyDown={onEnter(() => {
                    if (index + 1 < form.answers.length)
                      setFocusAnswer(index + 1)
                    else if (answer.trim() !== '') addAnswer()
                  })}
                />
                {form.answers.length > MIN_POLL_ANSWERS && (
                  <button
                    type="button"
                    class="ghost"
                    aria-label={`Remove answer ${index + 1}`}
                    title="Remove"
                    onClick={() => {
                      onChange((current) => ({
                        ...current,
                        answers: current.answers.filter((_, i) => i !== index),
                      }))
                      setFocusAnswer(Math.max(0, index - 1))
                    }}
                  >
                    ✕
                  </button>
                )}
              </div>
            ))}
            {form.answers.length < MAX_POLL_ANSWERS ? (
              <button type="button" class="ghost" onClick={addAnswer}>
                Add answer
              </button>
            ) : (
              <p class="muted">A poll can have {MAX_POLL_ANSWERS} answers.</p>
            )}
          </fieldset>
          <label class="new-poll-choices">
            Answers each person can pick{' '}
            <select
              value={String(Math.min(form.maxSelections, choices))}
              onChange={(event) =>
                change({ maxSelections: Number(event.currentTarget.value) })
              }
            >
              {Array.from({ length: choices }, (_, index) => (
                <option key={index} value={String(index + 1)}>
                  {index === 0 ? 'One' : `Up to ${index + 1}`}
                </option>
              ))}
            </select>
          </label>
          <label class="setting-row">
            <input
              type="checkbox"
              checked={form.kind === 'undisclosed'}
              onChange={(event) =>
                change({
                  kind: event.currentTarget.checked
                    ? 'undisclosed'
                    : 'disclosed',
                })
              }
              onKeyDown={onEnter(() => {})}
            />
            Hide results until the poll ends
          </label>
          <p class="muted new-poll-note">
            Votes are not anonymous: people in this room can find out who voted
            for what.
          </p>
          {(missing ?? problem?.message) !== undefined && (
            <p class="error" role="alert" id={problemId}>
              {missing ?? problem?.message}
            </p>
          )}
          <div class="dialog-actions">
            {(form.question.trim() !== '' || filled > 0) && (
              <button type="button" class="ghost" onClick={onDiscard}>
                Discard
              </button>
            )}
            <button type="submit">Send poll</button>
          </div>
        </form>
      </div>
    </BodyPortal>
  )
}
