import { signal, type ReadonlySignal } from '@preact/signals'

const READ_IDLE_MS = 5 * 60 * 1_000
const activityEvents = [
  'pointerdown',
  'pointermove',
  'keydown',
  'wheel',
  'touchmove',
  'click',
] as const

export interface ReadActivity {
  /** Recheck the open timelines even when no new events have arrived. */
  resumes: ReadonlySignal<number>
  canAutoRead(): boolean
  /** Record a user action delivered outside the page, such as a notification tap. */
  recordInteraction(): void
  connect(): () => void
}

export function createReadActivity(): ReadActivity {
  const resumes = signal(0)
  // Treat opening the app as activity, including opens from notification links.
  let lastActivity = Date.now()
  const inForeground = () =>
    document.visibilityState === 'visible' && document.hasFocus()
  const recentlyActive = (now: number) => now - lastActivity < READ_IDLE_MS
  // Read the live signals at the point of claiming. Effects and timers can
  // run late after a window switch, background throttling or device sleep.
  const canAutoRead = () => inForeground() && recentlyActive(Date.now())
  const resumeIfActive = () => {
    if (canAutoRead()) {
      resumes.value++
    }
  }
  const recordInteraction = () => {
    const now = Date.now()
    const wasIdle = !recentlyActive(now)
    lastActivity = now
    if (wasIdle && inForeground()) {
      resumes.value++
    }
  }
  const onActivity = (event: Event) => {
    if (event.isTrusted && inForeground()) {
      recordInteraction()
    }
  }

  return {
    resumes,
    canAutoRead,
    recordInteraction,
    connect() {
      window.addEventListener('focus', resumeIfActive)
      document.addEventListener('visibilitychange', resumeIfActive)
      for (const type of activityEvents) {
        window.addEventListener(type, onActivity, {
          capture: true,
          passive: true,
        })
      }
      resumeIfActive()
      return () => {
        window.removeEventListener('focus', resumeIfActive)
        document.removeEventListener('visibilitychange', resumeIfActive)
        for (const type of activityEvents) {
          window.removeEventListener(type, onActivity, true)
        }
      }
    },
  }
}
