import type { RefObject } from 'preact'
import { useLayoutEffect, useRef } from 'preact/hooks'

/**
 * For buttons that go when they are pressed, whose focus would go with them:
 * `target` takes it instead, unless it is somewhere by then.
 *
 * `phase` is what decides which buttons there are. Call the returned function
 * on a press that changes it.
 */
export function useKeptFocus(
  target: RefObject<HTMLElement>,
  phase: string,
): () => void {
  const pressed = useRef(false)
  // After the render, because a dialog that closes with it moves the focus too.
  useLayoutEffect(() => {
    if (!pressed.current) return
    pressed.current = false
    const { activeElement, body } = document
    if (activeElement === null || activeElement === body)
      target.current?.focus({ preventScroll: true })
  }, [phase, target])
  return () => {
    pressed.current = true
  }
}
