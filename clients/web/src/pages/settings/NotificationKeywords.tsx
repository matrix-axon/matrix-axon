import { useEffect, useId, useRef, useState } from 'preact/hooks'
import { InfoPopover } from '../../components/InfoPopover'
import type {
  NotificationDefaultsChoice,
  NotificationDefaultsState,
} from '../../stores/notification-defaults'

/**
 * The keywords (ADR 0145 § 1) of one account, or of any account when `all`,
 * each with a button to remove it, and a field to add one. Saving and failures
 * are reported by the group this is in.
 */
export function NotificationKeywords({
  keywords,
  states,
  all = false,
  onChoose,
}: {
  keywords: readonly string[]
  /** The accounts a change here is written to. */
  states: readonly NotificationDefaultsState[]
  all?: boolean
  onChoose: (choice: NotificationDefaultsChoice) => void
}) {
  const id = useId()
  const name = useRef<HTMLSpanElement>(null)
  const saving = states.some((state) => state.saving !== null)

  return (
    <div class="notification-keywords" role="group" aria-labelledby={id}>
      <div class="info-heading">
        <span id={id} ref={name} tabIndex={-1}>
          Keywords
        </span>
        <InfoPopover label="About keywords" noteLabel="Keywords">
          A message containing a keyword notifies you in every room that is not
          muted. Capital letters make no difference. Use * for any text and ?
          for any one character.
        </InfoPopover>
      </div>
      {keywords.length === 0 ? (
        <p class="muted">No keywords.</p>
      ) : (
        <ul class="notification-keyword-list">
          {keywords.map((keyword) => (
            <li key={keyword}>
              <bdi>{keyword}</bdi>
              <button
                type="button"
                class="notification-keyword-remove"
                aria-label={`Remove ${keyword}${all ? ' from every account' : ''}`}
                disabled={saving}
                onClick={() => {
                  // The button goes away with its keyword, and focus with it.
                  name.current?.focus()
                  onChoose({ removeKeyword: keyword })
                }}
              >
                ×
              </button>
            </li>
          ))}
        </ul>
      )}
      <AddKeyword
        label={all ? 'Add a keyword to every account' : 'Add a keyword'}
        states={states}
        onChoose={onChoose}
      />
    </div>
  )
}

/**
 * The field that adds a keyword, to one account or to all of `states`. What
 * was typed stays until it is added everywhere, so a refused or failed one can
 * be corrected and sent again; an account that has it already is unchanged.
 */
function AddKeyword({
  label,
  states,
  onChoose,
}: {
  label: string
  states: readonly NotificationDefaultsState[]
  onChoose: (choice: NotificationDefaultsChoice) => void
}) {
  const id = useId()
  const [text, setText] = useState('')
  // The choice this field last sent, until it lands or the text is edited.
  const [sent, setSent] = useState<NotificationDefaultsChoice | null>(null)
  const saving = states.some((state) => state.saving !== null)
  const failed =
    sent !== null && states.some((state) => state.failure?.choice === sent)

  // A failure that a later read clears had landed after all, so this also
  // empties the field then.
  useEffect(() => {
    if (sent === null || saving || failed) return
    setSent(null)
    setText('')
  }, [sent, saving, failed])

  return (
    <form
      class="notification-keyword-form"
      onSubmit={(event) => {
        event.preventDefault()
        const keyword = text.trim()
        if (keyword === '' || saving) return
        const choice = { addKeyword: keyword }
        setSent(choice)
        onChoose(choice)
      }}
    >
      <label for={id}>{label}</label>
      <div class="notification-keyword-field">
        <input
          id={id}
          type="text"
          value={text}
          // Not disabled, which would drop focus between two keywords.
          readOnly={saving}
          autocomplete="off"
          autocapitalize="none"
          spellcheck={false}
          enterkeyhint="done"
          onInput={(event) => {
            setText(event.currentTarget.value)
            setSent(null)
          }}
        />
        <button type="submit" disabled={saving || text.trim() === ''}>
          Add
        </button>
      </div>
    </form>
  )
}
