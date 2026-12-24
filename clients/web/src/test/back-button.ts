import { onTestFinished } from 'vitest'
import { bindBackButton } from '../back-dismiss'

/**
 * Stand in for Android's Back button until the test ends. `press()` is one
 * press; `listening()` says whether the app has asked to receive it.
 */
export function fakeBackButton() {
  let handler: ((press: { canGoBack: boolean }) => void) | null = null
  let listens = 0
  onTestFinished(
    bindBackButton((onBack) => {
      handler = onBack
      listens += 1
      return Promise.resolve({
        unregister: () => {
          // A later listener must survive an earlier one's removal.
          if (handler === onBack) {
            handler = null
          }
          return Promise.resolve()
        },
      })
    }),
  )
  return {
    press: ({ canGoBack = false } = {}) => handler?.({ canGoBack }),
    listening: () => handler !== null,
    listens: () => listens,
  }
}
