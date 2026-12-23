import { File as NodeFile } from 'node:buffer'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

/**
 * The shell platform's `upload` over a stand-in for the `axon-http` plugin,
 * with nothing between them mocked: `tauri.test.ts` replaces the binding, so
 * it could not see a platform that exposed the unbounded transport.
 */
interface Call {
  cmd: string
  args: unknown
}
const calls: Call[] = []
let onInvoke: (call: Call) => Promise<unknown>
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string, args?: unknown) => {
    const call = { cmd: cmd.replace('plugin:axon-http|', ''), args }
    calls.push(call)
    return onInvoke(call)
  },
}))

import { BODY_CHUNK_BYTES } from './shell-http'
import { tauriPlatform } from './tauri'
import { UPLOAD_BOUNDS } from './upload-watchdog'

const never = () => new Promise<unknown>(() => {})
const HEAD = {
  status: 200,
  headers: [['content-type', 'application/json']],
  url: 'https://axon.example/up',
  version: 'h2',
  body: true,
}
const commands = () => calls.map((call) => call.cmd)

function start(size: number) {
  const progress = vi.fn<(sent: number, total: number) => void>()
  const outcome = { value: null as unknown }
  const file = new NodeFile([new Uint8Array(size)], 'a.bin') as unknown as Blob
  const done = tauriPlatform()
    .upload(
      'https://axon.example/up',
      { headers: new Headers(), body: file },
      progress,
    )
    .then(
      (response) => (outcome.value = response),
      (error: unknown) => (outcome.value = error),
    )
  return { progress, outcome, done }
}

beforeEach(() => {
  vi.useFakeTimers({ toFake: ['Date', 'setInterval', 'clearInterval'] })
  calls.length = 0
  onInvoke = () => Promise.resolve(null)
})
afterEach(() => vi.useRealTimers())

const LARGE = 2 * BODY_CHUNK_BYTES + 100

describe("the shell platform's upload", () => {
  it('reports each chunk the plugin accepts, and reads the whole answer', async () => {
    const answer = new TextEncoder().encode('{"a":1}')
    const frame = new Uint8Array(answer.length + 1)
    frame.set(answer)
    const frames = [frame.buffer, new Uint8Array([1]).buffer]
    let answered: (head: unknown) => void = () => {}
    onInvoke = ({ cmd }) => {
      if (cmd === 'send') return new Promise((resolve) => (answered = resolve))
      if (cmd === 'write_body') {
        if (commands().filter((c) => c === cmd).length === 3) answered(HEAD)
        return Promise.resolve(true)
      }
      if (cmd === 'read_body') return Promise.resolve(frames.shift())
      return Promise.resolve(null)
    }
    const { progress, outcome, done } = start(LARGE)
    await done
    expect(progress.mock.calls).toEqual([
      [BODY_CHUNK_BYTES, LARGE],
      [2 * BODY_CHUNK_BYTES, LARGE],
      [LARGE, LARGE],
    ])
    const response = outcome.value as Response
    expect(frames).toHaveLength(0)
    expect(response.status).toBe(200)
    expect(response.headers.get('content-type')).toBe('application/json')
    expect(await response.json()).toEqual({ a: 1 })
  })

  it('reports nothing for a chunk the plugin turned away', async () => {
    onInvoke = ({ cmd }) => {
      if (cmd === 'send')
        return new Promise((resolve) =>
          queueMicrotask(() => resolve({ ...HEAD, status: 413, body: false })),
        )
      return Promise.resolve(cmd === 'write_body' ? false : null)
    }
    const { progress, outcome, done } = start(LARGE)
    await done
    expect((outcome.value as Response).status).toBe(413)
    expect(progress).not.toHaveBeenCalled()
  })

  it('is bounded with no signal from the caller, and cancels in the plugin', async () => {
    // A plugin that takes nothing: the case ADR 0149 § 6 has no timer for.
    onInvoke = ({ cmd }) =>
      cmd === 'send' || cmd === 'write_body' ? never() : Promise.resolve(null)
    const { outcome } = start(LARGE)
    await vi.waitFor(() => expect(commands()).toContain('write_body'))
    await vi.advanceTimersByTimeAsync(UPLOAD_BOUNDS.stallMs)
    expect(outcome.value).toMatchObject({ name: 'TimeoutError' })
    expect(commands()).toContain('cancel')
  })

  it('outlives the 120 s backstop while chunks move', async () => {
    const accept: ((taken: boolean) => void)[] = []
    onInvoke = ({ cmd }) => {
      if (cmd === 'send') return never()
      if (cmd === 'write_body')
        return new Promise((resolve) => accept.push(resolve))
      return Promise.resolve(null)
    }
    const backstop = vi.spyOn(AbortSignal, 'timeout')
    const { progress, outcome } = start(LARGE)
    for (let chunk = 1; chunk <= 3; chunk++) {
      await vi.waitFor(() => expect(accept).toHaveLength(chunk))
      await vi.advanceTimersByTimeAsync(60_000)
      accept[chunk - 1]!(true)
      await vi.waitFor(() => expect(progress).toHaveBeenCalledTimes(chunk))
    }
    // 180 s in, and the answer's clock starts at the last chunk.
    await vi.advanceTimersByTimeAsync(UPLOAD_BOUNDS.responseMs - 1_000)
    expect(outcome.value).toBeNull()
    await vi.advanceTimersByTimeAsync(2 * UPLOAD_BOUNDS.checkMs)
    expect(outcome.value).toMatchObject({ name: 'TimeoutError' })
    expect(backstop).not.toHaveBeenCalled()
    backstop.mockRestore()
  })

  it.each([
    ['other', 'TimedOut', 'TimeoutError'],
    ['other', 'KeepAlive', 'TimeoutError'],
    ['reset', 'ConnectionReset', 'TypeError'],
    ['connect_timeout', null, 'TypeError'],
    ['other', null, 'TypeError'],
  ])('rejects a %s/%s failure as a %s', async (kind, detail, name) => {
    let fail: (error: unknown) => void = () => {}
    onInvoke = ({ cmd }) => {
      if (cmd === 'send') return new Promise((_, reject) => (fail = reject))
      if (cmd !== 'write_body') return Promise.resolve(null)
      // The plugin turns the next write away once the request has failed.
      fail({ kind, detail })
      return Promise.resolve(false)
    }
    const { outcome, done } = start(LARGE)
    await done
    expect(outcome.value).toMatchObject({ name })
  })

  it('counts a body sent in one invoke as sent when that is made', async () => {
    onInvoke = ({ cmd }) => (cmd === 'send' ? never() : Promise.resolve(null))
    const { progress, outcome } = start(10)
    await vi.waitFor(() => expect(progress).toHaveBeenCalledWith(10, 10))
    await vi.advanceTimersByTimeAsync(UPLOAD_BOUNDS.responseMs - 1_000)
    expect(outcome.value).toBeNull()
    await vi.advanceTimersByTimeAsync(2 * UPLOAD_BOUNDS.checkMs)
    expect(outcome.value).toMatchObject({ name: 'TimeoutError' })
  })
})
