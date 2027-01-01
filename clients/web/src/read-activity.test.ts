import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { createReadActivity } from './read-activity'

const FIVE_MINUTES = 5 * 60_000

describe('read activity', () => {
  let focused: boolean
  let visible: boolean
  let disconnect: () => void

  beforeEach(() => {
    focused = visible = true
    vi.useFakeTimers()
    vi.spyOn(document, 'hasFocus').mockImplementation(() => focused)
    vi.spyOn(document, 'visibilityState', 'get').mockImplementation(() =>
      visible ? 'visible' : 'hidden',
    )
  })

  afterEach(() => {
    disconnect?.()
    vi.useRealTimers()
    vi.restoreAllMocks()
  })

  it('expires at five minutes of wall time and ignores synthetic input', () => {
    const activity = createReadActivity()
    disconnect = activity.connect()
    const initial = activity.resumes.value
    const start = Date.now()
    vi.setSystemTime(start + FIVE_MINUTES - 1)
    expect(activity.canAutoRead()).toBe(true)
    vi.setSystemTime(start + FIVE_MINUTES)
    expect(activity.canAutoRead()).toBe(false)

    window.dispatchEvent(new KeyboardEvent('keydown'))
    window.dispatchEvent(new MouseEvent('click'))
    window.dispatchEvent(new Event('focus'))
    document.dispatchEvent(new Event('visibilitychange'))
    expect(activity.canAutoRead()).toBe(false)
    expect(activity.resumes.value).toBe(initial)
  })

  it('checks current focus and visibility and rechecks open timelines on return', () => {
    const activity = createReadActivity()
    disconnect = activity.connect()
    const initial = activity.resumes.value

    focused = false
    expect(activity.canAutoRead()).toBe(false)
    focused = true
    window.dispatchEvent(new Event('focus'))
    expect(activity.resumes.value).toBe(initial + 1)

    visible = false
    expect(activity.canAutoRead()).toBe(false)
    document.dispatchEvent(new Event('visibilitychange'))
    expect(activity.resumes.value).toBe(initial + 1)
    visible = true
    document.dispatchEvent(new Event('visibilitychange'))
    expect(activity.canAutoRead()).toBe(true)
    expect(activity.resumes.value).toBe(initial + 2)
  })

  it('records a tap before foregrounding without permitting reads until focus returns', () => {
    const activity = createReadActivity()
    disconnect = activity.connect()
    const initial = activity.resumes.value
    vi.setSystemTime(Date.now() + FIVE_MINUTES)

    focused = false
    activity.recordInteraction()
    expect(activity.canAutoRead()).toBe(false)
    expect(activity.resumes.value).toBe(initial)
    focused = true
    window.dispatchEvent(new Event('focus'))
    expect(activity.canAutoRead()).toBe(true)
    expect(activity.resumes.value).toBe(initial + 1)
  })
})
