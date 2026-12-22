import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { browserPlatform } from './index'
import { UPLOAD_BOUNDS } from './upload-watchdog'

/**
 * msw answers an `XMLHttpRequest`, but reports the whole body as one progress
 * event just before the response, so progress is tested with this instead.
 */
class FakeXhr {
  static last: FakeXhr
  upload: {
    onprogress?: (event: { loaded: number }) => void
    onload?: () => void
  } = {}
  onload?: () => void
  onerror?: () => void
  onabort?: () => void
  status = 0
  statusText = ''
  response: ArrayBuffer | null = null
  responseType = ''
  timeout = 0
  rawHeaders = ''
  request: unknown[] = []
  sentHeaders: Record<string, string> = {}
  body: unknown
  aborted = false
  constructor() {
    FakeXhr.last = this
  }
  open(...request: unknown[]) {
    this.request = request
  }
  setRequestHeader(name: string, value: string) {
    this.sentHeaders[name] = value
  }
  getAllResponseHeaders() {
    return this.rawHeaders
  }
  send(body: unknown) {
    this.body = body
  }
  abort() {
    this.aborted = true
    // As an engine does, during the call.
    this.onabort?.()
  }
  answer(status: number, text: string, headers = '') {
    this.status = status
    this.response = new TextEncoder().encode(text).buffer
    this.rawHeaders = headers
    this.onload?.()
  }
}

const URL_ = 'http://axon.test/up'
const file = () => new File(['0123456789'], 'a.bin')

beforeEach(() => {
  vi.stubGlobal('XMLHttpRequest', FakeXhr)
})
afterEach(() => {
  vi.unstubAllGlobals()
  vi.useRealTimers()
})

async function start(signal?: AbortSignal) {
  const progress = vi.fn()
  const body = file()
  const done = browserPlatform().upload(
    URL_,
    { headers: new Headers({ authorization: 'Bearer t' }), body, signal },
    progress,
  )
  done.catch(() => {})
  await Promise.resolve()
  return { progress, body, done, xhr: FakeXhr.last }
}

describe("the browser's upload", () => {
  it('posts the file itself, with the headers and no timeout of its own', async () => {
    const { xhr, body } = await start()
    expect(xhr.request).toEqual(['POST', URL_])
    expect(xhr.sentHeaders).toEqual({ authorization: 'Bearer t' })
    expect(xhr.body).toBe(body)
    expect(xhr.timeout).toBe(0)
  })

  it('forwards progress, and the end of the body', async () => {
    const { xhr, progress } = await start()
    xhr.upload.onprogress!({ loaded: 4 })
    xhr.upload.onload!()
    expect(progress.mock.calls).toEqual([
      [4, 10],
      [10, 10],
    ])
  })

  it.each([200, 413])("resolves with the server's %i answer", async (code) => {
    const { xhr, done } = await start()
    xhr.answer(
      code,
      '{"a":1}',
      'content-type: application/json\r\nx-two: b: c\r\n',
    )
    const response = await done
    expect(response.status).toBe(code)
    expect(response.headers.get('content-type')).toBe('application/json')
    expect(response.headers.get('x-two')).toBe('b: c')
    expect(await response.json()).toEqual({ a: 1 })
  })

  it('resolves an answer that may have no body', async () => {
    const { xhr, done } = await start()
    xhr.answer(204, '')
    expect((await done).status).toBe(204)
  })

  it('rejects with a TypeError when the network fails', async () => {
    const { xhr, done } = await start()
    xhr.onerror!()
    await expect(done).rejects.toBeInstanceOf(TypeError)
  })

  it("stops, with the caller's reason, when the caller aborts", async () => {
    const caller = new AbortController()
    const { xhr, done } = await start(caller.signal)
    const reason = new DOMException('signed out', 'AbortError')
    caller.abort(reason)
    await expect(done).rejects.toBe(reason)
    expect(xhr.aborted).toBe(true)
  })

  it('is bounded with no signal from the caller', async () => {
    vi.useFakeTimers()
    const { xhr, done } = await start()
    await vi.advanceTimersByTimeAsync(UPLOAD_BOUNDS.stallMs)
    await expect(done).rejects.toMatchObject({ name: 'TimeoutError' })
    expect(xhr.aborted).toBe(true)
  })
})
