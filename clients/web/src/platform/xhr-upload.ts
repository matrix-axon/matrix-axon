import {
  withUploadWatchdog,
  type RawUpload,
  type Upload,
} from './upload-watchdog'

/** Statuses whose response `Response` refuses to give a body. */
const NULL_BODY_STATUSES = [204, 205, 304]

/**
 * How long a whole answer waits for `load` before it is used without it.
 *
 * Safari 27.3.1 on an iPhone can receive all of an upload's answer over
 * HTTP/1.1 and never report its end, by `fetch` as by `XMLHttpRequest`. The
 * upload has succeeded, but it would wait out the response bound and be
 * reported as stalled. Elsewhere `load` follows at once, and wins.
 */
export const MISSING_LOAD_MS = 1_000

/**
 * Whether `text` is all of a `/v1` answer. Each is one JSON object, and no
 * shorter part of one parses.
 */
function isWholeAnswer(text: string): boolean {
  if (!text.startsWith('{')) return false
  try {
    JSON.parse(text)
    return true
  } catch {
    return false
  }
}

/**
 * The browser's upload transport (ADR 0150 § 2): `XMLHttpRequest`, because
 * `fetch` reports no upload progress and a streamed request body is not in
 * WebKit or Firefox.
 *
 * Not exported: `browserUpload` is this in the watchdog, which is the
 * request's one time limit (`xhr.timeout` stays 0).
 */
const xhrUpload: RawUpload = (url, { headers, body, signal }, onProgress) =>
  new Promise<Response>((resolve, reject) => {
    if (signal.aborted) {
      reject(signal.reason as Error)
      return
    }
    const xhr = new XMLHttpRequest()
    let missingLoad: ReturnType<typeof setTimeout> | undefined
    const onAbort = () => {
      clearTimeout(missingLoad)
      // Before `abort()`, whose own events must not settle this first.
      reject(signal.reason as Error)
      xhr.abort()
    }
    const failed = () => {
      clearTimeout(missingLoad)
      signal.removeEventListener('abort', onAbort)
      reject(new TypeError('The upload failed'))
    }
    signal.addEventListener('abort', onAbort, { once: true })
    xhr.upload.onprogress = (event) => onProgress(event.loaded, body.size)
    // The end of the body. An engine may coalesce the last `progress` event,
    // and the response's own time limit starts here.
    xhr.upload.onload = () => onProgress(body.size, body.size)
    xhr.onerror = failed
    xhr.onabort = failed
    const answered = () => {
      clearTimeout(missingLoad)
      signal.removeEventListener('abort', onAbort)
      try {
        resolve(
          new Response(
            NULL_BODY_STATUSES.includes(xhr.status) ? null : xhr.responseText,
            {
              status: xhr.status,
              statusText: xhr.statusText,
              headers: responseHeaders(xhr.getAllResponseHeaders()),
            },
          ),
        )
      } catch {
        // A status or a header `Response` cannot represent: no `/v1` answer.
        reject(new TypeError('The upload got an unreadable response'))
      }
    }
    xhr.onload = answered
    xhr.onreadystatechange = () => {
      if (xhr.readyState !== XMLHttpRequest.LOADING) return
      if (missingLoad !== undefined || !isWholeAnswer(xhr.responseText)) return
      missingLoad = setTimeout(() => {
        answered()
        // Gives back the connection, which the engine still holds open. The
        // promise is settled, so the events this fires change nothing.
        xhr.abort()
      }, MISSING_LOAD_MS)
    }
    xhr.open('POST', url)
    // The only type whose body can be read before `load`.
    xhr.responseType = 'text'
    headers.forEach((value, name) => xhr.setRequestHeader(name, value))
    // A `File`'s own type becomes the `Content-Type`, and none is sent when it
    // has none, as with `fetch`.
    xhr.send(body)
  })

/** `getAllResponseHeaders()`, one `name: value` to a line. */
function responseHeaders(raw: string): Headers {
  const headers = new Headers()
  for (const line of raw.split('\r\n')) {
    const colon = line.indexOf(':')
    if (colon > 0) {
      headers.append(line.slice(0, colon).trim(), line.slice(colon + 1).trim())
    }
  }
  return headers
}

/** `Platform.upload` in a browser. */
export const browserUpload: Upload = withUploadWatchdog(xhrUpload)
