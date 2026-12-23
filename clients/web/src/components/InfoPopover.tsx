import type { ComponentChildren } from 'preact'
import { useEffect, useId, useRef, useState } from 'preact/hooks'
import { useBackDismiss } from '../back-dismiss'

/**
 * A small "i" button that opens a note over the page. Escape, Close, or a
 * press anywhere else closes it.
 *
 * Put it in an `.info-heading` beside what it explains: the note hangs below
 * that row and is no wider than it.
 */
export function InfoPopover({
  label,
  noteLabel,
  children,
}: {
  /** What the button is called, e.g. "About gestures". */
  label: string
  /** What the open note is called. */
  noteLabel: string
  children: ComponentChildren
}) {
  const [open, setOpen] = useState(false)
  const container = useRef<HTMLDivElement>(null)
  const button = useRef<HTMLButtonElement>(null)
  const id = useId()

  const close = () => {
    setOpen(false)
    button.current?.focus()
  }
  useBackDismiss(open, close)

  useEffect(() => {
    if (!open) {
      return
    }
    const closeOnOutsidePointer = (event: PointerEvent) => {
      if (
        event.target instanceof Node &&
        !container.current?.contains(event.target)
      ) {
        setOpen(false)
      }
    }
    document.addEventListener('pointerdown', closeOnOutsidePointer)
    return () =>
      document.removeEventListener('pointerdown', closeOnOutsidePointer)
  }, [open])

  return (
    <div
      class="info-popover-anchor"
      ref={container}
      onKeyDown={(event) => {
        if (event.key === 'Escape' && open) {
          event.preventDefault()
          close()
        }
      }}
    >
      <button
        type="button"
        class="info-popover-button"
        ref={button}
        aria-label={label}
        aria-expanded={open}
        aria-controls={id}
        title={label}
        onClick={() => setOpen((current) => !current)}
      >
        <span aria-hidden="true">i</span>
      </button>
      {open && (
        <div id={id} class="info-popover" role="note" aria-label={noteLabel}>
          <p>{children}</p>
          <button type="button" class="ghost" onClick={close}>
            Close
          </button>
        </div>
      )}
    </div>
  )
}
