import type { RefObject } from 'preact'
import { useEffect, useRef, useState } from 'preact/hooks'
import { perfMark } from '../perf'
import { useServices } from '../services'
import { observeVisible } from './intersection'
import type {
  MediaFailure,
  MediaHandle,
  MediaRequestOptions,
  SniffedFormat,
  ThumbnailMethod,
  ThumbnailRequest,
} from './media-service'

// A new account avatar can become readable only after Axon syncs the
// membership referencing it. The loading state spans up to 18.8 seconds of
// retry delays, plus the time spent on the requests.
const MISSING_MEDIA_RETRY_DELAYS_MS = [300, 1_000, 2_500, 5_000, 10_000]

export interface MediaBlobState {
  status: 'idle' | 'loading' | 'ready' | 'error'
  url?: string
  /** What the bytes actually are, once they have arrived (`sniff.ts`). */
  format?: SniffedFormat
  error?: MediaFailure
}

/**
 * Lazily resolve an `mxc://` URI to an object URL for one mounted element
 * (ADR 0064). Attach the returned `ref` to the element that reserves the
 * image's space; the fetch starts when that element nears the viewport, and
 * the acquired handle is released on unmount so the blob can be revoked.
 *
 * jsdom has no `IntersectionObserver`, so there the fetch starts eagerly on
 * mount — component tests exercise the real load path without a stub.
 */
/**
 * The `MediaRequestOptions` for one acquire, from the hook's flattened inputs.
 *
 * Shared by `acquire()` and `invalidate()` rather than written out at each,
 * because these options *are* the media cache key: two copies that drifted
 * would leave `invalidate()` addressing a different slot than the one that
 * failed, and the retry would be handed the broken object right back — with
 * nothing to show that anything had gone wrong.
 *
 * Flattened arguments, not a `ThumbnailRequest`, because the hook destructures
 * the request into primitives so its effect dependencies compare by value.
 */
function requestOptions(
  width: number | undefined,
  height: number | undefined,
  method: ThumbnailMethod | undefined,
  contentType: string | undefined,
  maxBytes: number | undefined,
  roomId: string | undefined,
  eventId: string | undefined,
): MediaRequestOptions | undefined {
  const bounds = maxBytes === undefined ? {} : { maxBytes }
  const scope =
    roomId !== undefined && eventId !== undefined
      ? { event: { roomId, eventId } }
      : {}
  if (width !== undefined && height !== undefined) {
    return {
      thumbnail: { width, height, method },
      contentType,
      ...bounds,
      ...scope,
    }
  }
  return contentType !== undefined || maxBytes !== undefined || 'event' in scope
    ? { contentType, ...bounds, ...scope }
    : undefined
}

export function useMediaBlob<T extends HTMLElement = HTMLElement>(
  accountId: string,
  mxcUrl: string | null,
  options: {
    eager?: boolean
    /** Retry a missing image while a newly written reference syncs. */
    retryNotFound?: boolean
    thumbnail?: ThumbnailRequest
    /** See `MediaRequestOptions.contentType` — allowlisted types only. */
    contentType?: string
    maxBytes?: number
    /** See `MediaRequestOptions.event`: the event the media is for. */
    event?: { roomId: string; eventId: string }
    /**
     * Bump to re-acquire. Purely an effect trigger — it is deliberately *not*
     * part of the media cache key, since a component-local counter restarts at
     * 0 on remount and would collide with its own earlier generations. Pair it
     * with `invalidate()`, which is what actually guarantees fresh bytes.
     */
    attempt?: number
  } = {},
): {
  ref: RefObject<T>
  state: MediaBlobState
  /**
   * Forget the cached object for this url, so the next acquire refetches.
   *
   * Call it when the bytes themselves proved bad — a decode failure — before
   * bumping `attempt`. Without it the retry is served the same object URL
   * straight from the cache and no request is made at all.
   */
  invalidate: () => void
} {
  const { media } = useServices()
  const ref = useRef<T>(null)
  const [state, setState] = useState<MediaBlobState>({ status: 'idle' })
  const {
    eager = false,
    retryNotFound = false,
    thumbnail,
    contentType,
    maxBytes,
    attempt,
  } = options
  const roomId = options.event?.roomId
  const eventId = options.event?.eventId
  const thumbnailWidth = thumbnail?.width
  const thumbnailHeight = thumbnail?.height
  const thumbnailMethod = thumbnail?.method

  useEffect(() => {
    if (mxcUrl === null) {
      setState({ status: 'idle' })
      return
    }

    let cancelled = false
    let started = false
    let handle: MediaHandle | null = null
    let retryTimer: ReturnType<typeof setTimeout> | undefined
    let retries = 0

    const load = () => {
      perfMark('media-blob:start', {
        accountId,
        mxcUrl,
        thumbnail:
          thumbnailWidth !== undefined && thumbnailHeight !== undefined,
        eager,
      })
      setState({ status: 'loading' })
      void media
        .acquire(
          accountId,
          mxcUrl,
          requestOptions(
            thumbnailWidth,
            thumbnailHeight,
            thumbnailMethod,
            contentType,
            maxBytes,
            roomId,
            eventId,
          ),
        )
        .then((acquired) => {
          if (cancelled) {
            perfMark('media-blob:cancelled', {
              accountId,
              mxcUrl,
            })
            acquired.release()
            return
          }
          handle = acquired
          perfMark(
            acquired.result.ok ? 'media-blob:ready' : 'media-blob:error',
            {
              accountId,
              mxcUrl,
              thumbnail:
                thumbnailWidth !== undefined && thumbnailHeight !== undefined,
            },
          )
          const delay = MISSING_MEDIA_RETRY_DELAYS_MS[retries]
          if (
            retryNotFound &&
            !acquired.result.ok &&
            acquired.result.error.kind === 'not_found' &&
            delay !== undefined
          ) {
            retries += 1
            handle.release()
            handle = null
            retryTimer = setTimeout(load, delay)
            return
          }
          setState(
            acquired.result.ok
              ? {
                  status: 'ready',
                  url: acquired.result.url,
                  format: acquired.result.format,
                }
              : { status: 'error', error: acquired.result.error },
          )
        })
    }

    const start = () => {
      if (started) return
      started = true
      load()
    }

    let stopObserving: (() => void) | null = null
    if (
      eager ||
      typeof IntersectionObserver === 'undefined' ||
      ref.current === null
    ) {
      start()
    } else {
      stopObserving = observeVisible(ref.current, start)
    }

    return () => {
      cancelled = true
      stopObserving?.()
      clearTimeout(retryTimer)
      handle?.release()
    }
  }, [
    media,
    accountId,
    mxcUrl,
    eager,
    retryNotFound,
    thumbnailWidth,
    thumbnailHeight,
    thumbnailMethod,
    contentType,
    maxBytes,
    roomId,
    eventId,
    attempt,
  ])

  const invalidate = () => {
    if (mxcUrl === null) {
      return
    }
    media.invalidate(
      accountId,
      mxcUrl,
      requestOptions(
        thumbnailWidth,
        thumbnailHeight,
        thumbnailMethod,
        contentType,
        maxBytes,
        roomId,
        eventId,
      ),
    )
  }

  return { ref, state, invalidate }
}
