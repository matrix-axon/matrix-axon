import { useEffect, useMemo } from 'preact/hooks'
import { MESSAGE_TOUCH_HOLD_MS } from '../gestures'

/** How far a held finger may drift before the hold is a scroll or a drag. */
const HOLD_SLOP_PX = 10

export interface TouchHold {
  /**
   * Begin a hold from a `pointerdown`, replacing any other. Ignores a mouse,
   * a pen and every finger but the first.
   */
  start(event: PointerEvent, onHold: () => void): void
  /** Cancel the hold once its finger has moved too far. */
  move(event: PointerEvent): void
  /** Cancel the hold when its finger lifts or the browser takes it over. */
  end(event: PointerEvent): void
  clear(): void
}

/**
 * One touch-and-hold at a time over a list of controls, each of which passes
 * its own pointer events on. A second finger anywhere cancels it.
 */
export function useTouchHold(): TouchHold {
  const hold = useMemo(createTouchHold, [])
  useEffect(() => {
    const cancelMultiTouch = (event: PointerEvent) => {
      if (event.pointerType === 'touch' && !event.isPrimary) hold.clear()
    }
    document.addEventListener('pointerdown', cancelMultiTouch, true)
    return () => {
      hold.clear()
      document.removeEventListener('pointerdown', cancelMultiTouch, true)
    }
  }, [hold])
  return hold
}

function createTouchHold(): TouchHold {
  let active: {
    pointerId: number
    x: number
    y: number
    timer: number
  } | null = null

  function clear() {
    if (active === null) return
    window.clearTimeout(active.timer)
    active = null
  }

  return {
    start(event, onHold) {
      clear()
      if (event.pointerType !== 'touch' || !event.isPrimary) return
      active = {
        pointerId: event.pointerId,
        x: event.clientX,
        y: event.clientY,
        timer: window.setTimeout(() => {
          active = null
          onHold()
        }, MESSAGE_TOUCH_HOLD_MS),
      }
    },
    move(event) {
      if (active?.pointerId !== event.pointerId) return
      const dx = event.clientX - active.x
      const dy = event.clientY - active.y
      if (Math.hypot(dx, dy) > HOLD_SLOP_PX) clear()
    },
    end(event) {
      if (active?.pointerId === event.pointerId) clear()
    },
    clear,
  }
}
