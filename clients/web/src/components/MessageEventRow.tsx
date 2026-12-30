import { EmojiPicker } from './EmojiPicker'
import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
} from 'preact/hooks'
import type { ComponentChildren } from 'preact'
import { isGestureControlTarget, MESSAGE_TOUCH_HOLD_MS } from '../gestures'
import { parseMedia } from '../media/parse-media'
import { localRoomPath, localThreadEventPath } from '../matrix-to'
import { useShortcuts } from '../shortcuts'
import { useServices } from '../services'
import type { SettingsStore } from '../stores/settings'
import type {
  MessageGestureAction,
  MessageGesturePreferences,
} from '../stores/message-gestures'
import type { ThreadsStore } from '../stores/threads'
import type { ReadReceipt } from '../stores/ephemeral'
import {
  inReplyToId,
  type EventDto,
  type TimelineEvent,
  type TimelineStore,
} from '../stores/timeline'
import { EditHistory } from './EditHistory'
import { EventBody } from './EventBody'
import { SenderMismatchWarning } from './SenderMismatchWarning'
import {
  customReactionMxc,
  ReactionContent,
  reactionLabel,
} from './ReactionContent'
import { EventTime, UnsentStatus } from './EventStatus'
import { UserAvatar } from './UserAvatar'
import {
  UserOpenAvatar,
  UserOpenName,
  type OpenUserHandler,
} from './UserOpenTarget'
import { useModalFocus } from './use-modal-focus'
import type { MembersStore } from '../stores/members'
import { EventActionIcon } from './EventActionIcon'
import { useCopyFeedback } from './CopyableText'
import {
  isEditable,
  isMessageActionable,
  isStateEvent,
} from './event-action-eligibility'
import { useTouchMessageGestures } from './use-touch-message-gestures'
import {
  messageGestureActionLabel,
  runAvailableMessageGestureAction,
} from './message-gesture-actions'
import {
  type GestureReactionPresentation,
  useGestureReaction,
} from './use-gesture-reaction'
import { useGestureFeedback } from './use-gesture-feedback'

export {
  isEditable,
  isReactable,
  isStateEvent,
} from './event-action-eligibility'
import { appUrl } from '../app-base'
import { useBackDismiss } from '../back-dismiss'
import { pollText } from '../polls'

/** The quick-react palette (a full picker is available behind `+`). */
export const QUICK_REACTIONS = ['👍', '❤️', '😂', '🎉', '😮', '😢']
const REACTION_TOOLTIP_NAME_LIMIT = 10
const REACTION_TOUCH_HOLD_MS = 450
const MESSAGE_DOUBLE_TAP_MS = 300

// Compatibility with the additive server shortcode field: this branch keeps
// the older generated schema so it can land without the server PR. Validate
// the optional value at the rendering boundary; missing fields keep working.
type ReactionTally = NonNullable<EventDto['reactions']>[string] & {
  shortcode?: unknown
}

export { fullReactionPickerPosition } from './EmojiPicker'

/**
 * Can this event be edited? Only our own confirmed, unredacted messages —
 * a state event, a local echo still in flight, and a failed send all have no
 * remote event to replace.
 */
export function isUnsupportedBodylessEvent(event: TimelineEvent): boolean {
  return (
    !isStateEvent(event) &&
    !event.redacted &&
    event.content !== null &&
    event.content !== undefined &&
    !hasVisibleBody(event) &&
    event.poll == null &&
    parseMedia(event) === null
  )
}

function EventActionButton({
  label,
  title,
  className = 'ghost',
  ariaExpanded,
  onClick,
  children,
}: {
  label: string
  title?: string
  className?: string
  ariaExpanded?: boolean
  onClick: () => void
  children: ComponentChildren
}) {
  const [tooltipOpen, setTooltipOpen] = useState(false)
  const longPressTimer = useRef<number | null>(null)
  const suppressNextClick = useRef(false)

  const clearLongPress = () => {
    if (longPressTimer.current !== null) {
      window.clearTimeout(longPressTimer.current)
      longPressTimer.current = null
    }
  }

  useEffect(
    () => () => {
      clearLongPress()
    },
    [],
  )

  useEffect(() => {
    if (!tooltipOpen) {
      return
    }
    const close = () => setTooltipOpen(false)
    document.addEventListener('touchstart', close)
    document.addEventListener('pointerdown', close)
    document.addEventListener('scroll', close, true)
    document.addEventListener('keydown', close)
    return () => {
      document.removeEventListener('touchstart', close)
      document.removeEventListener('pointerdown', close)
      document.removeEventListener('scroll', close, true)
      document.removeEventListener('keydown', close)
    }
  }, [tooltipOpen])

  return (
    <span class="event-action-tooltip-wrap">
      <button
        type="button"
        title={title}
        class={`${className} event-action-button`}
        aria-expanded={ariaExpanded}
        onTouchStart={() => {
          clearLongPress()
          suppressNextClick.current = false
          longPressTimer.current = window.setTimeout(() => {
            suppressNextClick.current = true
            setTooltipOpen(true)
          }, MESSAGE_TOUCH_HOLD_MS)
        }}
        onTouchMove={clearLongPress}
        onTouchEnd={clearLongPress}
        onTouchCancel={clearLongPress}
        onClick={(event) => {
          if (suppressNextClick.current) {
            event.preventDefault()
            suppressNextClick.current = false
            return
          }
          onClick()
        }}
      >
        {children}
      </button>
      {tooltipOpen && (
        <span class="event-action-tooltip" role="tooltip">
          {label}
        </span>
      )}
    </span>
  )
}

function CopyMessageAction({
  body,
  onCopy,
}: {
  body: string
  onCopy: () => void
}) {
  const { status, copy } = useCopyFeedback()
  return (
    <>
      <EventActionButton
        label="Copy"
        className={status === 'failed' ? 'ghost danger' : 'ghost'}
        title="Copy text; select timestamp to copy link"
        onClick={() => {
          onCopy()
          void copy(body, 'body-action')
        }}
      >
        <EventActionIcon name={status === 'copied' ? 'confirm' : 'copy'} />
        <span class="event-action-label">Copy</span>
      </EventActionButton>
      <span
        class={`event-copy-status event-action-copy-status${status === 'failed' ? ' error' : ''}`}
        aria-live="polite"
        aria-atomic="true"
        role={status === 'idle' ? undefined : 'status'}
      >
        {status === 'idle'
          ? ''
          : status === 'copied'
            ? 'Copied'
            : 'Copy failed'}
      </span>
    </>
  )
}

function hasVisibleBody(event: EventDto): boolean {
  return (
    event.body !== null && event.body !== undefined && event.body.trim() !== ''
  )
}

function isMessageBodyTarget(target: EventTarget | null): boolean {
  return target instanceof Element && target.closest('.event-body') !== null
}

function presentedReactionTally(
  tally: ReactionTally,
  presentation: GestureReactionPresentation | null,
  emoji: string,
  ownUserId: string | null,
): ReactionTally {
  if (presentation?.emoji !== emoji) return tally
  if (presentation.removing) {
    if (!tally.me) return tally
    return {
      ...tally,
      count: Math.max(0, tally.count - 1),
      me: false,
      senders:
        ownUserId === null
          ? tally.senders
          : tally.senders.filter((sender) => sender !== ownUserId),
      my_event_ids: [],
    }
  }
  if (tally.me) return tally
  return {
    ...tally,
    count: tally.count + 1,
    me: true,
    senders:
      ownUserId === null || tally.senders.includes(ownUserId)
        ? tally.senders
        : [...tally.senders, ownUserId],
    my_event_ids: [],
  }
}

export function MessageEventRow({
  event,
  timeline,
  threads,
  threadUnread = false,
  members,
  accountId,
  ownUserId,
  readReceipts = [],
  highlighted = false,
  settings,
  messageGestures,
  reactionPickerOpen,
  onSetReactionPicker,
  actionsOpen,
  onOpenActions,
  onReply,
  onEdit,
  onOpenThread,
  showThreadAction = true,
  threadRootId,
  onReplyContextJump,
  onOpenUser,
  onMutation,
}: {
  event: TimelineEvent
  timeline: TimelineStore
  threads?: ThreadsStore
  threadUnread?: boolean
  members: MembersStore
  accountId: string
  ownUserId: string | null
  readReceipts?: readonly ReadReceipt[]
  highlighted?: boolean
  settings: SettingsStore
  messageGestures: MessageGesturePreferences | null
  reactionPickerOpen: boolean
  onSetReactionPicker: (eventId: string | null) => void
  /**
   * Owned by the list, not the row: one open bar at a time. A per-row flag
   * would leave the previous message's actions up when another is tapped.
   */
  actionsOpen: boolean
  onOpenActions: () => void
  onReply: (event: EventDto) => void
  onEdit: (event: EventDto) => void
  onOpenThread?: (rootId: string) => void
  showThreadAction?: boolean
  /** Keep reply-context jumps inside this thread timeline. */
  threadRootId?: string
  /** Let a thread timeline load a reply target without closing its panel. */
  onReplyContextJump?: (eventId: string) => void
  /** Opens User information for this sender. Absent, the name stays a label. */
  onOpenUser?: OpenUserHandler
  /** Clears transient UI state after a successful event mutation. */
  onMutation?: () => void
}) {
  const [historyOpen, setHistoryOpen] = useState(false)
  const [withheldDetailsOpen, setWithheldDetailsOpen] = useState(false)
  const withheldDetailsId = useId()
  const mismatchWarningId = useId()
  // Sender tooltips share one position above the message's reaction row.
  // A focused chip must yield when the pointer enters another chip.
  const [reactionTooltipKey, setReactionTooltipKey] = useState<string | null>(
    null,
  )
  const changeReactionTooltip = useCallback((key: string, open: boolean) => {
    setReactionTooltipKey((current) =>
      open ? key : current === key ? null : current,
    )
  }, [])
  const [confirmingRedact, setConfirmingRedact] = useState(false)
  const [inspectOpen, setInspectOpen] = useState(false)
  const desktopClickTimer = useRef<number | null>(null)
  const cancelTimestampLinkCopy = useRef<(() => void) | null>(null)
  const gestureFeedbacks = useGestureFeedback()
  const isState = isStateEvent(event)
  const replyTo = inReplyToId(event)
  const threadSummary = threads?.summaries.value.get(event.event_id)
  const own = ownUserId !== null && event.sender === ownUserId
  const withheld = own && !event.redacted ? event.room_key_withheld : null
  const pending = event.localEcho?.status === 'pending'
  const failed = event.localEcho?.status === 'failed'
  const editable = isEditable(event, ownUserId)
  const developerMode = settings.developerMode.value
  const hasMessageActions = isMessageActionable(event)
  const senderDisplay = members.displayName(event.sender)
  const canOpenThread = showThreadAction && onOpenThread !== undefined
  const parsedMedia = parseMedia(event)
  // Attachment cards delegate taps to their opener; their players live in a
  // dialog, so the row can arbitrate hold/swipe just as it does for images.
  const gestureEligible =
    hasMessageActions &&
    parsedMedia?.kind !== 'sticker' &&
    messageGestures !== null
  const doubleClickAction = gestureEligible
    ? (messageGestures?.bindings.double_tap ?? null)
    : null
  const visibleReadReceipts = readReceipts.filter(
    (receipt) =>
      receipt.userId !== ownUserId && receipt.userId !== event.sender,
  )
  const reactionEntries = Object.entries(event.reactions ?? {})

  useEffect(() => {
    if (!actionsOpen) {
      setConfirmingRedact(false)
      // Inspect and edit history are opened from the action bar. On mobile
      // that bar is `display: none` once another row takes it, so leaving
      // these flags set strands the panel with no Hide/close control.
      setInspectOpen(false)
      setHistoryOpen(false)
    }
  }, [actionsOpen])

  useEffect(
    () => () => {
      if (desktopClickTimer.current !== null)
        window.clearTimeout(desktopClickTimer.current)
    },
    [],
  )

  const cancelDesktopClick = () => {
    if (desktopClickTimer.current !== null) {
      window.clearTimeout(desktopClickTimer.current)
      desktopClickTimer.current = null
    }
  }

  const showGestureFeedback = (message: string) => {
    gestureFeedbacks.show(event.event_id, message)
  }
  const gestureFeedback =
    gestureFeedbacks.feedback?.eventId === event.event_id
      ? gestureFeedbacks.feedback.message
      : null

  const gestureReactions = useGestureReaction({
    timeline,
    onMutation,
    onFeedback: (_eventId, message) => showGestureFeedback(message),
  })
  const gestureReaction =
    gestureReactions.presentations.get(event.event_id) ?? null
  const reactionBurst = gestureReactions.bursts.get(event.event_id) ?? null
  const pendingNewReaction =
    gestureReaction !== null &&
    !gestureReaction.removing &&
    event.reactions?.[gestureReaction.emoji] === undefined
  const runGestureReaction = (emoji: string) =>
    gestureReactions.run(event, emoji)

  const runGestureAction = (action: MessageGestureAction): void => {
    runAvailableMessageGestureAction(action, {
      event,
      ownUserId,
      canOpenThread,
      reactionEmoji: messageGestures?.reaction_emoji ?? '👍',
      onReply: () => onReply(event),
      onOpenThread: () => onOpenThread?.(event.event_id),
      onReact: runGestureReaction,
      onEdit: () => onEdit(event),
      onDelete: () => {
        onOpenActions()
        setConfirmingRedact(true)
      },
      onUnavailable: showGestureFeedback,
    })
  }

  const touchGestures = useTouchMessageGestures<HTMLLIElement>({
    eligible: gestureEligible,
    preferences: messageGestures,
    openControlSelector: '.media-open, [data-media-preview-card]',
    onAction: runGestureAction,
    onSingleTap: onOpenActions,
    onTouchStart: cancelDesktopClick,
  })
  const {
    surfaceRef: rowRef,
    lastPointerType,
    suppressNextClick,
    touchHoldEnabled,
    swipeReveal,
    swipeArmed,
    swipeSettling,
  } = touchGestures

  return (
    <li
      ref={rowRef}
      class={`event-row${isState ? ' state-event' : ''}${highlighted ? ' highlighted' : ''}${pending ? ' pending' : ''}${failed ? ' failed' : ''}${actionsOpen ? ' actions-open' : ''}${touchHoldEnabled ? ' touch-hold-enabled' : ''}${swipeReveal !== null ? ' gesture-swipe-reveal' : ''}${swipeArmed ? ' gesture-swipe-armed' : ''}${swipeSettling ? ' gesture-swipe-settling' : ''}`}
      data-event-id={event.event_id}
      onPointerDown={touchGestures.onPointerDown}
      onPointerMove={touchGestures.onPointerMove}
      onTouchMove={touchGestures.onTouchMove}
      onPointerCancel={touchGestures.onPointerCancel}
      onPointerUp={touchGestures.onPointerUp}
      onContextMenu={touchGestures.onContextMenu}
      onClickCapture={touchGestures.onClickCapture}
      onClick={(click) => {
        if (suppressNextClick.current) {
          suppressNextClick.current = false
          click.preventDefault()
          return
        }
        if (!isGestureControlTarget(click.target)) {
          if (
            doubleClickAction !== null &&
            lastPointerType.current === 'mouse' &&
            isMessageBodyTarget(click.target)
          ) {
            if (click.detail === 1) {
              cancelDesktopClick()
              desktopClickTimer.current = window.setTimeout(() => {
                desktopClickTimer.current = null
                onOpenActions()
              }, MESSAGE_DOUBLE_TAP_MS)
            }
            return
          }
          onOpenActions()
        }
      }}
      onMouseDown={(mouseDown) => {
        if (
          doubleClickAction !== null &&
          mouseDown.detail === 2 &&
          isMessageBodyTarget(mouseDown.target) &&
          !isGestureControlTarget(mouseDown.target)
        ) {
          mouseDown.preventDefault()
        }
      }}
      onDblClick={(click) => {
        if (
          doubleClickAction === null ||
          lastPointerType.current !== 'mouse' ||
          !isMessageBodyTarget(click.target) ||
          isGestureControlTarget(click.target)
        )
          return
        cancelDesktopClick()
        click.preventDefault()
        runGestureAction(doubleClickAction)
      }}
    >
      <UserOpenAvatar
        accountId={accountId}
        userId={event.sender}
        displayName={senderDisplay}
        member={members.profile(event.sender)}
        onOpenUser={onOpenUser}
      />
      <div class="event-content">
        <div class="event-head">
          <UserOpenName
            userId={event.sender}
            displayName={senderDisplay}
            onOpenUser={onOpenUser}
          />
          <SenderMismatchWarning
            event={event}
            slot={{ groupId: mismatchWarningId, style: 'icon' }}
          />
          <EventTime
            event={event}
            format={settings.timeFormat.value}
            uploadProgress={timeline.uploadProgress}
            touchHoldEnabled={touchHoldEnabled}
            cancelPendingLinkCopyRef={cancelTimestampLinkCopy}
          />
          {withheld != null && (
            <button
              type="button"
              class="badge room-key-withheld-badge"
              aria-expanded={withheldDetailsOpen}
              aria-controls={withheldDetailsId}
              onClick={() => setWithheldDetailsOpen(!withheldDetailsOpen)}
            >
              Room key withheld
            </button>
          )}
          <UnsentStatus event={event} timeline={timeline} />
          {event.edited && (
            <button
              type="button"
              class="ghost edited-marker"
              title="Show edit history"
              onClick={() => setHistoryOpen(true)}
            >
              (edited)
            </button>
          )}
          {(hasMessageActions || developerMode) && (
            <span class="event-actions">
              {hasMessageActions && (
                <>
                  <EventActionButton
                    label="Reply"
                    onClick={() => onReply(event)}
                  >
                    <EventActionIcon name="reply" />
                    <span class="event-action-label">Reply</span>
                  </EventActionButton>
                  {canOpenThread && (
                    <EventActionButton
                      label="Thread"
                      onClick={() => onOpenThread(event.event_id)}
                    >
                      <EventActionIcon name="thread" />
                      <span class="event-action-label">Thread</span>
                    </EventActionButton>
                  )}
                  {event.body !== null && event.body !== undefined && (
                    // Match timestamp copying, including filenames and whitespace.
                    <CopyMessageAction
                      body={event.body}
                      onCopy={() => {
                        cancelDesktopClick()
                        cancelTimestampLinkCopy.current?.()
                      }}
                    />
                  )}
                  <EventActionButton
                    label="React"
                    onClick={() =>
                      onSetReactionPicker(
                        reactionPickerOpen ? null : event.event_id,
                      )
                    }
                  >
                    <EventActionIcon name="react" />
                    <span class="event-action-label">React</span>
                  </EventActionButton>
                  {editable && (
                    <EventActionButton
                      label="Edit"
                      onClick={() => onEdit(event)}
                    >
                      <EventActionIcon name="edit" />
                      <span class="event-action-label">Edit</span>
                    </EventActionButton>
                  )}
                  {own &&
                    (confirmingRedact ? (
                      <span class="confirm">
                        <EventActionButton
                          label="Confirm delete"
                          className="danger"
                          onClick={() => {
                            void timeline.redact(event.event_id).then((ok) => {
                              if (ok) onMutation?.()
                              setConfirmingRedact(false)
                            })
                          }}
                        >
                          <EventActionIcon name="confirm" />
                          <span class="event-action-label">Confirm delete</span>
                        </EventActionButton>
                        <EventActionButton
                          label="Cancel"
                          className=""
                          onClick={() => setConfirmingRedact(false)}
                        >
                          <EventActionIcon name="cancel" />
                          <span class="event-action-label">Cancel</span>
                        </EventActionButton>
                      </span>
                    ) : (
                      <EventActionButton
                        label="Delete"
                        className="ghost danger"
                        onClick={() => setConfirmingRedact(true)}
                      >
                        <EventActionIcon name="delete" />
                        <span class="event-action-label">Delete</span>
                      </EventActionButton>
                    ))}
                </>
              )}
              {developerMode && (
                <EventActionButton
                  label={inspectOpen ? 'Hide inspect' : 'Inspect'}
                  ariaExpanded={inspectOpen}
                  onClick={() => setInspectOpen((open) => !open)}
                >
                  <EventActionIcon name="inspect" />
                  <span class="event-action-label">
                    {inspectOpen ? 'Hide inspect' : 'Inspect'}
                  </span>
                </EventActionButton>
              )}
            </span>
          )}
        </div>
        {withheld != null && (
          <p
            class="room-key-withheld-details"
            id={withheldDetailsId}
            hidden={!withheldDetailsOpen}
          >
            Axon withheld this room key from {withheld.device_count}{' '}
            {withheld.device_count === 1 ? 'device' : 'devices'} across{' '}
            {withheld.user_count}{' '}
            {withheld.user_count === 1 ? 'Matrix account' : 'Matrix accounts'}{' '}
            when you sent this message. This can include your own devices.
          </p>
        )}
        {replyTo !== null && (
          <ReplyContext
            accountId={accountId}
            roomId={event.room_id}
            threadRootId={threadRootId}
            target={timeline.replyTargets.value.get(replyTo)}
            targetId={replyTo}
            members={members}
            onJump={onReplyContextJump}
            onOpenUser={onOpenUser}
          />
        )}
        <div class="event-body">
          <SenderMismatchWarning
            event={event}
            slot={{ groupId: mismatchWarningId, style: 'text' }}
          />
          <EventBody
            event={event}
            senderDisplay={senderDisplay}
            resolveName={members.displayName}
          />
        </div>
        {reactionBurst !== null && (
          <span class="message-reaction-burst" aria-hidden="true">
            <ReactionContent accountId={accountId} reaction={reactionBurst} />
          </span>
        )}
        {inspectOpen && <EventInspector event={event} />}
        {(reactionEntries.length > 0 || pendingNewReaction) && (
          <div class="reactions">
            {reactionEntries.map(([emoji, tally]) => {
              const shownTally = presentedReactionTally(
                tally,
                gestureReaction,
                emoji,
                ownUserId,
              )
              const pending =
                gestureReaction?.emoji === emoji
                  ? gestureReaction.removing
                    ? 'removing'
                    : 'adding'
                  : null
              return (
                <ReactionChip
                  accountId={accountId}
                  key={emoji}
                  emoji={emoji}
                  tally={shownTally}
                  tooltip={reactionTooltip(emoji, shownTally, members)}
                  tooltipOpen={reactionTooltipKey === emoji}
                  onTooltipChange={changeReactionTooltip}
                  pending={pending}
                  onToggle={() =>
                    void timeline.toggleReaction(event, emoji).then((ok) => {
                      if (ok) onMutation?.()
                    })
                  }
                />
              )
            })}
            {pendingNewReaction && gestureReaction !== null && (
              <ReactionChip
                accountId={accountId}
                key={`pending-${gestureReaction.emoji}`}
                emoji={gestureReaction.emoji}
                tally={{
                  count: 1,
                  me: true,
                  senders: ownUserId === null ? [] : [ownUserId],
                  my_event_ids: [],
                }}
                tooltip={`Adding ${reactionLabel(gestureReaction.emoji)} reaction`}
                tooltipOpen={reactionTooltipKey === gestureReaction.emoji}
                onTooltipChange={changeReactionTooltip}
                pending="adding"
              />
            )}
          </div>
        )}
        {visibleReadReceipts.length > 0 && (
          <ReadReceiptsSummary
            receipts={visibleReadReceipts}
            members={members}
            accountId={accountId}
          />
        )}
        {reactionPickerOpen && (
          <ReactionPicker
            onClose={() => onSetReactionPicker(null)}
            settings={settings}
            accountId={accountId}
            roomId={event.room_id}
            onReact={(key, shortcode) => {
              onSetReactionPicker(null)
              void timeline.toggleReaction(event, key, shortcode).then((ok) => {
                if (ok) onMutation?.()
              })
            }}
          />
        )}
        {threadSummary !== undefined && onOpenThread !== undefined && (
          <button
            type="button"
            class={`thread-badge${threadUnread ? ' unread-thread-badge' : ''}`}
            onPointerDown={(pointerEvent) => {
              if (pointerEvent.pointerType === 'mouse') {
                return
              }
              pointerEvent.preventDefault()
              pointerEvent.stopPropagation()
              onOpenThread(event.event_id)
            }}
            onClick={() => onOpenThread(event.event_id)}
          >
            💬 {threadSummary.reply_count}{' '}
            {threadSummary.reply_count === 1 ? 'reply' : 'replies'}
            {threadUnread && <span class="thread-badge-new">New</span>}
          </button>
        )}
        {historyOpen && (
          <EditHistory
            accountId={accountId}
            eventId={event.event_id}
            onClose={() => setHistoryOpen(false)}
          />
        )}
        {gestureFeedback !== null && (
          <span class="message-gesture-feedback" role="status">
            {gestureFeedback}
          </span>
        )}
      </div>
      {swipeReveal !== null && (
        <span class="gesture-swipe-affordance" aria-hidden="true">
          <EventActionIcon name={swipeReveal} />
          <span>{messageGestureActionLabel(swipeReveal)}</span>
        </span>
      )}
    </li>
  )
}

/**
 * "Seen by …" for a row's receipts. Exported so a gallery row can render the
 * same sentence beneath its grid rather than growing a second phrasing.
 */
export function formatReadReceipts(
  receipts: readonly ReadReceipt[],
  members: MembersStore,
): string {
  const names = receipts.map((receipt) => members.displayName(receipt.userId))
  if (names.length === 1) {
    return `Seen by ${names[0]}`
  }
  if (names.length === 2) {
    return `Seen by ${names[0]} and ${names[1]}`
  }
  return `Seen by ${names[0]}, ${names[1]}, and ${names.length - 2} more`
}

/**
 * The "Seen by …" line, expandable to the full list of viewers. Exported so
 * the media gallery row can render the same control beneath its grid rather
 * than growing a second implementation.
 */
export function ReadReceiptsSummary({
  receipts,
  members,
  accountId,
}: {
  receipts: readonly ReadReceipt[]
  members: MembersStore
  accountId: string
}) {
  const [open, setOpen] = useState(false)
  const root = useRef<HTMLSpanElement>(null)
  useBackDismiss(open, () => setOpen(false))

  // Dismissal must be ready when the popup becomes visible; a passive effect
  // can miss Escape or an outside press delivered before the next paint.
  useLayoutEffect(() => {
    if (!open) {
      return
    }
    const onDismiss = (event: Event) => {
      if (
        event.target instanceof Node &&
        root.current?.contains(event.target)
      ) {
        return
      }
      setOpen(false)
    }
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        setOpen(false)
      }
    }
    document.addEventListener('mousedown', onDismiss)
    document.addEventListener('touchstart', onDismiss)
    document.addEventListener('keydown', onKeyDown)
    document.addEventListener('scroll', onDismiss, true)
    return () => {
      document.removeEventListener('mousedown', onDismiss)
      document.removeEventListener('touchstart', onDismiss)
      document.removeEventListener('keydown', onKeyDown)
      document.removeEventListener('scroll', onDismiss, true)
    }
  }, [open])

  return (
    <span class="read-receipts-wrap" ref={root}>
      <button
        type="button"
        class="read-receipts"
        aria-expanded={open}
        onClick={() => setOpen((was) => !was)}
      >
        {formatReadReceipts(receipts, members)}
      </button>
      {open && (
        // A static, non-selectable list of names: native `ul`/`li` with a
        // label, not `role="listbox"`, which would promise `option` roles,
        // `aria-selected` and arrow-key navigation that none of this has.
        <ul class="read-receipts-popover" aria-label="Seen by">
          {receipts.map((receipt) => (
            <li key={receipt.userId} class="read-receipts-row">
              <UserAvatar
                accountId={accountId}
                userId={receipt.userId}
                displayName={members.displayName(receipt.userId)}
                member={members.profile(receipt.userId)}
              />
              <span class="read-receipts-name">
                {members.displayName(receipt.userId)}
              </span>
            </li>
          ))}
        </ul>
      )}
    </span>
  )
}

function eventDiagnostics(event: TimelineEvent) {
  return {
    account_id: event.account_id,
    event_id: event.event_id,
    room_id: event.room_id,
    sender: event.sender,
    origin_ts: event.origin_ts,
    arrival_order: event.arrival_order,
    type: event.type,
    state_key: event.state_key ?? null,
    body: event.body ?? null,
    content: event.content ?? null,
    redacted: event.redacted,
    redaction_event_id: event.redaction_event_id ?? null,
    relates_to: event.relates_to ?? null,
    sender_trust: event.sender_trust ?? null,
    edited: event.edited,
    edit_count: event.edit_count,
    latest_edit_ts: event.latest_edit_ts ?? null,
    reactions: event.reactions ?? null,
  }
}

function EventInspector({ event }: { event: TimelineEvent }) {
  const json = JSON.stringify(eventDiagnostics(event), null, 2)
  const { status, copy } = useCopyFeedback()
  const title =
    status === 'copied'
      ? 'Copied'
      : status === 'failed'
        ? 'Could not copy'
        : 'Copy API event data'
  return (
    <section
      class="event-inspector"
      aria-label={`Event diagnostics for ${event.event_id}`}
    >
      <div class="event-inspector-title">
        <span>API event data</span>
        <span class="event-inspector-copy-cluster">
          {status !== 'idle' && (
            <span
              class={`event-copy-status${status === 'failed' ? ' error' : ''}`}
              role="status"
            >
              {status === 'copied' ? 'Copied' : 'Copy failed'}
            </span>
          )}
          <button
            type="button"
            class="ghost event-inspector-copy"
            title={title}
            aria-label="Copy API event data"
            onClick={() => void copy(json)}
          >
            <EventActionIcon name={status === 'copied' ? 'confirm' : 'copy'} />
          </button>
        </span>
      </div>
      <pre>{json}</pre>
    </section>
  )
}

export function ReactionPicker({
  onClose,
  settings,
  onReact,
  ariaLabel = 'React with',
  accountId,
  roomId,
}: {
  onClose: () => void
  settings: SettingsStore
  onReact: (key: string, shortcode?: string) => void
  accountId?: string
  roomId?: string
  ariaLabel?: string
}) {
  const { containerRef } = useModalFocus<HTMLDivElement>()
  const moreButton = useRef<HTMLButtonElement>(null)
  const shell = useRef<HTMLDivElement>(null)
  const [full, setFull] = useState(false)
  // Explicitly relinquish the compact focus trap when the portal takes over.
  // Exactly one dialog must own Tab, including during the ref transition.
  const setCompactRef = useCallback(
    (element: HTMLDivElement | null) => {
      shell.current = element
      containerRef.current = full ? null : element
    },
    [containerRef, full],
  )
  const [anchor, setAnchor] = useState<DOMRectReadOnly | null>(null)
  const recent = settings.recentReactions.value
  const quick = [
    ...QUICK_REACTIONS,
    ...recent.filter((key) => !QUICK_REACTIONS.includes(key)),
  ]
  const open = () => {
    setAnchor(moreButton.current?.getBoundingClientRect() ?? null)
    setFull(true)
  }
  useShortcuts(
    {
      '+': (event) => {
        if (!full) {
          event.preventDefault()
          open()
        }
      },
      Escape: (event) => {
        if (!full) {
          event.preventDefault()
          onClose()
        }
      },
    },
    { whileTyping: true, capture: true },
  )
  const react = (key: string, shortcode?: string) => {
    const trimmed = canonicalReactionKey(key.trim())
    if (!trimmed) return
    if (customReactionMxc(trimmed) === null)
      settings.recordRecentReaction(trimmed)
    onReact(trimmed, shortcode)
  }
  useEffect(() => {
    containerRef.current?.scrollIntoView?.({
      block: 'nearest',
      inline: 'nearest',
    })
  }, [containerRef])
  return (
    <div
      ref={setCompactRef}
      class="reaction-picker-shell"
      role="group"
      aria-label={ariaLabel}
    >
      <div class="reaction-picker">
        {quick.map((key) => (
          <button key={key} type="button" onClick={() => react(key)}>
            {key}
          </button>
        ))}
        {!full && (
          <button
            ref={moreButton}
            type="button"
            class="reaction-more"
            aria-label="More reactions"
            onClick={open}
          >
            +
          </button>
        )}
      </div>
      {full && (
        <EmojiPicker
          anchor={anchor}
          accountId={accountId}
          roomId={roomId}
          onClose={onClose}
          onSelect={react}
          relatedControls={() => shell.current}
        />
      )}
    </div>
  )
}

export function canonicalReactionKey(key: string): string {
  const withoutEmojiPresentation = key.replaceAll('\uFE0F', '')
  return QUICK_REACTIONS.includes(withoutEmojiPresentation)
    ? withoutEmojiPresentation
    : key
}

function ReactionChip({
  accountId,
  emoji,
  tally,
  tooltip,
  tooltipOpen,
  onTooltipChange,
  pending = null,
  onToggle,
}: {
  accountId: string
  emoji: string
  tally: ReactionTally
  tooltip: string
  tooltipOpen: boolean
  onTooltipChange: (key: string, open: boolean) => void
  pending?: 'adding' | 'removing' | null
  onToggle?: () => void
}) {
  const root = useRef<HTMLSpanElement>(null)
  const longPressTimer = useRef<number | null>(null)
  const suppressNextClick = useRef(false)
  const tooltipId = `reaction-tooltip-${encodeURIComponent(emoji)}-${tally.count}`

  useBackDismiss(tooltipOpen, () => onTooltipChange(emoji, false))

  const clearLongPress = () => {
    if (longPressTimer.current !== null) {
      window.clearTimeout(longPressTimer.current)
      longPressTimer.current = null
    }
  }

  useEffect(() => {
    if (!tooltipOpen) {
      return
    }
    const onDismiss = (event: Event) => {
      if (
        event.target instanceof Node &&
        root.current?.contains(event.target)
      ) {
        return
      }
      onTooltipChange(emoji, false)
    }
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        onTooltipChange(emoji, false)
      }
    }
    document.addEventListener('mousedown', onDismiss)
    document.addEventListener('touchstart', onDismiss)
    document.addEventListener('keydown', onKeyDown)
    document.addEventListener('scroll', onDismiss, true)
    return () => {
      // Removing a reaction also relinquishes its tooltip selection.
      onTooltipChange(emoji, false)
      document.removeEventListener('mousedown', onDismiss)
      document.removeEventListener('touchstart', onDismiss)
      document.removeEventListener('keydown', onKeyDown)
      document.removeEventListener('scroll', onDismiss, true)
    }
  }, [tooltipOpen, onTooltipChange, emoji])

  useEffect(
    () => () => {
      if (longPressTimer.current !== null) {
        window.clearTimeout(longPressTimer.current)
      }
    },
    [],
  )

  return (
    <span
      ref={root}
      class="reaction-chip-wrap"
      onMouseEnter={() => onTooltipChange(emoji, true)}
      onMouseLeave={() => onTooltipChange(emoji, false)}
    >
      <button
        type="button"
        class={`reaction-chip${tally.me ? ' mine' : ''}${pending === null ? '' : ` gesture-reaction-pending gesture-reaction-${pending}`}`}
        aria-label={
          customReactionMxc(emoji) === null
            ? undefined
            : reactionDescription(
                reactionLabel(emoji, tally.shortcode),
                `${tally.count}${tally.me ? ', reacted' : ''}`,
              )
        }
        aria-busy={pending === null ? undefined : 'true'}
        aria-describedby={tooltipOpen ? tooltipId : undefined}
        disabled={pending !== null}
        onFocus={() => onTooltipChange(emoji, true)}
        onBlur={() => onTooltipChange(emoji, false)}
        onTouchStart={() => {
          clearLongPress()
          // Each touch re-arms from scratch: a long press that never produced a
          // click (the user lifted and tapped elsewhere) must not leave the flag
          // set to swallow the *next* genuine tap on this chip.
          suppressNextClick.current = false
          longPressTimer.current = window.setTimeout(() => {
            suppressNextClick.current = true
            onTooltipChange(emoji, true)
          }, REACTION_TOUCH_HOLD_MS)
        }}
        onTouchMove={clearLongPress}
        onTouchEnd={clearLongPress}
        onTouchCancel={clearLongPress}
        onClick={(event) => {
          if (suppressNextClick.current) {
            event.preventDefault()
            suppressNextClick.current = false
            return
          }
          onToggle?.()
        }}
      >
        <ReactionContent
          accountId={accountId}
          reaction={emoji}
          shortcode={tally.shortcode}
        />{' '}
        {tally.count}
      </button>
      {tooltipOpen && (
        <span id={tooltipId} class="reaction-senders-tooltip" role="tooltip">
          {tooltip}
        </span>
      )}
    </span>
  )
}

function reactionDescription(label: string, detail: string): string {
  return `${label}${label.endsWith(':') ? '' : ':'} ${detail}`
}

function reactionTooltip(
  emoji: string,
  tally: ReactionTally,
  members: MembersStore,
): string {
  const names = tally.senders.map((sender) => members.displayName(sender))
  const label = reactionLabel(emoji, tally.shortcode)
  if (names.length === 0) {
    return label
  }
  const shown = names.slice(0, REACTION_TOOLTIP_NAME_LIMIT)
  const remaining = names.length - shown.length
  return remaining === 0
    ? reactionDescription(label, shown.join(', '))
    : reactionDescription(label, `${shown.join(', ')}, and ${remaining} more`)
}

/** The quoted context above a rich reply (ADR 0033 display). */
function ReplyContext({
  accountId,
  roomId,
  threadRootId,
  target,
  targetId,
  members,
  onJump,
  onOpenUser,
}: {
  accountId: string
  roomId: string
  threadRootId: string | undefined
  target: EventDto | undefined
  targetId: string
  members: MembersStore
  onJump: ((eventId: string) => void) | undefined
  onOpenUser?: OpenUserHandler
}) {
  const mismatchWarningId = useId()
  const href = appUrl(
    threadRootId === undefined
      ? localRoomPath(accountId, roomId, targetId)
      : localThreadEventPath(accountId, roomId, threadRootId, targetId),
  )
  if (target === undefined) {
    return (
      <blockquote class="reply-context muted">
        <a
          class="reply-context-link"
          href={href}
          aria-label="Jump to original message"
          onClick={(event) => {
            if (
              onJump !== undefined &&
              event.button === 0 &&
              !event.metaKey &&
              !event.ctrlKey &&
              !event.altKey &&
              !event.shiftKey
            ) {
              event.preventDefault()
              onJump(targetId)
            }
          }}
        />
        in reply to <code>{targetId}</code>
      </blockquote>
    )
  }
  const senderDisplay = members.displayName(target.sender)
  return (
    <blockquote class="reply-context">
      <a
        class="reply-context-link"
        href={href}
        aria-label={`Jump to original message from ${senderDisplay}`}
        onClick={(event) => {
          if (
            onJump !== undefined &&
            event.button === 0 &&
            !event.metaKey &&
            !event.ctrlKey &&
            !event.altKey &&
            !event.shiftKey
          ) {
            event.preventDefault()
            onJump(targetId)
          }
        }}
      />
      <UserOpenAvatar
        accountId={accountId}
        userId={target.sender}
        displayName={senderDisplay}
        member={members.profile(target.sender)}
        onOpenUser={onOpenUser}
      />
      <span class="reply-context-copy">
        <UserOpenName
          userId={target.sender}
          displayName={senderDisplay}
          onOpenUser={onOpenUser}
        />{' '}
        <SenderMismatchWarning
          accountId={accountId}
          event={target}
          slot={{ groupId: mismatchWarningId, style: 'icon' }}
        />
        <SenderMismatchWarning
          accountId={accountId}
          event={target}
          slot={{ groupId: mismatchWarningId, style: 'text' }}
        />
        <span class="muted reply-context-body">
          <ReplyContextBody event={target} senderDisplay={senderDisplay} />
        </span>
      </span>
    </blockquote>
  )
}

function ReplyContextBody({
  event,
  senderDisplay,
}: {
  event: EventDto
  senderDisplay: string
}) {
  const { timelineMediaExpanded } = useServices()
  if (event.redacted) return <>message deleted</>
  const poll = pollText(event)
  if (poll !== null) return <>{clip(poll, 200)}</>
  // The quote's jump link covers its body. Collapsed media stays a text
  // excerpt here so preview/download buttons cannot sit beneath that link.
  const collapsedMedia =
    !timelineMediaExpanded.value && parseMedia(event) !== null
  const formattedBody = (
    event.content as { formatted_body?: unknown } | null | undefined
  )?.formatted_body
  if (!collapsedMedia && typeof formattedBody === 'string') {
    return <EventBody event={event} senderDisplay={senderDisplay} />
  }
  return <>{clip(event.body ?? '…', 200)}</>
}

function clip(text: string, max: number): string {
  return text.length > max ? `${text.slice(0, max)}...` : text
}
