import { afterEach, describe, expect, it, vi } from 'vitest'
import { recoveryRead } from './recovery'

describe('recovery reads', () => {
  afterEach(() => {
    vi.useRealTimers()
  })

  it('backs off and stops after three retries, returning the last failure', async () => {
    vi.useFakeTimers()
    const signal = new AbortController().signal
    const read = vi.fn(async () => ({
      response: new Response(null, { status: 503 }),
    }))
    const pending = recoveryRead({ reason: 'resume', signal }, 'rooms', read)
    await vi.advanceTimersByTimeAsync(349)
    expect(read).toHaveBeenCalledTimes(1)
    await vi.advanceTimersByTimeAsync(1200)
    expect(read).toHaveBeenCalledTimes(2)
    await vi.runAllTimersAsync()
    expect((await pending).response.status).toBe(503)
    expect(read).toHaveBeenCalledTimes(4)
  })

  it('never retries a permanent error or an ordinary read', async () => {
    const read = vi.fn(async () => ({
      response: new Response(null, { status: 403 }),
    }))
    await recoveryRead(
      { reason: 'notification', signal: new AbortController().signal },
      'event',
      read,
    )
    expect(read).toHaveBeenCalledTimes(1)
    read.mockRejectedValueOnce(new Error('network'))
    await expect(recoveryRead(undefined, 'event', read)).rejects.toThrow(
      'network',
    )
    expect(read).toHaveBeenCalledTimes(2)
  })

  it('cancels a pending retry when the owner leaves', async () => {
    vi.useFakeTimers()
    const controller = new AbortController()
    const read = vi.fn(async () => ({
      response: new Response(null, { status: 429 }),
    }))
    const pending = recoveryRead(
      { reason: 'resume', signal: controller.signal },
      'thread',
      read,
    )
    await vi.advanceTimersByTimeAsync(100)
    controller.abort()
    await expect(pending).rejects.toBe(controller.signal.reason)
    expect(vi.getTimerCount()).toBe(0)
    expect(read).toHaveBeenCalledTimes(1)
  })
})
