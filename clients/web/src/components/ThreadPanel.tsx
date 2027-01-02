import { stickerFromImage } from '../emoji-packs'
import { type InlineEmojiReference } from '../inline-emoji'
import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'preact/hooks'
import { useLocation } from 'preact-iso'
import { inBackground } from '../api/client'
import { timelineEvent } from '../api/frames'
import { lookupTarget } from '../api/recovery'
import { useShellActions } from '../shell-actions'
import { useServices } from '../services'
import type { MembersStore } from '../stores/members'
import type { RoomDto } from '../stores/room-list'
import type { ThreadUnreadStore } from '../stores/thread-unread'
import type { PollRef } from '../stores/polls'
import { threadRootId } from '../stores/threads'
import { localThreadEventPath } from '../matrix-to'
import { createTimelineStore, type EventDto } from '../stores/timeline'
import type { TimelineEvent, TimelineStore } from '../stores/timeline'
import {
  maxByArrivalOrder,
  maxByArrivalOrderBelow,
  viewMayClaimReadState,
} from '../timeline/arrival-order'
import {
  hiddenByRedaction,
  hiddenPollEnd,
  NO_THREAD_ROOTS,
} from '../timeline/visibility'
import { isPollStart } from '../polls'
import {
  anchorCaughtUp,
  observeNewestSeen,
  type NewestSeen,
} from '../timeline/newest-seen'
import {
  Composer,
  type ComposerAutocompleteOption,
  type SubmittedPreviews,
} from './Composer'
import { ErrorBanner } from './ErrorBanner'
import { ReactionTrustRecovery } from './SendTrustRecovery'
import {
  LINKED_EVENT_MESSAGES,
  LINKED_THREAD_ROOT_MISSING,
  LinkedEventNotice,
} from './LinkedEventNotice'
import { Fragment, type ComponentChildren } from 'preact'
import { MediaViewerProvider } from '../media/media-viewer'
import { MediaGalleryRow } from './MediaGalleryRow'
import { sameLocalDay } from '../calendar-day'
import { DaySeparator } from './DaySeparator'
import { groupMediaRuns, rowTs } from '../timeline/group-media-runs'
import { EventBody } from './EventBody'
import { isEditable, MessageEventRow } from './MessageEventRow'
import { NewPollArea } from './NewPoll'
import { newPollOpener } from './new-poll-opener'
import {
  UserOpenAvatar,
  UserOpenName,
  type OpenUserHandler,
} from './UserOpenTarget'
import { useMessageComposer, type ComposerAction } from './use-message-composer'
import { SenderMismatchWarning } from './SenderMismatchWarning'
import { useBackDismiss } from '../back-dismiss'

type ThreadCommandHandler = (
  body: string,
  timeline: TimelineStore,
  visibleEvents: readonly TimelineEvent[],
  isVisibleEvent: (event: TimelineEvent) => boolean,
  action: ComposerAction | null,
  setAction: (action: ComposerAction | null) => void,
  setReactionPickerEventId: (eventId: string | null) => void,
  formatComposerBody: ReturnType<
    typeof useMessageComposer
  >['formatComposerBody'],
) => boolean | Promise<boolean>

function ThreadRoot({
  accountId,
  rootId,
  root,
  members,
  compact = false,
  onOpenUser,
}: {
  accountId: string
  rootId: string
  root: EventDto | undefined
  members: MembersStore
  compact?: boolean
  onOpenUser?: OpenUserHandler
}) {
  const mismatchWarningId = useId()
  const senderDisplay =
    root === undefined ? '' : members.displayName(root.sender)
  return (
    <div class={`thread-root${compact ? ' compact' : ''}`}>
      {root !== undefined ? (
        <>
          <UserOpenAvatar
            accountId={accountId}
            userId={root.sender}
            displayName={senderDisplay}
            member={members.profile(root.sender)}
            onOpenUser={onOpenUser}
          />
          <span class="thread-root-copy">
            <UserOpenName
              userId={root.sender}
              displayName={senderDisplay}
              onOpenUser={onOpenUser}
            />{' '}
            <SenderMismatchWarning
              event={root}
              slot={{ groupId: mismatchWarningId, style: 'icon' }}
            />
            <SenderMismatchWarning
              event={root}
              slot={{ groupId: mismatchWarningId, style: 'text' }}
            />
            <EventBody
              event={root}
              senderDisplay={senderDisplay}
              resolveName={members.displayName}
              showLinkPreviews={!compact}
              pollAsText={compact}
            />
          </span>
        </>
      ) : (
        <span class="muted">
          root <code>{rootId}</code>
        </span>
      )}
    </div>
  )
}

/**
 * One open thread (ADR 0046, M-W7; ADR 0032): the root event, the
 * thread-scoped timeline, and a composer that sends into the thread. Opened
 * via `?thread=<root_id>` — the deep-link contract — and closed by clearing
 * that query param (the parent owns the routing).
 */
export function ThreadPanel({
  accountId,
  roomId,
  rootId,
  rootEvent,
  ownUserId,
  members,
  rooms,
  roomTitles,
  threadUnread,
  mayNameRoomReceipt = false,
  receiptCeiling = null,
  onCommand,
  roomCompletions,
  onClose,
  onOpenUser,
  covered = false,
  highlightedEventId = null,
  identityWarning,
}: {
  accountId: string
  roomId: string
  rootId: string
  rootEvent: EventDto | undefined
  ownUserId: string | null
  members: MembersStore
  rooms: readonly RoomDto[]
  roomTitles: ReadonlyMap<string, string>
  threadUnread: ThreadUnreadStore
  /**
   * Whether the room stream is caught up, so a member of *this* thread is a
   * legal target for the room's Matrix receipt (ADR 0096). The room page owns
   * that judgement; this panel adds the half only it can know — that its own
   * slice reaches the thread's newest reply. Defaults to `false`: a caller that
   * has not thought about it must not have a receipt sent on its behalf.
   */
  mayNameRoomReceipt?: boolean
  /**
   * Exclusive upper bound in `arrival_order` on what this panel may name: the
   * first reply above the room's own target belonging to a thread this panel is
   * not showing. A receipt covers everything at or below its target, so naming
   * past that bound would acknowledge a reply the user has never opened.
   * `null` means nothing is in the way.
   */
  receiptCeiling?: number | null
  onCommand?: ThreadCommandHandler
  roomCompletions?(query: string): ComposerAutocompleteOption[]
  onClose: () => void
  /** Opens User information for a sender in this thread. */
  onOpenUser?: OpenUserHandler
  /**
   * User information is open over this thread. The panel stays mounted so its
   * scroll and composer survive. `inert` takes it out of the tab order, and
   * wide layouts hide it so it does not become a fourth column.
   */
  covered?: boolean
  /** An event in this thread to fetch, reveal, and highlight. */
  highlightedEventId?: string | null
  identityWarning?: ComponentChildren
}) {
  useBackDismiss(true, onClose)
  const {
    api,
    deviceState,
    ephemeralSender,
    readActivity,
    live,
    media,
    search,
    settings,
    messageGestures,
    attachments: staging,
    linkPreviews: linkPreviewCache,
    capabilities,
    outbox,
    platform,
    polls,
    newPolls,
    imagePacks,
  } = useServices()
  const packRevision = () => imagePacks.revision(accountId)
  const readResumes = readActivity.resumes.value
  const location = useLocation()
  const { notificationRecovery } = useShellActions()
  const hideRedacted = settings.hideRedactedEvents.value
  const thread = useMemo(
    () =>
      createTimelineStore(
        api,
        media,
        accountId,
        roomId,
        rootId,
        capabilities,
        outbox,
        polls,
      ),
    [api, media, accountId, roomId, rootId, capabilities, outbox, polls],
  )
  useEffect(() => {
    const stopWatchingGrant = thread.watchOutboxGrant()
    void thread.refreshOutbox()
    // The panel can close while its queued sends are still running.
    return stopWatchingGrant
  }, [thread])
  const [root, setRoot] = useState<EventDto | undefined>(rootEvent)
  const [reactionPickerEventId, setReactionPickerEventId] = useState<
    string | null
  >(null)
  const [actionsOpenEventId, setActionsOpenEventId] = useState<string | null>(
    null,
  )
  const rootIsPoll = root !== undefined && isPollStart(root)
  /** After a local refresh, ignore the parent's possibly-stale root copy. */
  const rootRefreshed = useRef(false)
  const refetchRoot = useCallback(() => {
    const poll: PollRef = { accountId, roomId, eventId: rootId }
    const pollMark = polls.mark()
    inBackground(
      api
        .GET('/v1/accounts/{account_id}/events/{event_id}', {
          params: { path: { account_id: accountId, event_id: rootId } },
        })
        .then(({ data }) => {
          if (data !== undefined) {
            rootRefreshed.current = true
            setRoot(data.data)
            if (isPollStart(data.data) && polls.changedSince(poll, pollMark))
              polls.refresh(poll)
          }
        }),
    )
  }, [api, polls, accountId, roomId, rootId])
  /** Scopes the viewer's focus-restore lookup to this panel's own rows. */
  const threadListRef = useRef<HTMLOListElement>(null)
  const rootRef = useRef<HTMLDivElement>(null)
  /** The panel's scroller — the root the bottom-edge observers measure in. */
  const scrollerRef = useRef<HTMLDivElement>(null)
  const [rootPinned, setRootPinned] = useState(false)
  const revealedEventId = useRef<string | null>(null)
  const targetEventId =
    highlightedEventId ??
    (typeof location.query.event === 'string' ? location.query.event : null)
  /** The thread's root is verified absent: the server answered 404 for it. */
  const [rootMissing, setRootMissing] = useState(false)
  useEffect(() => {
    setRootMissing(false)
  }, [rootId])
  /** The linked reply whose "deleted" notice the user dismissed. */
  const [dismissedHiddenTarget, setDismissedHiddenTarget] = useState<
    string | null
  >(null)
  // Reset with the rest of the panel's notice state: a dismissal lasts while
  // its link and thread are current, as on the room page.
  useEffect(() => {
    setDismissedHiddenTarget((current) =>
      current === targetEventId ? current : null,
    )
  }, [rootId, targetEventId])

  // The full root always stays in the scrollable thread. Once it has scrolled
  // out of view, a compact overlay replaces it at the top of the scrollport.
  // Keeping that overlay before the root in the DOM makes its sticky position
  // independent of the full root's height.
  const handleThreadScroll = (event: Event) => {
    const scroller = event.currentTarget as HTMLDivElement
    const scrollTop = scroller.scrollTop
    const root = rootRef.current
    if (root === null) {
      return
    }
    const rootHasPassed = scrollTop >= root.offsetHeight
    if (rootPinned) {
      if (!rootHasPassed) {
        setRootPinned(false)
      }
      return
    }
    if (rootHasPassed) {
      setRootPinned(true)
    }
  }

  useEffect(() => {
    setRootPinned(false)
  }, [rootId])

  // The root starts as a compact placeholder for cold thread links. Once its
  // real event arrives, its height can change substantially without another
  // scroll event; recalculate the overlay state from the current geometry.
  useLayoutEffect(() => {
    const rootElement = rootRef.current
    const scroller = rootElement?.parentElement
    if (rootElement === null || scroller === null || scroller === undefined) {
      return
    }
    setRootPinned(scroller.scrollTop >= rootElement.offsetHeight)
  }, [root])
  const attachmentScope = `${accountId}\0${roomId}\0${rootId}`
  const {
    setAction,
    banner: composerBanner,
    attachable,
    attachments,
    stage,
    removeAttachment,
    dragging,
    dropHandlers,
    dropProblem,
    formatComposerBody,
    editInlineEmoji,
    mentionCompletions,
    roomReferenceCompletions,
    emojiCompletions,
    submitMessage,
    composerLinkPreviews,
    action,
  } = useMessageComposer({
    timeline: thread,
    accountId,
    members,
    rooms,
    roomTitles,
    ownUserId,
    attachmentScope,
    onMutation: search.clear,
    staging,
    nativeDrops: platform.onNativeFileDrop,
    linkPreviews: {
      setting: settings.linkPreviews.value,
      device: platform.linkPreview,
      api,
      cache: linkPreviewCache,
      capabilities,
    },
  })

  /**
   * A thread send cannot change the root, so only an edit *of* the root pays
   * for a re-read. The composer clears `action` before it awaits, so the
   * target is captured here, in the render that owns it.
   */
  const submitThreadMessage = async (
    body: string,
    inlineEmoji?: readonly InlineEmojiReference[],
    previews?: SubmittedPreviews,
  ): Promise<boolean> => {
    const editingRoot =
      action?.kind === 'edit' && action.event.event_id === rootId
    const ok = await submitMessage(body, inlineEmoji, previews)
    if (ok && editingRoot) {
      refetchRoot()
    }
    return ok
  }

  // The room page's `?event=` jump owns the main timeline. A thread needs the
  // same lookup against its own paged endpoint, otherwise a deep link closes
  // the panel and lands in the room timeline instead.
  useEffect(() => {
    if (targetEventId === null) {
      void thread.loadLatest()
      return
    }
    // A reply may explicitly target the thread root. The root is not a
    // `m.thread` relation, but it is already represented above the timeline;
    // do not discard an already-loaded reply position by reloading the thread.
    if (targetEventId === rootId) {
      // A cold root deep link still needs the initial reply page; without it
      // the store remains in its initial loading state forever.
      if (thread.events.value.length === 0) {
        void thread.loadLatest()
      }
      return
    }
    if (thread.events.value.some((event) => event.event_id === targetEventId)) {
      return
    }
    let cancelled = false
    inBackground(
      lookupTarget(api, accountId, targetEventId, notificationRecovery).then(
        ({ data }) => {
          if (cancelled || notificationRecovery?.signal.aborted) {
            return
          }
          // A 404 here is RoomPage's to report: it runs the same lookup for
          // the same `?event=`, verifies the target absent and drops it.
          if (data === undefined || threadRootId(data.data) !== rootId) {
            void thread.loadLatest(notificationRecovery)
            return
          }
          // No "not on this page" notice after the jump: the thread timeline
          // route does not honour `at_ts` and serves its newest page, so a
          // reply older than that page is absent from a page that was never
          // bounded at its timestamp. Absence here proves nothing (#1146).
          void thread.jumpTo(data.data.origin_ts, notificationRecovery)
        },
        () => {
          if (!cancelled && !notificationRecovery?.signal.aborted)
            void thread.loadLatest(notificationRecovery)
        },
      ),
    )
    return () => {
      cancelled = true
    }
  }, [api, accountId, rootId, thread, targetEventId, notificationRecovery])

  /**
   * Whether this panel is showing the thread's newest replies, the same pair of
   * conditions the room stream derives as `showingNewestEvents` (#136): not
   * parked on an anchor, *and* the loaded slice reaches the live end. Both are
   * needed here for the same reasons they are there — `highlightedEventId` opens
   * the panel on an old reply and `jumpTo` parks the slice below the tail, while
   * a live-end slice says nothing about an anchor the panel is still resolving.
   * As there, `caughtUp` is the only release for an anchored panel.
   */
  const isVisibleEvent = (event: TimelineEvent): boolean =>
    !hiddenPollEnd(event) &&
    !hiddenByRedaction(event, hideRedacted, NO_THREAD_ROOTS)
  /**
   * A linked reply that is loaded but filtered out by "hide deleted messages",
   * or a poll end that closed nothing, has no row to reveal, so the jump would silently show nothing. The room
   * page leaves thread replies to this panel.
   */
  const hiddenTarget =
    targetEventId === null ||
    targetEventId === rootId ||
    targetEventId === dismissedHiddenTarget
      ? undefined
      : thread.events.value.find(
          (event) => event.event_id === targetEventId && !isVisibleEvent(event),
        )
  const visibleEvents = thread.events.value.filter(isVisibleEvent)

  /**
   * The newest reply an anchored panel has shown the reader the bottom of — the
   * thread half of the notification-tap fix (`timeline/newest-seen.ts`). A tap
   * on a thread reply opens `?thread=<root>&event=<reply>`, usually the newest
   * reply; without this the panel stayed anchored, and claimed nothing, for as
   * long as it was open.
   */
  const viewScope = `${accountId}\0${roomId}\0${rootId}`
  const [newestSeen, setNewestSeen] = useState<NewestSeen | null>(null)
  const newestRenderedId = visibleEvents.at(-1)?.event_id ?? null
  const caughtUp = anchorCaughtUp({
    seen: newestSeen,
    scope: viewScope,
    anchor: targetEventId,
    atEnd: thread.atEnd.value,
    newestRenderedId,
  })
  /** Reports the newest row's bottom on screen; see `observeNewestSeen`. */
  const watchNewestSeen = useCallback(
    (marker: HTMLDivElement | null) => {
      const root = scrollerRef.current
      if (
        marker === null ||
        root === null ||
        targetEventId === null ||
        newestRenderedId === null
      ) {
        return
      }
      const anchor = targetEventId
      const eventId = newestRenderedId
      return observeNewestSeen(
        marker,
        root,
        () => revealedEventId.current === anchor,
        () => setNewestSeen({ scope: viewScope, anchor, eventId }),
      )
    },
    [targetEventId, newestRenderedId, viewScope],
  )
  /**
   * Walk forward from a jump. `jumpTo` parks the slice short of the tail
   * (`atEnd` false) and only `loadNewer` flips it back, so a panel opened on a
   * reply — even the newest one — otherwise never learned it was at the live
   * end, and could never claim the thread read. Same shape as the room
   * stream's bottom sentinel.
   */
  const watchBottomSentinel = useCallback(
    (sentinel: HTMLDivElement | null) => {
      const root = scrollerRef.current
      if (
        sentinel === null ||
        root === null ||
        typeof IntersectionObserver === 'undefined'
      ) {
        return
      }
      const observer = new IntersectionObserver(
        (entries) => {
          if (
            sentinel.isConnected &&
            entries.some((entry) => entry.isIntersecting)
          ) {
            void thread.loadNewer()
          }
        },
        { root },
      )
      observer.observe(sentinel)
      return () => observer.disconnect()
    },
    [thread],
  )

  const showingNewestReplies = viewMayClaimReadState({
    anchoredTo: caughtUp ? null : targetEventId,
    atEnd: thread.atEnd.value,
    loading: thread.loading.value,
  })

  useEffect(() => {
    // Read state may only be claimed from a view that showed the newest replies
    // (#154). Everything below this line is a claim: the thread marker is
    // cross-device, `markThreadRead` clears the unread-threads entry outright,
    // and the receipt is a homeserver-visible acknowledgement of the whole room
    // up to its target. A panel opened on a deep link has displayed none of that
    // until it catches up past its anchor (`caughtUp`: at the live end with the
    // newest reply's bottom on screen, which is where a notification tap lands).
    if (!showingNewestReplies || !readActivity.canAutoRead()) {
      return
    }
    // One set of replies, three claims derived from it — the marker, the unread
    // flag, and the receipt — so they cannot disagree about what was shown.
    // They did: `latest` was display-order and unfiltered while the receipt
    // target was arrival-order and filtered, so a backfilled reply (display-
    // early, arrival-late) left the marker understating what the panel had
    // rendered. `RoomPage.isRead` then read that understatement as "still
    // unread", made the reply a blocker, and the room receipt could never
    // extend past it — the badge-never-clears bug this ADR exists to end,
    // through a second door (review, blocking).
    const shown = thread.events.value.filter(
      (event) =>
        !event.event_id.startsWith('local:') &&
        !hiddenByRedaction(event, hideRedacted, NO_THREAD_ROOTS),
    )
    const displayLast = shown.at(-1)
    const arrivalMax = maxByArrivalOrder(shown)
    if (displayLast === undefined || arrivalMax === null) {
      return
    }
    // Where the "read to here" line sits, in display order — and how far the
    // panel has read in arrival order, which is a different question and now a
    // separate field rather than something a later reader has to re-derive.
    deviceState.advanceThreadReadMarker(
      accountId,
      roomId,
      rootId,
      displayLast.event_id,
      displayLast.origin_ts,
      arrivalMax.arrival_order,
    )
    threadUnread.markThreadRead(accountId, roomId, rootId)
    if (!mayNameRoomReceipt) {
      return
    }
    // The receipt names the arrival-max member (ADR 0089), bounded by the
    // ceiling: a reply from another thread sitting above some of this thread's
    // members still leaves the members below it safe to acknowledge, and
    // reaching as far as is honest is the difference between a badge that
    // clears and one that does not. The room stream names its own target from
    // the main timeline; `ephemeral-sender`'s forward-only floor merges the two
    // picks, so neither call site needs to know about the other.
    const target = maxByArrivalOrderBelow(shown, receiptCeiling)
    if (target !== null) {
      ephemeralSender.noteRead(
        accountId,
        roomId,
        target.event_id,
        target.arrival_order,
      )
    }
  }, [
    thread.loading.value,
    thread.events.value,
    showingNewestReplies,
    mayNameRoomReceipt,
    receiptCeiling,
    hideRedacted,
    deviceState,
    ephemeralSender,
    readActivity,
    readResumes,
    threadUnread,
    accountId,
    roomId,
    rootId,
  ])

  // Live replies while the panel is open, mirroring RoomPage's two effects
  // (WCR-06): the store self-filters to this room and thread, so every
  // timeline frame can be offered. Without this an open thread went silently
  // stale — the main timeline hides thread members, so nothing else showed
  // an incoming reply.
  useEffect(() => {
    return live.subscribe((frame) => {
      const event = timelineEvent(frame)
      if (event === null) {
        return
      }
      thread.ingestLive(event)
      if (event.event_id === rootId) {
        rootRefreshed.current = true
        // A live frame never carries the poll; `poll.changed` follows it.
        setRoot((current) =>
          current?.type === event.type && !event.redacted
            ? { ...event, poll: event.poll ?? current.poll }
            : event,
        )
        return
      }
      const relates = event.relates_to as {
        rel_type?: unknown
        event_id?: unknown
      } | null
      if (
        typeof relates?.event_id === 'string' &&
        relates.event_id === rootId &&
        (relates.rel_type === 'm.annotation' ||
          relates.rel_type === 'm.replace')
      ) {
        refetchRoot()
        return
      }
      const redacts = (event.content as { redacts?: unknown } | null)?.redacts
      if (event.type === 'm.room.redaction' && redacts === rootId) {
        refetchRoot()
      }
    })
  }, [live, refetchRoot, rootId, thread])

  useLayoutEffect(
    () =>
      live.onRecovery((recovery) => {
        void thread.loadLatest(recovery)
        if (rootIsPoll) polls.refresh({ accountId, roomId, eventId: rootId })
      }),
    [live, thread, polls, rootIsPoll, accountId, roomId, rootId],
  )

  // The root is not in the thread's own slice, so its poll is kept here.
  useEffect(() => {
    const here = (ref: PollRef) =>
      ref.accountId === accountId && ref.roomId === roomId
    return polls.attach({
      holdsPoll: (ref) =>
        here(ref) && (ref.eventId === rootId || thread.holdsPoll(ref.eventId)),
      applyPoll: (ref, poll) => {
        if (!here(ref)) return
        thread.applyPoll(ref.eventId, poll)
        if (ref.eventId === rootId)
          setRoot((current) =>
            current === undefined || current.redacted
              ? current
              : { ...current, poll },
          )
      },
    })
  }, [polls, thread, accountId, roomId, rootId])
  // The copy this panel opened with can be an old one.
  useEffect(() => {
    if (rootIsPoll) polls.refresh({ accountId, roomId, eventId: rootId })
  }, [polls, rootIsPoll, accountId, roomId, rootId])

  useEffect(() => {
    if (rootEvent === undefined || rootRefreshed.current) {
      return
    }
    setRoot(rootEvent)
  }, [rootEvent])

  useEffect(() => {
    if (root !== undefined) {
      return
    }
    let cancelled = false
    inBackground(
      api
        .GET('/v1/accounts/{account_id}/events/{event_id}', {
          params: { path: { account_id: accountId, event_id: rootId } },
        })
        .then(({ data, response }) => {
          if (cancelled) {
            return
          }
          if (data === undefined) {
            if (response.status === 404) {
              setRootMissing(true)
            }
            return
          }
          if (!rootRefreshed.current) {
            setRoot((current) => current ?? data.data)
          }
        }),
    )
    return () => {
      cancelled = true
    }
  }, [api, accountId, rootId, root])

  /**
   * `ArrowUp` on an empty thread composer edits the newest message we can edit
   * *in this thread* (ADR 0078), as the room composer does for the room.
   *
   * Newest by arrival order, not by position: the thread store does not keep
   * the room timeline's oldest-first order, so "the last element" would be the
   * oldest message here.
   */
  const editLast = () => {
    const newest = maxByArrivalOrder(
      thread.events.value.filter((event) => isEditable(event, ownUserId)),
    )
    if (newest !== null) {
      setAction({ kind: 'edit', event: newest })
    }
  }

  /**
   * Threads group images exactly as the room timeline does — the same
   * function, so "must not regress" is "provably one code path" (ADR 0081).
   */
  const rows = useMemo(() => groupMediaRuns(visibleEvents), [visibleEvents])
  const jumpToReplyContext = useCallback(
    (eventId: string) => {
      location.route(
        localThreadEventPath(accountId, roomId, rootId, eventId),
        true,
      )
    },
    [accountId, location, roomId, rootId],
  )

  useLayoutEffect(() => {
    if (targetEventId === null || revealedEventId.current === targetEventId) {
      return
    }
    if (targetEventId === rootId) {
      rootRef.current?.scrollIntoView?.({ block: 'start', inline: 'nearest' })
      revealedEventId.current = targetEventId
      return
    }
    const row = [
      ...(threadListRef.current?.querySelectorAll<HTMLElement>(
        '[data-event-id]',
      ) ?? []),
    ].find((element) => element.getAttribute('data-event-id') === targetEventId)
    if (row !== undefined) {
      row.scrollIntoView?.({ block: 'center', inline: 'nearest' })
      revealedEventId.current = targetEventId
    }
  }, [rootId, targetEventId, visibleEvents])

  /** One ordinary reply row; reused by a gallery's ungroup control. */
  const renderRow = (event: TimelineEvent) => (
    <MessageEventRow
      event={event}
      timeline={thread}
      members={members}
      accountId={accountId}
      ownUserId={ownUserId}
      highlighted={event.event_id === targetEventId}
      settings={settings}
      messageGestures={messageGestures.preferences.value}
      reactionPickerOpen={reactionPickerEventId === event.event_id}
      onSetReactionPicker={setReactionPickerEventId}
      actionsOpen={actionsOpenEventId === event.event_id}
      onOpenActions={() => setActionsOpenEventId(event.event_id)}
      onReply={(replyTo) => setAction({ kind: 'reply', event: replyTo })}
      onEdit={(editing) => setAction({ kind: 'edit', event: editing })}
      showThreadAction={false}
      threadRootId={rootId}
      onReplyContextJump={jumpToReplyContext}
      onOpenUser={onOpenUser}
      onMutation={search.clear}
    />
  )

  return (
    <aside
      class={`thread-panel${covered ? ' thread-panel-covered' : ''}`}
      aria-label="Thread"
      inert={covered}
      {...(attachable ? dropHandlers : {})}
    >
      {dropProblem !== null && !dragging && (
        <p class="drop-problem" role="alert">
          {dropProblem}
        </p>
      )}
      {dragging && (
        <div class="drop-overlay" aria-hidden="true">
          <p>Drop to attach</p>
        </div>
      )}
      <div class="overlay-head">
        <h2>Thread</h2>
        <button type="button" class="ghost" onClick={onClose}>
          Close
        </button>
      </div>

      <ErrorBanner error={thread.error} />
      <ReactionTrustRecovery
        key={JSON.stringify([accountId, roomId, thread.threadRoot])}
        timeline={thread}
        accountId={accountId}
        roomId={roomId}
      />
      <LinkedEventNotice
        message={
          hiddenTarget !== undefined
            ? LINKED_EVENT_MESSAGES[
                hiddenPollEnd(hiddenTarget) ? 'filtered' : 'deleted'
              ]
            : rootMissing && root === undefined
              ? LINKED_THREAD_ROOT_MISSING
              : null
        }
        onDismiss={() => {
          if (hiddenTarget !== undefined) {
            setDismissedHiddenTarget(targetEventId)
          } else {
            setRootMissing(false)
          }
        }}
      />

      <div
        class="thread-timeline"
        ref={scrollerRef}
        onScroll={handleThreadScroll}
      >
        {rootPinned && (
          <div class="thread-root-preview">
            <ThreadRoot
              accountId={accountId}
              rootId={rootId}
              root={root}
              members={members}
              compact
              onOpenUser={onOpenUser}
            />
          </div>
        )}
        <div ref={rootRef}>
          {root !== undefined ? (
            <div class="thread-root thread-root-event">
              <ol class="event-list">
                <DaySeparator ts={root.origin_ts} />
                <MessageEventRow
                  event={root}
                  timeline={thread}
                  members={members}
                  accountId={accountId}
                  ownUserId={ownUserId}
                  highlighted={root.event_id === targetEventId}
                  settings={settings}
                  messageGestures={messageGestures.preferences.value}
                  reactionPickerOpen={reactionPickerEventId === root.event_id}
                  onSetReactionPicker={setReactionPickerEventId}
                  actionsOpen={actionsOpenEventId === root.event_id}
                  onOpenActions={() => setActionsOpenEventId(root.event_id)}
                  onReply={(replyTo) =>
                    setAction({ kind: 'reply', event: replyTo })
                  }
                  onEdit={(editing) =>
                    setAction({ kind: 'edit', event: editing })
                  }
                  showThreadAction={false}
                  threadRootId={rootId}
                  onReplyContextJump={jumpToReplyContext}
                  onOpenUser={onOpenUser}
                  onMutation={() => {
                    search.clear()
                    refetchRoot()
                  }}
                />
              </ol>
            </div>
          ) : (
            <div class="thread-root">
              <span class="muted">
                root <code>{rootId}</code>
              </span>
            </div>
          )}
        </div>
        {thread.loading.value ? (
          <p class="muted">Loading thread…</p>
        ) : (
          <>
            {!thread.atStart.value && (
              <button
                type="button"
                class="timeline-edge"
                disabled={thread.loadingOlder.value}
                onClick={() => void thread.loadOlder()}
              >
                {thread.loadingOlder.value ? 'Loading…' : 'Load older replies'}
              </button>
            )}
            {/* Its own provider: a thread's images are a separate sequence
                from the room's, so paging inside one must not wander into
                the other. */}
            <MediaViewerProvider
              accountId={accountId}
              events={visibleEvents}
              onLoadOlder={() => thread.loadOlder()}
              atStart={thread.atStart.value}
              findRow={(eventId) =>
                [
                  ...(threadListRef.current?.querySelectorAll<HTMLElement>(
                    '[data-event-id]',
                  ) ?? []),
                ].find((el) => el.getAttribute('data-event-id') === eventId) ??
                null
              }
              actions={{
                ownUserId,
                onReply: (event) => setAction({ kind: 'reply', event }),
                onReact: (event) => setReactionPickerEventId(event.event_id),
                onDelete: async (event) => {
                  const deleted = await thread.redact(event.event_id)
                  if (deleted) search.clear()
                  return deleted
                },
              }}
            >
              <div class="timeline-list-shell">
                <ol ref={threadListRef} class="event-list thread-list">
                  {rows.map((row, index) => {
                    const previousTs =
                      index === 0
                        ? (root?.origin_ts ?? null)
                        : rowTs(rows[index - 1])
                    const ts = rowTs(row)
                    // A pending root is not the same as no root. Until it
                    // resolves there is no day to compare the first reply
                    // against, and treating that as "new day" flashes a
                    // separator that disappears once the root lands —
                    // reliably so on WebKit, which loses that race.
                    const rootPending = index === 0 && root === undefined
                    return (
                      <Fragment key={row.key}>
                        {!rootPending &&
                          (previousTs === null ||
                            !sameLocalDay(previousTs, ts)) && (
                            <DaySeparator ts={ts} />
                          )}
                        {row.kind === 'gallery' ? (
                          <MediaGalleryRow
                            events={row.events}
                            accountId={accountId}
                            members={members}
                            highlighted={targetEventId}
                            renderEvent={renderRow}
                            timeline={thread}
                            ownUserId={ownUserId}
                            messageGestures={messageGestures.preferences.value}
                            onReply={(replyTo) =>
                              setAction({ kind: 'reply', event: replyTo })
                            }
                            onEdit={(editing) =>
                              setAction({ kind: 'edit', event: editing })
                            }
                            showThreadAction={false}
                            onMutation={search.clear}
                          />
                        ) : (
                          renderRow(row.event)
                        )}
                      </Fragment>
                    )
                  })}
                </ol>
              </div>
            </MediaViewerProvider>
            {targetEventId !== null && thread.atEnd.value && (
              <div
                class="timeline-newest-seen"
                ref={watchNewestSeen}
                aria-hidden="true"
              />
            )}
            {!thread.atEnd.value && (
              <>
                {/* Above the button, as in the room stream: whatever reveals
                    the button reveals the sentinel too. */}
                <div ref={watchBottomSentinel} />
                <button
                  type="button"
                  class="timeline-edge"
                  disabled={thread.loadingNewer.value}
                  onClick={() => void thread.loadNewer()}
                >
                  {thread.loadingNewer.value
                    ? 'Loading…'
                    : 'Load newer replies'}
                </button>
              </>
            )}
          </>
        )}
      </div>

      {identityWarning}
      <NewPollArea
        accountId={accountId}
        roomId={roomId}
        threadRoot={rootId}
        action={action}
        setAction={setAction}
        onMutation={search.clear}
      />
      <Composer
        placeholder="Reply in thread"
        autoFocus
        height={settings.messageComposerHeight.value}
        onHeightChange={(height) =>
          (settings.messageComposerHeight.value = height)
        }
        key={
          action?.kind === 'edit'
            ? `edit:${accountId}:${roomId}:${rootId}:${action.event.event_id}`
            : `send:${accountId}:${roomId}:${rootId}`
        }
        banner={composerBanner}
        editTrustRecovery={
          action?.kind === 'edit' && action.trustFailure !== undefined
            ? { accountId, roomId, failure: action.trustFailure }
            : undefined
        }
        onEditLast={editLast}
        initialValue={
          action?.kind === 'edit'
            ? (action.draft ?? action.event.body ?? '')
            : ''
        }
        initialInlineEmoji={action?.kind === 'edit' ? editInlineEmoji : []}
        mentionCompletions={mentionCompletions}
        roomReferenceCompletions={roomReferenceCompletions}
        emojiCompletions={emojiCompletions}
        emoji={{ api, accountId, roomId, packRevision }}
        onCommand={
          onCommand === undefined
            ? undefined
            : (body) =>
                onCommand(
                  body,
                  thread,
                  visibleEvents,
                  isVisibleEvent,
                  action,
                  setAction,
                  setReactionPickerEventId,
                  formatComposerBody,
                )
        }
        roomCompletions={roomCompletions}
        stickers={
          action?.kind === 'edit'
            ? undefined
            : {
                api,
                accountId,
                roomId,
                packRevision,
                onSelect: (image) => {
                  const replyTo =
                    action?.kind === 'reply' ? action.event.event_id : undefined
                  if (action?.kind === 'reply') setAction(null)
                  void thread.sendSticker(stickerFromImage(image), {
                    replyTo,
                    senderId: ownUserId ?? undefined,
                  })
                },
              }
        }
        attachmentScope={attachmentScope}
        onAttach={attachable ? stage : undefined}
        attachments={{ ...attachments, onRemove: removeAttachment }}
        // The store is thread-scoped, so `thread_root` is already implied.
        onSubmit={submitThreadMessage}
        linkPreviews={composerLinkPreviews}
        onNewPoll={newPollOpener(
          { newPolls, capabilities },
          { accountId, roomId, threadRoot: rootId },
          action,
          thread.error,
        )}
      />
    </aside>
  )
}
