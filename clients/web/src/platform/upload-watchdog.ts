/**
 * The bound on every upload (ADR 0150 § 4), and the only way a platform makes
 * its `Platform.upload`.
 *
 * A total deadline cannot tell a stuck upload from a large one, so there is
 * none. An upload ends when it stops making progress, or when the server does
 * not answer once it has the whole body.
 *
 * It lives here rather than with the caller because the shell's plugin has no
 * timer of its own on a body the page stopped writing (ADR 0149 § 6): an
 * upload without this bound could be held for the life of the page.
 */

/** What `Platform.upload` is handed. */
export interface UploadInit {
  headers: Headers
  body: Blob
  /**
   * The caller's own reason to stop, such as a session ending. It is not a
   * deadline: the upload is always bounded without one.
   */
  signal?: AbortSignal
}

/**
 * Bytes the transport has taken from the body, out of its size. That can lead
 * what the server has received by the size of the transport's buffers.
 */
export type UploadProgress = (sent: number, total: number) => void

/** `Platform.upload`. See its doc comment for the contract. */
export type Upload = (
  url: string,
  init: UploadInit,
  onProgress: UploadProgress,
) => Promise<Response>

/**
 * One platform's transport, which this module wraps. It must stop when
 * `signal` aborts, resolve only once the response body has been read, and
 * report the whole body as sent as soon as it has taken the last byte. Never
 * exported as a platform's `upload`.
 */
export type RawUpload = (
  url: string,
  init: UploadInit & { signal: AbortSignal },
  onProgress: UploadProgress,
) => Promise<Response>

export interface UploadBounds {
  /** Without progress, while the body is being sent. */
  stallMs: number
  /** From the last byte taken to the end of the response. */
  responseMs: number
  /** How often the bounds are checked. */
  checkMs: number
  /** What an upload gets after the page was suspended, before it can expire. */
  resumeGraceMs: number
}

/**
 * Sized against the server's own staging bounds, which run in sequence: up to
 * 60 s for a writer, 60 s without progress on the body, up to 60 s to
 * finalize. Each ends in a `503` worth showing, so ours are longer and only
 * catch what the server cannot report, a connection that died. The response
 * bound covers the first and last of those, because a small body is taken
 * whole before the server has a writer, plus 60 s for the bytes still in the
 * transport's buffers.
 */
export const UPLOAD_BOUNDS: UploadBounds = {
  stallMs: 75_000,
  responseMs: 180_000,
  checkMs: 1_000,
  resumeGraceMs: 15_000,
}

/**
 * How late a check must run, in check intervals, to mean that the page was not
 * running. A busy main thread delays a timer by a fraction of this.
 */
const SUSPENDED_CHECKS = 5

/**
 * `raw`, bounded.
 *
 * The first cause settles the promise and later ones are ignored: the
 * response, a network failure, the caller's abort, or an expiry, which rejects
 * with a `TimeoutError`. The rejection comes before the transport is aborted,
 * so the failure that the abort causes cannot replace it.
 */
export function withUploadWatchdog(
  raw: RawUpload,
  bounds: UploadBounds = UPLOAD_BOUNDS,
): Upload {
  return (url, init, onProgress) =>
    new Promise<Response>((resolve, reject) => {
      const caller = init.signal
      if (caller?.aborted) {
        reject(caller.reason as Error)
        return
      }
      const total = init.body.size
      const transport = new AbortController()
      let settled = false
      let sent = 0
      let wholeBodySent = total === 0
      // Timestamps, not a count of callbacks: a hidden tab's timers can run a
      // minute late, and a late callback is not a stall.
      let movedAt = Date.now()
      let checkedAt = movedAt
      let graceUntil = 0
      let graceUsed = false

      const settle = (outcome: () => void) => {
        if (settled) return
        settled = true
        clearInterval(timer)
        caller?.removeEventListener('abort', onCallerAbort)
        outcome()
      }
      const stop = (reason: unknown) => {
        settle(() => reject(reason as Error))
        transport.abort(reason)
      }
      const onCallerAbort = () => stop(caller!.reason)

      const check = () => {
        const now = Date.now()
        // The clock was set back. Restart the bound rather than add the jump
        // to it.
        if (now < checkedAt) movedAt = now
        const suspended = now - checkedAt > bounds.checkMs * SUSPENDED_CHECKS
        checkedAt = now
        const expiresAt =
          movedAt + (wholeBodySent ? bounds.responseMs : bounds.stallMs)
        // The page was not running, so progress may be waiting to be handled
        // and the connection may have survived. Staging has no resume, so a
        // wrong abort costs the whole upload. Once until the next progress: a
        // hidden tab checks once a minute, and every check would qualify. So
        // it is not spent on a suspension that left more time than it gives.
        const graceEnd = now + bounds.resumeGraceMs
        if (suspended && !graceUsed && graceEnd >= expiresAt) {
          graceUsed = true
          graceUntil = graceEnd
        }
        if (now < expiresAt || now < graceUntil) return
        stop(
          new DOMException(
            wholeBodySent
              ? 'The server did not answer the upload'
              : 'The upload stopped making progress',
            'TimeoutError',
          ),
        )
      }
      const timer = setInterval(check, bounds.checkMs)
      caller?.addEventListener('abort', onCallerAbort, { once: true })

      const progressed: UploadProgress = (reported) => {
        const now = Math.min(reported, total)
        // Only movement counts. A repeated report must not keep a dead upload
        // alive.
        if (settled || now <= sent) return
        sent = now
        wholeBodySent = sent === total
        movedAt = Date.now()
        graceUntil = 0
        graceUsed = false
        onProgress(sent, total)
      }

      // Called inside a `then`, so that a transport that throws is a rejection.
      Promise.resolve()
        .then(() => raw(url, { ...init, signal: transport.signal }, progressed))
        .then(
          (response) => settle(() => resolve(response)),
          (error: unknown) => settle(() => reject(error as Error)),
        )
    })
}
