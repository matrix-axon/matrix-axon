import type { Ref } from 'preact'
import {
  useCallback,
  useEffect,
  useImperativeHandle,
  useRef,
  useState,
} from 'preact/hooks'
import { UPLOAD_STALLED_MESSAGE } from '../media/media-service'
import { copyText, type CopySource } from '../copy-text'
import { matrixToEventLink } from '../matrix-to'
import type { TimeFormat } from '../stores/settings'
import type { TimelineEvent, TimelineStore } from '../stores/timeline'
import { SendTrustRecovery } from './SendTrustRecovery'

const DESKTOP_DOUBLE_CLICK_MS = 300
/**
 * How long a completed hold waits, after release, for the click that WebKit
 * counts as a user activation before copying without one.
 */
const HOLD_CLICK_WAIT_MS = 400
/** Long enough to find and tap the retry button, unlike the 1.8 s toasts. */
const RETRY_VISIBLE_MS = 8000

/**
 * The per-row send-state fragments shared by the main timeline and the
 * thread panel (WCR-16) — they were copy-pasted and had already started
 * life as two identical blocks.
 */

/**
 * The row's timestamp. Hand-rolled rather than `toLocaleTimeString` — the
 * locale path showed up in Safari profiles on older iPhones — with the
 * format a setting (Settings → Timeline) since hardcoding 12-hour took
 * locale-appropriate 24-hour rendering away from those locales.
 */
export function formatEventTime(
  originTs: number,
  format: TimeFormat = '12h',
): string {
  const date = new Date(originTs)
  const hours = date.getHours()
  const minutes = date.getMinutes().toString().padStart(2, '0')
  if (format === '24h') {
    return `${hours.toString().padStart(2, '0')}:${minutes}`
  }
  const hour12 = hours % 12 || 12
  const period = hours >= 12 ? 'pm' : 'am'
  return `${hour12}:${minutes}${period}`
}

/**
 * A pending send's status. A component of its own, so that a change in the
 * progress signal renders this line and not the row.
 */
function PendingSend({
  localId,
  uploadProgress,
}: {
  localId: string
  uploadProgress: TimelineStore['uploadProgress'] | undefined
}) {
  const percent = uploadProgress?.value.get(localId)
  // Not a live region: a screen reader must not announce every percent.
  return (
    <span class="muted local-echo-status">
      {percent === undefined ? 'Sending…' : `Uploading ${percent}%`}
    </span>
  )
}

export function EventTime({
  event,
  format,
  uploadProgress,
  touchHoldEnabled = false,
  cancelPendingLinkCopyRef,
}: {
  event: TimelineEvent
  format?: TimeFormat
  /** The store's upload progress, for a media echo whose original uploads. */
  uploadProgress?: TimelineStore['uploadProgress']
  touchHoldEnabled?: boolean
  /** Let another explicit copy action supersede a pending timestamp click. */
  cancelPendingLinkCopyRef?: Ref<() => void>
}) {
  const [copyStatus, setCopyStatus] = useState<
    'idle' | 'link-copied' | 'text-copied' | 'no-text' | 'failed' | 'retry'
  >('idle')
  const clearCopyStatus = useRef<number | null>(null)
  const linkClickTimer = useRef<number | null>(null)
  const clearLinkClick = useCallback(() => {
    if (linkClickTimer.current !== null) {
      window.clearTimeout(linkClickTimer.current)
      linkClickTimer.current = null
    }
  }, [])
  useImperativeHandle(cancelPendingLinkCopyRef ?? null, () => clearLinkClick, [
    clearLinkClick,
  ])
  const holdTimer = useRef<number | null>(null)
  const holdCopyTimer = useRef<number | null>(null)
  const copiedOnTouchEnd = useRef(false)
  // Timing for the copy marks only: what separates a hold the browser counted
  // as a gesture from one it did not.
  const holdStats = useRef({
    downAt: 0,
    doneAt: null as number | null,
    maxMove: 0,
    contextMenu: false,
  })
  const holdPointer = useRef<{
    id: number
    x: number
    y: number
    completed: boolean
  } | null>(null)
  const suppressNextClick = useRef(false)
  const lastPointerType = useRef<string | null>(null)
  useEffect(() => {
    return () => {
      if (clearCopyStatus.current !== null) {
        window.clearTimeout(clearCopyStatus.current)
      }
      if (linkClickTimer.current !== null) {
        window.clearTimeout(linkClickTimer.current)
      }
      if (holdTimer.current !== null) window.clearTimeout(holdTimer.current)
      if (holdCopyTimer.current !== null) {
        window.clearTimeout(holdCopyTimer.current)
      }
    }
  }, [])
  if (event.localEcho?.status === 'pending') {
    return (
      <PendingSend localId={event.event_id} uploadProgress={uploadProgress} />
    )
  }
  const formatted = formatEventTime(event.origin_ts, format)
  if (event.localEcho !== undefined || event.event_id.startsWith('local:')) {
    return (
      <time class="muted" dateTime={new Date(event.origin_ts).toISOString()}>
        {formatted}
      </time>
    )
  }
  const reportCopy = (
    status: 'link-copied' | 'text-copied' | 'no-text' | 'failed' | 'retry',
  ) => {
    if (clearCopyStatus.current !== null) {
      window.clearTimeout(clearCopyStatus.current)
      clearCopyStatus.current = null
    }
    setCopyStatus(status)
    clearCopyStatus.current = window.setTimeout(
      () => {
        setCopyStatus('idle')
        clearCopyStatus.current = null
      },
      status === 'retry' ? RETRY_VISIBLE_MS : 1800,
    )
  }
  const copyLink = async () => {
    const ok = await copyText(
      matrixToEventLink(event.room_id, event.event_id),
      'link-click',
    )
    reportCopy(ok ? 'link-copied' : 'failed')
  }
  const holdDetail = (touchEnd?: TouchEvent) => {
    const stats = holdStats.current
    const now = performance.now()
    return {
      heldMs: Math.round(now - stats.downAt),
      sinceDoneMs:
        stats.doneAt === null ? null : Math.round(now - stats.doneAt),
      moved: Math.round(stats.maxMove),
      contextMenu: stats.contextMenu,
      selection: document.getSelection()?.type ?? null,
      cancelable: touchEnd?.cancelable ?? null,
      touches: touchEnd?.touches.length ?? null,
    }
  }
  const copyBody = async (source: CopySource, touchEnd?: TouchEvent) => {
    if (event.body === null || event.body === undefined) {
      reportCopy('no-text')
      return
    }
    const ok = await copyText(event.body, source, holdDetail(touchEnd))
    // A refusal is usually the browser not counting the gesture, which a real
    // tap always carries: offer one.
    reportCopy(ok ? 'text-copied' : 'retry')
  }
  const retryBody = async () => {
    if (event.body === null || event.body === undefined) return
    const ok = await copyText(event.body, 'body-retry-click')
    reportCopy(ok ? 'text-copied' : 'failed')
  }
  const clearHoldCopy = () => {
    if (holdCopyTimer.current !== null) {
      window.clearTimeout(holdCopyTimer.current)
      holdCopyTimer.current = null
    }
  }
  /**
   * A completed hold's copy. Prefer the click that follows release: in
   * WKWebView `pointerup` is not an activating event (a device log showed
   * `activation=false` there, and both `writeText` and `execCommand` were
   * refused), while `click` is. If no click arrives — iOS drops it when the
   * callout takes the gesture — copy anyway after a short wait.
   */
  const scheduleHoldCopy = (source: CopySource) => {
    clearHoldCopy()
    holdCopyTimer.current = window.setTimeout(() => {
      holdCopyTimer.current = null
      void copyBody(source)
    }, HOLD_CLICK_WAIT_MS)
  }
  const clearHold = () => {
    if (holdTimer.current !== null) {
      window.clearTimeout(holdTimer.current)
      holdTimer.current = null
    }
  }
  const title =
    copyStatus === 'link-copied'
      ? 'Event link copied'
      : copyStatus === 'text-copied'
        ? 'Message text copied'
        : copyStatus === 'no-text'
          ? 'No message text to copy'
          : copyStatus === 'failed' || copyStatus === 'retry'
            ? 'Could not copy'
            : 'Click to copy link; double-click to copy message text'
  return (
    <>
      <button
        type="button"
        class={`event-time-copy muted${copyStatus === 'failed' || copyStatus === 'retry' ? ' failed' : ''}`}
        title={title}
        aria-label="Copy link"
        onPointerDown={(pointerEvent) => {
          if (pointerEvent.isPrimary === false) return
          // A new press supersedes a previous hold's pending copy; left
          // alone, this press's touchend would take it over and copy with
          // the new press's timing.
          clearHoldCopy()
          lastPointerType.current = pointerEvent.pointerType
          suppressNextClick.current = false
          copiedOnTouchEnd.current = false
          holdStats.current = {
            downAt: performance.now(),
            doneAt: null,
            maxMove: 0,
            contextMenu: false,
          }
          if (!touchHoldEnabled || pointerEvent.pointerType === 'mouse') {
            clearHold()
            holdPointer.current = null
            return
          }
          clearHold()
          suppressNextClick.current = false
          holdPointer.current = {
            id: pointerEvent.pointerId,
            x: pointerEvent.clientX,
            y: pointerEvent.clientY,
            completed: false,
          }
          holdTimer.current = window.setTimeout(() => {
            if (holdPointer.current === null) return
            // Only arm the copy here. WebKit grants clipboard access to a
            // gesture's *end* (pointerup / click), not its start, so a write
            // from this timer — 550 ms into a press — is rejected at random.
            // The copy happens on release instead.
            holdPointer.current.completed = true
            holdStats.current.doneAt = performance.now()
            suppressNextClick.current = true
          }, 550)
        }}
        onPointerMove={(pointerEvent) => {
          const pointer = holdPointer.current
          if (pointer !== null) {
            holdStats.current.maxMove = Math.max(
              holdStats.current.maxMove,
              Math.hypot(
                pointerEvent.clientX - pointer.x,
                pointerEvent.clientY - pointer.y,
              ),
            )
          }
          if (
            pointer !== null &&
            pointer.id === pointerEvent.pointerId &&
            Math.hypot(
              pointerEvent.clientX - pointer.x,
              pointerEvent.clientY - pointer.y,
            ) > 10
          ) {
            clearHold()
            holdPointer.current = null
          }
        }}
        onPointerUp={(pointerEvent) => {
          const pointer = holdPointer.current
          if (pointer === null || pointer.id !== pointerEvent.pointerId) return
          const completed = pointer.completed
          clearHold()
          holdPointer.current = null
          if (completed) {
            pointerEvent.preventDefault()
            if (copiedOnTouchEnd.current) {
              copiedOnTouchEnd.current = false
            } else {
              scheduleHoldCopy('body-hold-release')
            }
          }
        }}
        onTouchEnd={(touchEnd) => {
          // The activating event in WebKit. Normally it follows `pointerup`,
          // which has armed the delayed copy; take that over and copy now. If
          // it comes first, the hold is still open — copy and tell
          // `pointerup` not to copy again.
          if (holdCopyTimer.current !== null) {
            clearHoldCopy()
            void copyBody('body-hold-touchend', touchEnd)
          } else if (holdPointer.current?.completed === true) {
            copiedOnTouchEnd.current = true
            void copyBody('body-hold-touchend', touchEnd)
          }
        }}
        onPointerCancel={(pointerEvent) => {
          const pointer = holdPointer.current
          if (pointer?.id !== pointerEvent.pointerId) return
          clearHold()
          holdPointer.current = null
          // The browser took the gesture over (iOS selection callout) after
          // the hold had already completed: copy anyway, without activation.
          if (pointer.completed) scheduleHoldCopy('body-hold-cancel')
        }}
        onContextMenu={(contextMenu) => {
          holdStats.current.contextMenu = true
          if (touchHoldEnabled && holdPointer.current !== null)
            contextMenu.preventDefault()
        }}
        onClick={(click) => {
          if (suppressNextClick.current) {
            suppressNextClick.current = false
            click.preventDefault()
            if (holdCopyTimer.current !== null) {
              clearHoldCopy()
              void copyBody('body-hold-click')
            }
            return
          }
          if (lastPointerType.current === 'mouse' && click.detail === 1) {
            clearLinkClick()
            linkClickTimer.current = window.setTimeout(() => {
              linkClickTimer.current = null
              void copyLink()
            }, DESKTOP_DOUBLE_CLICK_MS)
            return
          }
          if (lastPointerType.current === 'mouse' && click.detail > 1) return
          void copyLink()
        }}
        onDblClick={(click) => {
          if (lastPointerType.current !== 'mouse') return
          clearLinkClick()
          click.preventDefault()
          void copyBody('body-dblclick')
        }}
      >
        <time dateTime={new Date(event.origin_ts).toISOString()}>
          {formatted}
        </time>
      </button>
      {copyStatus !== 'idle' && (
        <span
          class={`event-copy-status${copyStatus === 'failed' || copyStatus === 'retry' ? ' error' : ''}`}
          role="status"
        >
          {copyStatus === 'link-copied' ? (
            'Copied'
          ) : copyStatus === 'text-copied' ? (
            'Text copied'
          ) : copyStatus === 'no-text' ? (
            'No message text'
          ) : copyStatus === 'retry' ? (
            <>
              Copy failed
              {' · '}
              <button
                type="button"
                class="event-copy-retry"
                onClick={() => void retryBody()}
              >
                Tap to copy
              </button>
            </>
          ) : (
            'Copy failed'
          )}
        </span>
      )}
    </>
  )
}

/**
 * What a send that was not confirmed says, with its controls: a failure offers
 * Retry first, while an unknown outcome waits, and offers to send again last,
 * since that can post a second copy (issue #1379).
 */
export function UnsentStatus({
  event,
  timeline,
}: {
  event: TimelineEvent
  timeline: TimelineStore
}) {
  const picker = useRef<HTMLInputElement>(null)
  const eventId = event.event_id
  const echo = event.localEcho
  if (echo === undefined || echo.status === 'pending') {
    return null
  }
  if (
    echo.missingFile !== undefined ||
    (echo.outboxTicket !== undefined && echo.status === 'unknown')
  ) {
    const unknown = echo.status === 'unknown'
    return (
      <span class="local-echo-status unsettled">
        {unknown ? 'Delivery unconfirmed' : 'File wasn’t sent'}
        {echo.missingFile !== undefined && ` · ${echo.missingFile.filename}`}
        {echo.outboxError !== undefined && ` · ${echo.outboxError}`}
        {unknown && echo.checkReceipt === true && (
          <button
            type="button"
            class="ghost"
            onClick={() => void timeline.refreshOutbox()}
          >
            Check delivery
          </button>
        )}
        {!unknown && echo.missingFile !== undefined && (
          <>
            <input
              ref={picker}
              type="file"
              class="visually-hidden"
              aria-hidden="true"
              tabIndex={-1}
              onChange={(event) => {
                const file = event.currentTarget.files?.[0]
                event.currentTarget.value = ''
                if (file !== undefined)
                  void timeline.retryAttachment(eventId, file)
              }}
            />
            <button
              type="button"
              class="ghost"
              onClick={() => picker.current?.click()}
            >
              Choose file again
            </button>
          </>
        )}
        <button
          type="button"
          class="ghost"
          onClick={() => timeline.discardSend(eventId)}
        >
          Discard
        </button>
      </span>
    )
  }
  if (echo.status === 'unknown') {
    return (
      <span class="local-echo-status unsettled muted">
        May not have been sent. Waiting to see if it arrives…
        <button
          type="button"
          class="ghost"
          onClick={() => timeline.discardSend(event.event_id)}
        >
          Discard
        </button>
        <button
          type="button"
          class="ghost"
          onClick={() => void timeline.retrySend(event.event_id)}
        >
          Send again anyway
        </button>
      </span>
    )
  }
  return (
    <span class="local-echo-status unsettled error">
      {echo.outboxError ??
        (echo.previewsRejected
          ? 'Failed to send: the server refused its link previews. Retry sends it without them.'
          : echo.uploadStalled
            ? UPLOAD_STALLED_MESSAGE
            : echo.unknownReason
              ? `Failed to send: ${echo.unknownReason}`
              : 'Failed to send')}
      {echo.trustFailure !== undefined && (
        <SendTrustRecovery
          accountId={event.account_id}
          roomId={event.room_id}
          failure={echo.trustFailure}
          onRetry={() => timeline.retrySend(event.event_id)}
        />
      )}
      <button
        type="button"
        class="ghost"
        onClick={() => void timeline.retrySend(event.event_id)}
      >
        Retry
      </button>
      <button
        type="button"
        class="ghost"
        onClick={() => timeline.discardSend(event.event_id)}
      >
        Discard
      </button>
    </span>
  )
}
