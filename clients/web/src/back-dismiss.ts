/**
 * What Android's Back button closes (#1590).
 *
 * The Android shell handles Back itself: it goes back in the web view's
 * history or, with none, backgrounds the app. Most pop-ups add no history entry,
 * so each one registers here while it is open, and Back closes the one on top
 * instead. The shell listens only while something is registered. With nothing
 * open, Back keeps its system behaviour.
 *
 * A modal registers through `useModalFocus`. Anything else that opens over the
 * page calls {@link useBackDismiss} itself.
 */
import { useEffect, useRef } from 'preact/hooks'

/** Told whether the web view has history behind it. */
type Dismiss = (canGoBack: boolean) => void

interface Layer {
  dismiss: Dismiss
  /** Drawn over the whole page, so above anything that sits in it. */
  overlay: boolean
}

/** Open pop-ups, newest last. */
const layers: Layer[] = []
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
 *
 * Pass `overlay` for what covers the page. The order of opening is not enough:
 * a navigation can mount a side panel underneath a modal that is already up.
 */
export function useBackDismiss(
  open: boolean,
  dismiss: Dismiss = pressEscape,
  { overlay = false }: { overlay?: boolean } = {},
): void {
  const latest = useRef(dismiss)
  latest.current = dismiss
  useEffect(() => {
    if (!open) {
      return
    }
    const layer: Layer = {
      dismiss: (canGoBack) => latest.current(canGoBack),
      overlay,
    }
    layers.push(layer)
    changed?.()
    return () => {
      layers.splice(layers.indexOf(layer), 1)
      changed?.()
    }
  }, [open, overlay])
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
    const starting: Promise<BackListener | null> = listen(({ canGoBack }) => {
      const top = layers.findLast((layer) => layer.overlay) ?? layers.at(-1)
      top?.dismiss(canGoBack)
    }).catch((error: unknown) => {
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
