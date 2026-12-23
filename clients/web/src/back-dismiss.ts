/**
 * What Android's Back button closes (#1590).
 *
 * The Android shell handles Back itself: it goes back in the web view's
 * history or, with none, backgrounds the app. Most pop-ups add no history entry,
 * so each one registers here while it is open, and Back closes the newest one
 * instead. The shell listens only while something is registered. With nothing
 * open, Back keeps its system behaviour.
 *
 * A modal registers through `useModalFocus`. Anything else that opens over the
 * page calls {@link useBackDismiss} itself.
 */
import { useEffect, useRef } from 'preact/hooks'

/** Told whether the web view has history behind it. */
type Dismiss = (canGoBack: boolean) => void

/** Open pop-ups, newest last. */
const layers: Dismiss[] = []
let changed: (() => void) | null = null

/**
 * Press Escape where the keyboard focus is, which every modal already closes
 * on. Its own staging applies (a zoomed image fits first) and so does a
 * refusal (a save in flight).
 */
function pressEscape(): void {
  const target = document.activeElement ?? document.body
  target.dispatchEvent(
    new KeyboardEvent('keydown', {
      key: 'Escape',
      bubbles: true,
      cancelable: true,
    }),
  )
}

/**
 * Let Back close this pop-up while `open`. Pass `dismiss` for anything that is
 * not a modal: an Escape it does not claim would reach the handlers behind it.
 */
export function useBackDismiss(
  open: boolean,
  dismiss: Dismiss = pressEscape,
): void {
  const latest = useRef(dismiss)
  latest.current = dismiss
  useEffect(() => {
    if (!open) {
      return
    }
    const layer: Dismiss = (canGoBack) => latest.current(canGoBack)
    layers.push(layer)
    changed?.()
    return () => {
      layers.splice(layers.indexOf(layer), 1)
      changed?.()
    }
  }, [open])
}

export interface BackListener {
  unregister(): Promise<void>
}

/**
 * Connect the platform's Back button, listening only while a pop-up is open.
 * Returns a function that disconnects it.
 */
export function bindBackButton(
  listen: (
    onBack: (press: { canGoBack: boolean }) => void,
  ) => Promise<BackListener>,
): () => void {
  let listener: Promise<BackListener | null> | null = null
  const report = (error: unknown) => {
    console.warn('could not change the Back button listener', error)
  }
  const stop = () => {
    const stopping = listener
    listener = null
    void stopping?.then((active) => active?.unregister()).catch(report)
  }
  const sync = () => {
    if (layers.length === 0) {
      stop()
      return
    }
    if (listener !== null) {
      return
    }
    const starting: Promise<BackListener | null> = listen(({ canGoBack }) =>
      layers.at(-1)?.(canGoBack),
    ).catch((error: unknown) => {
      report(error)
      // The next pop-up tries again.
      if (listener === starting) {
        listener = null
      }
      return null
    })
    listener = starting
  }
  changed = sync
  sync()
  return () => {
    changed = null
    stop()
  }
}
