import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import {
  UPLOAD_BOUNDS,
  withUploadWatchdog,
  type UploadProgress,
} from './upload-watchdog'

/** A transport a test drives by hand: it settles and progresses on request. */
function transport() {
  const state = {
    signal: null as AbortSignal | null,
    progress: (() => {}) as UploadProgress,
    resolve: (() => {}) as (response: Response) => void,
    reject: (() => {}) as (error: unknown) => void,
  }
  const upload = withUploadWatchdog((_url, init, onProgress) => {
    state.signal = init.signal
    state.progress = onProgress
    return new Promise((resolve, reject) => {
      state.resolve = resolve
      state.reject = reject
    })
  })
  return { state, upload }
}

const SIZE = 1000
const body = () => new Blob([new Uint8Array(SIZE)])
const { stallMs, responseMs, resumeGraceMs, checkMs } = UPLOAD_BOUNDS

/** Start an upload, and record how it ends without leaving it unhandled. */
async function start(signal?: AbortSignal) {
  const { state, upload } = transport()
  const reports: number[] = []
  const outcome = { value: null as unknown }
  const done = upload(
    'http://axon.test/up',
    { headers: new Headers(), body: body(), signal },
    (sent, total) => {
      expect(total).toBe(SIZE)
      reports.push(sent)
    },
  ).then(
    (response) => (outcome.value = response),
    (error: unknown) => (outcome.value = error),
  )
  await vi.advanceTimersByTimeAsync(0)
  return { state, reports, outcome, done }
}

/** The page did not run for `ms`: the clock moved and no timer fired. */
function suspend(ms: number) {
  vi.setSystemTime(Date.now() + ms)
}

const timedOut = expect.objectContaining({ name: 'TimeoutError' }) as unknown

beforeEach(() => vi.useFakeTimers())
afterEach(() => vi.useRealTimers())

describe('withUploadWatchdog', () => {
  it('ends an upload that makes no progress, and stops the transport', async () => {
    const { state, outcome } = await start()
    await vi.advanceTimersByTimeAsync(stallMs - checkMs)
    expect(outcome.value).toBeNull()
    await vi.advanceTimersByTimeAsync(checkMs)
    expect(outcome.value).toEqual(timedOut)
    expect(state.signal!.aborted).toBe(true)
  })

  it('lets an upload that keeps moving run past any total deadline', async () => {
    const { state, outcome, reports } = await start()
    // 50 reports a minute apart: 50 minutes, where the old deadlines were
    // 120 s in the shell and about 120 s in a browser for a body this size.
    for (let sent = 1; sent <= 50; sent++) {
      await vi.advanceTimersByTimeAsync(60_000)
      state.progress(sent, SIZE)
    }
    expect(outcome.value).toBeNull()
    expect(reports).toHaveLength(50)
    const response = new Response('ok')
    state.resolve(response)
    await vi.advanceTimersByTimeAsync(0)
    expect(outcome.value).toBe(response)
    expect(vi.getTimerCount()).toBe(0)
  })

  it('counts only movement as progress', async () => {
    const { state, outcome, reports } = await start()
    state.progress(10, SIZE)
    await vi.advanceTimersByTimeAsync(stallMs / 2)
    state.progress(10, SIZE)
    state.progress(4, SIZE)
    await vi.advanceTimersByTimeAsync(stallMs / 2)
    expect(outcome.value).toEqual(timedOut)
    expect(reports).toEqual([10])
  })

  it('gives the answer its own, longer bound from the last byte', async () => {
    const { state, outcome, reports } = await start()
    await vi.advanceTimersByTimeAsync(stallMs - checkMs)
    // More than the total is reported as the total.
    state.progress(SIZE + 5, SIZE)
    expect(reports).toEqual([SIZE])
    await vi.advanceTimersByTimeAsync(responseMs - checkMs)
    expect(outcome.value).toBeNull()
    await vi.advanceTimersByTimeAsync(checkMs)
    expect(outcome.value).toEqual(timedOut)
  })

  it('does not take a late timer for a stall when progress arrived meanwhile', async () => {
    const { state, outcome } = await start()
    suspend(stallMs * 2)
    state.progress(500, SIZE)
    await vi.advanceTimersByTimeAsync(checkMs)
    expect(outcome.value).toBeNull()
  })

  it('waits a grace after a suspension, and carries on if progress comes', async () => {
    const { state, outcome } = await start()
    suspend(stallMs * 3)
    await vi.advanceTimersByTimeAsync(resumeGraceMs - checkMs)
    expect(outcome.value).toBeNull()
    state.progress(500, SIZE)
    await vi.advanceTimersByTimeAsync(stallMs - checkMs)
    expect(outcome.value).toBeNull()
  })

  it('ends an upload that stays dead after a suspension', async () => {
    const { outcome } = await start()
    suspend(stallMs * 3)
    await vi.advanceTimersByTimeAsync(resumeGraceMs)
    expect(outcome.value).toBeNull()
    await vi.advanceTimersByTimeAsync(checkMs)
    expect(outcome.value).toEqual(timedOut)
  })

  it('keeps the grace for later when a short suspension did not need it', async () => {
    const { state, outcome } = await start()
    state.progress(SIZE, SIZE)
    suspend(6_000)
    await vi.advanceTimersByTimeAsync(checkMs)

    suspend(responseMs)
    await vi.advanceTimersByTimeAsync(resumeGraceMs - checkMs)
    expect(outcome.value).toBeNull()
    const response = new Response('ok')
    state.resolve(response)
    await vi.advanceTimersByTimeAsync(0)
    expect(outcome.value).toBe(response)
  })

  it('gives the whole grace after a suspension that ends just before the bound', async () => {
    const { outcome } = await start()
    // The first check back finds 1 s left of the bound.
    suspend(stallMs - 2 * checkMs)
    await vi.advanceTimersByTimeAsync(resumeGraceMs)
    expect(outcome.value).toBeNull()
    await vi.advanceTimersByTimeAsync(checkMs)
    expect(outcome.value).toEqual(timedOut)
  })

  it('still ends a dead upload when its checks run once a minute', async () => {
    const { outcome } = await start()
    let minutes = 0
    while (outcome.value === null && minutes < 10) {
      suspend(60_000 - checkMs)
      await vi.advanceTimersByTimeAsync(checkMs)
      minutes += 1
    }
    expect(outcome.value).toEqual(timedOut)
    expect(minutes).toBe(2)
  })

  it('stays bounded when the clock is set back', async () => {
    const { outcome } = await start()
    suspend(-3_600_000)
    await vi.advanceTimersByTimeAsync(stallMs + checkMs)
    expect(outcome.value).toEqual(timedOut)
  })

  it("rejects with the caller's reason when that comes first", async () => {
    const caller = new AbortController()
    const { state, outcome } = await start(caller.signal)
    await vi.advanceTimersByTimeAsync(stallMs - checkMs)
    const reason = new DOMException('signed out', 'AbortError')
    caller.abort(reason)
    await vi.advanceTimersByTimeAsync(stallMs)
    expect(outcome.value).toBe(reason)
    expect(state.signal!.aborted).toBe(true)
  })

  it('sends nothing for a caller that has already stopped', async () => {
    const raw = vi.fn()
    const reason = new Error('gone')
    await expect(
      withUploadWatchdog(raw)(
        'http://axon.test/up',
        {
          headers: new Headers(),
          body: body(),
          signal: AbortSignal.abort(reason),
        },
        () => {},
      ),
    ).rejects.toBe(reason)
    expect(raw).not.toHaveBeenCalled()
  })

  it('keeps its TimeoutError when the abort makes the transport fail', async () => {
    let failed = false
    const upload = withUploadWatchdog(
      (_url, { signal }) =>
        new Promise((_resolve, reject) => {
          signal.addEventListener('abort', () => {
            failed = true
            reject(new TypeError('network'))
          })
        }),
    )
    const ended = upload(
      'http://axon.test/up',
      { headers: new Headers(), body: body() },
      () => {},
    ).catch((error: unknown) => error)
    await vi.advanceTimersByTimeAsync(stallMs)
    expect(await ended).toEqual(timedOut)
    expect(failed).toBe(true)
  })

  it("passes on the transport's failure, and hears nothing after it", async () => {
    const { state, outcome, reports } = await start()
    const error = new TypeError('network')
    state.reject(error)
    await vi.advanceTimersByTimeAsync(0)
    state.progress(500, SIZE)
    expect(outcome.value).toBe(error)
    expect(reports).toEqual([])
    expect(vi.getTimerCount()).toBe(0)
  })
})
