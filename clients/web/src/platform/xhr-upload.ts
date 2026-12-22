import {
  withUploadWatchdog,
  type RawUpload,
  type Upload,
} from './upload-watchdog'

/** Statuses whose response `Response` refuses to give a body. */
const NULL_BODY_STATUSES = [204, 205, 304]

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
    const onAbort = () => {
      // Before `abort()`, whose own events must not settle this first.
      reject(signal.reason as Error)
      xhr.abort()
    }
    const failed = () => {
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
    xhr.onload = () => {
      signal.removeEventListener('abort', onAbort)
      try {
        resolve(
          new Response(
            NULL_BODY_STATUSES.includes(xhr.status)
              ? null
              : (xhr.response as ArrayBuffer),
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
    xhr.open('POST', url)
    // Bytes rather than a `Blob`: the same `Response`, and one a test's DOM
    // can build.
    xhr.responseType = 'arraybuffer'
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
