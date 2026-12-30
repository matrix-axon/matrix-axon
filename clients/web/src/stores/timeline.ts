import type { OutboxEntry, OutboxTicket, SendOutbox } from './send-outbox'
import { customReactionMxc, reactionShortcode } from '../custom-reactions'
import {
  computed,
  signal,
  type ReadonlySignal,
  type Signal,
} from '@preact/signals'
import { recoveryRead, type Recovery } from '../api/recovery'
import {
  apiErrorMessage,
  inBackground,
  isMissingRoute,
  type ApiClient,
} from '../api/client'
import { sendTrustFailure, type SendTrustFailure } from '../api/send-trust'
import type { components } from '../api/schema'
import { markdownToHtmlIfFormatted } from '../markdown/markdown'
import { randomId } from '../random-id'
import {
  uploadFailureMessage,
  uploadKind,
  type MediaService,
  type UploadKind,
  type UploadResult,
} from '../media/media-service'
import {
  probeAudio,
  probeVideo,
  type MediaProbe,
  type SendMediaInfo,
} from '../media/media-probe'
import { uploadedName } from '../media/filename'
import { needsClientThumbnail, probeImage } from '../media/image-probe'
import { isPdf, probePdf } from '../media/pdf-probe'
import type { MediaSendSupport } from './capabilities'
import { perfMark } from '../perf'
import type { PreviewInput } from '../incoming-share/contract'
import {
  isPreviewRejection,
  wirePreview,
  type OutgoingLinkPreview,
} from '../link-preview-send'
import { wireEditPreviews, type EditLinkPreview } from '../edit-link-previews'
import { isPollEnd, isPollResponse, pollIdOf, type PollDto } from '../polls'
import type { PollRef, PollsStore } from './polls'

export type SendProgress = (
  state: 'dispatching' | 'sent' | 'failed' | 'unknown',
  eventId?: string,
) => Promise<void>

export type EventDto = components['schemas']['EventDto']
type PortalHistory = components['schemas']['PortalHistoryDto']

type TimelinePage = {
  events: EventDto[]
  next: string | null
  portal: PortalHistory | null
}

function portalSegment(portal: PortalHistory, timestamp: number): number {
  if (timestamp < portal.created_ts) return 1
  return timestamp > portal.bridge_ts ? 2 : 0
}

function comparePortalDates(portal: PortalHistory, a: number, b: number) {
  return portalSegment(portal, a) - portalSegment(portal, b) || a - b
}

export function samePortal(a: PortalHistory | null, b: PortalHistory | null) {
  return a?.created_ts === b?.created_ts && a?.bridge_ts === b?.bridge_ts
}

type SentEvent = {
  eventId: string
  roomKeyWithheld: EventDto['room_key_withheld']
}

export type StickerSend = Pick<
  components['schemas']['SendStickerRequest'],
  'body' | 'url' | 'info'
>

type ReactionTrustFailure = {
  eventId: string
  key: string
  failure: SendTrustFailure
  retry: () => Promise<boolean>
}

type ReactionFlight = {
  sent: Promise<{ ok: true } | { ok: false; trustFailure?: SendTrustFailure }>
  views: Map<Signal<ReactionTrustFailure | null>, Promise<boolean>>
}

// A thread root can be reacted to from both the room and thread timelines.
// Share only active sends, partitioned by the API client and reaction target.
const reactionFlights = new WeakMap<ApiClient, Map<string, ReactionFlight>>()

/**
 * `unknown`: the send was not answered, or not in a way that says whether the
 * message was sent (issue #1379). The homeserver may still finish it, so the
 * echo waits `UNKNOWN_SEND_GRACE_MS` for its event before it reads as failed.
 */
export type LocalEchoStatus = 'pending' | 'unknown' | 'failed'

/**
 * How long an echo with an unknown outcome waits for its event. In the
 * incident behind issue #1379 the homeserver finished every send within 30 s
 * of Axon's `504`; this doubles that.
 */
export const UNKNOWN_SEND_GRACE_MS = 60_000

/**
 * How much earlier than the send, by this device's clock, its event may be
 * stamped by the homeserver's. An older one is another message.
 */
const SEND_CLOCK_SKEW_MS = 5 * 60_000

/** When a send began, which bounds the events that can be its own. */
interface SendStart {
  /**
   * The greatest `arrival_order` this store had seen (`newestArrival`). The
   * send's event arrives after that. A store opened in history, or cut off for
   * a while, has not seen the newest, which is why `at` is needed too.
   */
  arrival: number
  /** This device's clock. */
  at: number
}

/**
 * What one media send decided, kept on its echo so every retry of it sends
 * the same thing (ADR 0142 § 4).
 *
 * The server joins a retry to the first send by its `txn_id`, and answers a
 * retry whose caption, relation, `info` or thumbnail differ with a `409`. So
 * a retry reuses the id and the probe, and once a request has gone out,
 * sends exactly the `info` and thumbnail that one did. The echo's `kind`
 * travels with it for the same reason.
 */
export interface MediaSendPlan {
  /** One per send the user sees, kept across its retries. */
  txnId: string
  /**
   * The probe for `info` and a thumbnail (ADR 0142 § 7, [`sendProbe`]),
   * started when the upload first started; absent when none applies or none
   * has started.
   */
  probe?: Promise<MediaProbe | null>
  /** What the last `send-media` request carried, once one went out. */
  sent?: { info: SendMediaInfo | null; thumbnail: boolean }
}

/**
 * The send-time probe for `file` (ADR 0142 § 3 and § 7): whatever the server
 * cannot work out for itself, read in the browser. A video's dimensions,
 * duration and poster; an audio file's duration; the dimensions and a
 * thumbnail of an image the server cannot decode (HEIC, AVIF); a PDF's first
 * page. `null` for anything else, which the server covers or nobody can.
 */
export function sendProbe(
  file: File,
  kind: UploadKind,
): Promise<MediaProbe | null> | null {
  switch (kind) {
    case 'video':
      return probeVideo(file)
    case 'audio':
      return probeAudio(file)
    case 'image':
      return needsClientThumbnail(file) ? probeImage(file) : null
    case 'file':
      return isPdf(file) ? probePdf(file) : null
  }
}

type SendOptions = {
  outboxTicket?: OutboxTicket
  requireReceipt?: boolean
  /** Wire previews with upload ids already staged: share recovery's path. */
  urlPreviews?: PreviewInput[]
  /**
   * The composer's previews (ADR 0132 § 6–7), as `planLinkPreviews` decided
   * them; `[]` is the "no previews" marker. Thumbnails travel as bytes and
   * are uploaded afresh on every attempt, so a Retry never sends an upload
   * that was consumed or has expired. Not used with `urlPreviews`.
   */
  linkPreviews?: readonly OutgoingLinkPreview[]
  progress?: SendProgress
  onTrustFailure?: (failure: SendTrustFailure) => void
  replyTo?: string
  threadRoot?: string
  /** The local account's Matrix user id, for the local echo's sender. */
  senderId?: string
  /** Already-rendered Matrix HTML from the composer context. */
  formattedBody?: string | null
  /**
   * Set by `retrySend` when an earlier attempt may have landed: when the first
   * such attempt began, since its event settles this one too.
   */
  mayHaveSent?: SendStart
}

/**
 * Client-only extension of EventDto for a send this client made but the
 * server hasn't (yet, or ever) confirmed — modeled explicitly rather than
 * widened onto the generated schema, same pattern as `sync_state` in
 * `stores/accounts.ts`. Server-confirmed events never carry this field.
 */
export type TimelineEvent = EventDto & {
  /**
   * An end of a poll that arrived live, before a read said whether it closed
   * the poll and which thread it is in (ADR 0155). Not shown until then, nor
   * counted as read.
   */
  pollPending?: true
  localEcho?: {
    status: LocalEchoStatus
    outboxTicket?: OutboxTicket
    restoredFromOutbox?: true
    missingFile?: { filename: string; caption?: string }
    checkReceipt?: true
    outboxError?: string
    body: string
    options: SendOptions
    began: SendStart
    /**
     * The event the server's answer named. It alone confirms this echo, which
     * is still here only because that event could not be fetched yet.
     */
    eventId?: string
    /**
     * Present on a media send (ADR 0065). The `File` is retained so a failed
     * upload can be retried with the same bytes — losing the user's chosen
     * file to a network blip is the attachment-shaped version of losing their
     * typed text. `previewUrl` is an object url (images only) that **must** be
     * revoked when the echo leaves the slice; `dropEchoes` is the one place
     * that happens.
     */
    media?: {
      file: File
      kind: UploadKind
      previewUrl: string | null
      plan: MediaSendPlan
    }
    sticker?: StickerSend
    /**
     * Display-only position within a multi-image send (ADR 0081). `retrySend`
     * drops it: a lone retry claiming "2 of 5" would be a lie about a batch
     * that no longer exists.
     */
    batch?: { index: number; total: number }
    /**
     * The server rejected this send for its previews (ADR 0132 § 6), so
     * Retry sends the text with `[]`: the same previews would be rejected
     * again, and leaving the field out would hand the links to recipients'
     * clients.
     */
    previewsRejected?: true
    /** The upload stopped moving (ADR 0150 § 4), so the echo can say so. */
    uploadStalled?: true
    /**
     * This attempt, or one it retries, ended without saying whether the
     * message was sent. Its event may still arrive, however late, so it
     * confirms this echo whatever `status` has become.
     */
    mayHaveSent?: true
    /** Why the outcome is unknown, shown once the echo reads as failed. */
    unknownReason?: string
    /**
     * The event that matched this echo while the slice was parked in history,
     * where it cannot be shown. If the send's own answer is then lost, this is
     * what says the message was sent.
     */
    arrived?: EventDto
    trustFailure?: SendTrustFailure
  }
}

/**
 * A pending send whose echo gave way to an event of the same content, before
 * the send's own answer said which event is its own.
 */
interface EventGuess {
  /** The echo as it was, to put back if the event was another send's. */
  echo: TimelineEvent
  event: EventDto
}

/** This event's thread root, or `null` — mirrors `threadRootId` locally to
 *  keep the timeline module below the threads module in the import graph. */
function liveThreadRoot(event: EventDto): string | null {
  if (isPollEnd(event)) return event.poll?.thread_root ?? null
  const relates = event.relates_to as {
    rel_type?: unknown
    event_id?: unknown
  } | null
  return relates?.rel_type === 'm.thread' &&
    typeof relates.event_id === 'string'
    ? relates.event_id
    : null
}

/** Whether the homeserver stamped `event` too long before the send to be it. */
function predatesSend(event: EventDto, began: SendStart): boolean {
  return event.origin_ts < began.at - SEND_CLOCK_SKEW_MS
}

/** `list` with `event` at `index`, or at the end for `-1`. */
function insertAt(
  list: readonly TimelineEvent[],
  index: number,
  event: TimelineEvent,
): TimelineEvent[] {
  const at = index === -1 ? list.length : index
  return [...list.slice(0, at), event, ...list.slice(at)]
}

/**
 * Whether `confirmed` can be the event of the send behind `unsent`: one that is
 * pending or may have been sent, of the same content and relations, and from
 * after the send began. A body is not unique: a file sent twice has the same
 * one, and its upload can outlast a reconnect, whose head still holds the first.
 *
 * A pending send takes a `live` event whatever its timestamp, so that a device
 * clock that runs fast does not move the message to the tail. Its answer
 * corrects a wrong match (`EventGuess`).
 */
function confirmsLocalEcho(
  unsent: TimelineEvent,
  confirmed: EventDto,
  live: boolean,
): boolean {
  const echo = unsent.localEcho
  return (
    echo !== undefined &&
    (echo.status === 'pending' || echo.mayHaveSent === true) &&
    // Not `>`: an event with no arrival order still confirms.
    !(confirmed.arrival_order <= echo.began.arrival) &&
    ((live && echo.status === 'pending') ||
      !predatesSend(confirmed, echo.began)) &&
    unsent.sender === confirmed.sender &&
    unsent.type === confirmed.type &&
    echo.body === (confirmed.body ?? '') &&
    // Axon sends exactly the relations it was asked for.
    liveThreadRoot(unsent) === liveThreadRoot(confirmed) &&
    inReplyToId(unsent) === inReplyToId(confirmed) &&
    sameContent(unsent, confirmed)
  )
}

/**
 * Whether `confirmed` holds what `unsent` does beyond its body: the message
 * type, a sticker's URL, and a file's name and size. A type or size that the
 * event leaves out rules nothing out.
 */
function sameContent(unsent: TimelineEvent, confirmed: EventDto): boolean {
  type Content = {
    msgtype?: unknown
    filename?: unknown
    url?: unknown
    info?: { size?: unknown } | null
  } | null
  const own = unsent.content as Content
  const theirs = confirmed.content as Content
  const { sticker, media } = unsent.localEcho ?? {}
  if (sticker !== undefined) return theirs?.url === sticker.url
  return (
    (theirs?.msgtype ?? own?.msgtype) === own?.msgtype &&
    (media === undefined ||
      // With no caption the filename is the body (MSC2530).
      ((theirs?.filename ?? confirmed.body) === uploadedName(media.file) &&
        (theirs?.info?.size ?? media.file.size) === media.file.size))
  )
}

/** Page size for both the initial page and each scroll-back page. */
const PAGE_LIMIT = 50

/**
 * How many live events the replay log keeps (see `liveLog`). One page, because
 * a page is the unit a head re-read fetches: a load that raced more live events
 * than this has a page too stale to trust anyway, and re-reading the head is
 * the cheaper and more honest recovery than replaying a run with a hole in it.
 */
const LIVE_LOG_LIMIT = PAGE_LIMIT

/** How many live poll ends a thread keeps while it asks where they belong. */
const HELD_POLL_ENDS = 50

/**
 * How many events a scroll-back keeps loaded before it starts dropping the
 * newest end. The timeline is not DOM-windowed — a row mounts per event and
 * lives until the room closes (issue #26) — so an unbounded scroll-back grows
 * the DOM, the memory, and above all the teardown cost that ADR 0071 measured
 * on the phone "back to room list" transition. Twelve pages is well past a
 * screenful on any device, so the cap is invisible in normal reading.
 */
const RETAINED_EVENT_LIMIT = PAGE_LIMIT * 12
/**
 * The hard ceiling for a slice that an explicit "Load older" grew past
 * `RETAINED_EVENT_LIMIT` rather than trim rows on screen (`refusal: 'grow'`).
 * Only a room whose loaded history fits in a couple of screens gets here,
 * which means mostly hidden rows that mount nothing. Past it, the trim
 * applies again, so the warm-store arithmetic still has a bound.
 */
const GROWN_EVENT_LIMIT = RETAINED_EVENT_LIMIT * 2

/**
 * What a head load did. Callers that gate on "the slice reflects the live head"
 * need all four apart: a decline and a success leave identical state behind, and
 * `superseded` means *this* call lost a generation race — the store may well be
 * holding a perfectly good head that a sibling load applied, so it is not a
 * failure and must not be read as one (PR review on #136).
 */
export type HeadLoadOutcome = 'applied' | 'declined' | 'failed' | 'superseded'

export interface TimelineStore {
  /** The thread a thread-scoped store sends into, else `undefined`. */
  readonly threadRoot: string | undefined
  /** Resume a native file-backed upload through the ordinary send boundary. */
  sendStagedMedia(
    uploadId: string,
    caption: string,
    options?: SendOptions,
  ): Promise<boolean>
  /** Loaded events, oldest first (display order). */
  events: ReadonlySignal<TimelineEvent[]>
  /** True until the first page settles. */
  loading: ReadonlySignal<boolean>
  /** True while an older page is being fetched. */
  loadingOlder: ReadonlySignal<boolean>
  /** True while a newer page is being fetched (after a jump). */
  loadingNewer: ReadonlySignal<boolean>
  /** True when the room start has been reached (no older page). */
  atStart: ReadonlySignal<boolean>
  /**
   * True when the slice ends at the room's live tail. `jumpTo` clears it —
   * the loaded page ends somewhere in history — and `loadNewer` catching up
   * (or a head re-read) restores it. While false, live frames do not append
   * (splicing "now" directly after "then" would fake contiguity) and the view
   * offers "Load newer messages" instead.
   */
  atEnd: ReadonlySignal<boolean>
  /**
   * How much of each media echo's original has been uploaded, as a whole
   * percentage keyed by the echo's `local:` id (ADR 0150 § 5). An entry exists
   * only while that upload runs.
   *
   * Beside `events` rather than in it: a new slice for every percent would
   * render every row again.
   */
  uploadProgress: ReadonlySignal<ReadonlyMap<string, number>>
  error: Signal<string | null>
  /**
   * Resolved reply-context events (ADR 0033 display), keyed by event id.
   * Populated for every `m.in_reply_to` target after each page load — from
   * the loaded slice when possible, otherwise fetched by id.
   */
  replyTargets: ReadonlySignal<ReadonlyMap<string, EventDto>>

  /**
   * Load the newest page, replacing any loaded slice. Resolves to whether a head
   * page was applied, and if not, why — see [`HeadLoadOutcome`]. A caller must
   * not infer any of this from `error`, which is store-wide, nor read
   * `'superseded'` as a failure: it means a sibling load won the race, and that
   * load may well have applied a head of its own.
   */
  loadLatest(recovery?: Recovery): Promise<HeadLoadOutcome>
  /** Prepend the next older page (infinite scroll-back). */
  /**
   * Resolves to whether the page *landed* — the cursor moved on. `false` means
   * nothing was fetched at all: no cursor left, a sibling load already in
   * flight, a failed request, or a page dropped as stale. That is the caller's
   * signal to stop paging.
   *
   * A page that lands but contributes nothing the view renders still returns
   * `true`. Runs of state events, redactions, or thread replies are ordinary
   * history, and treating them as failure is what strands an automatic
   * scroll-back on the message before them.
   *
   * `mayTrim` vets a page that would push the slice past its retained
   * bound. The trim drops the *newest* rows, and `mayTrim` is handed exactly
   * those rows; returning `false` refuses the page. An automatic chain passes
   * it so that a trim never takes rows the reader can see. Without it, a
   * chain crossing a long run of hidden state events (a bridge renaming a
   * room hundreds of times) trimmed away every message the reader had open,
   * leaving an empty room behind a "Load older" button. A refusal returns
   * `false`, the same signal as any other "stop paging".
   *
   * With `refusal: 'grow'`, a refused page is prepended anyway and the
   * slice keeps its newest rows, up to `GROWN_EVENT_LIMIT`. That is for an
   * explicit request: refusing it would leave the button doing nothing, and
   * trimming would empty the screen until the forward walk restored it.
   */
  loadOlder(options?: {
    mayTrim?: (dropped: readonly TimelineEvent[]) => boolean
    refusal?: 'skip' | 'grow'
  }): Promise<boolean>
  /**
   * Append the next newer run after a jump (forward scroll toward the
   * present). Portal history uses the last loaded event ID as its anchor.
   * Other rooms use overlapping timestamp probes, which older servers support.
   */
  loadNewer(): Promise<void>
  /**
   * Date jump (`at_ts`): replace the slice with the page at or before the
   * timestamp. Scroll-back continues from there; `loadNewer` walks forward.
   * Resolves to whether *this* jump's page was applied, as `loadLatest` does:
   * a caller asking "did the page contain X?" must not read a superseded or
   * failed jump's slice as the answer.
   */
  jumpTo(atTs: number, recovery?: Recovery): Promise<HeadLoadOutcome>
  /**
   * Calendar-day jump: find the page closest to the start of the selected day,
   * starting from that day's end and walking older pages only as far as needed.
   */
  jumpToDate(
    startTs: number,
    endTs: number,
    anchor?: (event: EventDto) => boolean,
  ): Promise<void>

  // ---- mutations (ADR 0046, M-W7). Each returns success; failures land in
  // `error`. Sends render a local echo synchronously, then reconcile it —
  // re-fetching the confirmed event and patching it in place on success, or
  // marking the echo `failed` (retryable/discardable) on error — the same
  // "refetch and patch in place" shape edit/redact/react already use. A send
  // whose outcome is unknown says so on its echo, not in `error`: its event
  // may still arrive and settle it (issue #1379).

  /** Send a message; `replyTo`/`threadRoot` set the ADR 0032 relations. */
  send(body: string, options?: SendOptions): Promise<boolean>
  /**
   * Stage a file's bytes and send them into the room (ADR 0065): upload, then
   * `send-media` claiming the staged id. The composer's text, if any, is the
   * `caption`; without one the server uses the filename as the event body.
   * Relations compose exactly as they do for a text send.
   */
  /** Send several files as one gesture, sequentially (ADR 0081). */
  sendMediaBatch(
    files: readonly File[],
    options?: {
      caption?: string
      formattedBody?: string | null
      replyTo?: string
      threadRoot?: string
      senderId?: string
    },
  ): Promise<boolean>
  sendMedia(
    file: File,
    options?: {
      caption?: string
      formattedBody?: string | null
      replyTo?: string
      threadRoot?: string
      senderId?: string
    },
  ): Promise<boolean>
  /**
   * Retry a failed local echo, or one whose outcome is unknown, using its
   * retained body/options (and file). Only a media retry carries a transaction
   * id, so any other can post a second copy if the first was sent (#1223).
   */
  retrySend(localId: string): Promise<boolean>
  retryAttachment(localId: string, file: File): Promise<boolean>
  /** Observe grant changes for the lifetime of the view or room cache. */
  watchOutboxGrant(): () => void
  refreshOutbox(): Promise<void>
  /** Discard an echo that `retrySend` accepts, without retrying. */
  discardSend(localId: string): void
  /**
   * Replace an event's text (`m.replace`). `linkPreviews` sets the edit's
   * previews (ADR 0132 § 8), new cards' thumbnails uploaded for this attempt;
   * absent, the server carries the message's previews forward. When the
   * server refuses them, `onPreviewFailure` hears why: `rejected` for § 6's
   * table, or `changed` for `409 previews_changed`, with the message as it
   * now stands when it could be read.
   */
  edit(
    eventId: string,
    body: string,
    options?: {
      formattedBody?: string | null
      onTrustFailure?: (failure: SendTrustFailure) => void
      linkPreviews?: readonly EditLinkPreview[]
      onPreviewFailure?: (
        kind: 'rejected' | 'changed',
        event?: EventDto,
      ) => void
    },
  ): Promise<boolean>
  /** The last reaction refused by the account's device trust policy. */
  reactionTrustFailure: Signal<ReactionTrustFailure | null>
  /** Redact an event. */
  redact(eventId: string): Promise<boolean>
  /** Send an existing pack image as a standalone sticker. */
  sendSticker(sticker: StickerSend, options?: SendOptions): Promise<boolean>
  /**
   * Toggle my reaction `key` on an event: reacts, or redacts my existing
   * reaction event (`my_event_ids`) when already reacted.
   */
  toggleReaction(
    event: EventDto,
    key: string,
    shortcode?: string,
  ): Promise<boolean>

  /**
   * Merge a live event pushed over `/v1/ws` into the loaded slice (M-W6): an
   * unseen event is appended (live frames arrive newest-last); a known id — a
   * reconnect refetch, a live edit/redact, or this client's own send echoing
   * back — replaces in place. A local echo the event confirms, pending or
   * possibly sent, is dropped so a send never shows twice. Events for another
   * room/account (or thread, when this is a thread timeline) are ignored.
   */
  ingestLive(event: EventDto): void

  /** Whether a row, a quote or a held end here shows this poll (ADR 0155). */
  holdsPoll(pollId: string): boolean
  /** Put a fresh read of a poll on its rows. `null`: the poll is gone. */
  applyPoll(pollId: string, poll: PollDto | null): void

  /**
   * Rows `ingestLive` appended since the last call, then reset to zero. The
   * room-open readout drains it on entry, and the warm-store cache drains it
   * after each frame it routes to a room a page is showing, so a warm open
   * reports how many messages the live feed delivered while the room was
   * closed. Diagnostic only.
   */
  takeLiveAppended(): number

  /**
   * Abandon a slice parked in history, keeping local echoes, so the next head
   * load lands on the newest page (ADR 0085 phase 1).
   *
   * Re-entering a room must never show stale history with nothing since, and
   * `refreshHead` deliberately refuses to move a parked slice (WCR-05) — so a
   * warm store that is parked is normally discarded outright. It cannot be
   * discarded when it holds an unsent send, and *that* is what this is for:
   * the parked history and its cursor chain go, the echoes stay, and the head
   * fetch that follows fills the slice.
   *
   * The result is cursor-*unknown*, not cursor-exhausted: `atStart` reports
   * false until a settled load says otherwise, or scroll-back would be
   * silently disabled.
   */
  resumeAtHead(): void

  /**
   * Release what this slice holds outside the garbage collector's reach — the
   * object urls behind media echo previews (ADR 0065) — by dropping every
   * local echo. A store that outlives its mount (`createTimelineStoreCache`,
   * ADR 0085 phase 1) is dropped rather than unmounted, and an echo dropped
   * without this leaks its preview.
   *
   * This *destroys unsent work*, so the only callers are ones where the work
   * is already gone: signing out. Eviction deliberately refuses to touch a
   * store holding echoes.
   */
  dispose(): void
}

/** The `m.in_reply_to` target id, if this event is a reply. */
export function inReplyToId(event: EventDto): string | null {
  const relates = event.relates_to as {
    rel_type?: unknown
    is_falling_back?: unknown
    'm.in_reply_to'?: { event_id?: unknown }
  } | null
  const reply = relates?.['m.in_reply_to']
  if (relates?.rel_type === 'm.thread' && relates.is_falling_back === true) {
    return null
  }
  const id = reply?.event_id
  return typeof id === 'string' ? id : null
}

/**
 * The top-level Matrix relation target, if this raw live event is a relation
 * that the collapsed timeline folds into another row.
 */
function collapsedRelationTargetId(event: EventDto): string | null {
  const relates = event.relates_to as {
    rel_type?: unknown
    event_id?: unknown
  } | null
  if (
    (relates?.rel_type === 'm.annotation' && event.type === 'm.reaction') ||
    relates?.rel_type === 'm.replace'
  ) {
    return typeof relates.event_id === 'string' ? relates.event_id : null
  }
  return null
}

/** A room event that should create a room-level unread indicator. */
export function isRoomUnreadEvent(event: EventDto): boolean {
  const relates = event.relates_to as { rel_type?: unknown } | null
  return (
    event.type === 'm.room.message' &&
    event.state_key == null &&
    !event.redacted &&
    relates?.rel_type !== 'm.replace' &&
    typeof event.body === 'string' &&
    event.body.trim() !== ''
  )
}

/** The event id a raw redaction event redacts, when the live payload exposes it. */
export function redactsEventId(event: EventDto): string | null {
  if (event.type !== 'm.room.redaction') {
    return null
  }
  const content = event.content as { redacts?: unknown } | null
  return typeof content?.redacts === 'string' ? content.redacts : null
}

/**
 * One room's timeline (ADR 0046, M-W5 read + M-W7 write) over the
 * cursor-paginated read API (ADRs 0019/0020): the server pages newest-first;
 * the store keeps events in ascending display order and prepends older
 * pages. Edits and reactions arrive already collapsed onto their target rows
 * (ADR 0033) — no client-side aggregation happens here.
 *
 * With `threadRoot` set, the store reads the thread-scoped timeline
 * (`…/threads/{root}/timeline`) and its sends target the thread (M-W7).
 */
/**
 * What a head fold did to a populated slice, for the room-open readout.
 * `added` counts head rows the slice did not hold, so a warm open's gap-fill
 * says how much the live feed missed. `replaced` means the head shared nothing
 * with the slice, so the gap was wider than a page.
 */
interface FoldReport {
  added: number | null
  replaced: boolean
}

export function createTimelineStore(
  api: ApiClient,
  media: MediaService,
  accountId: string,
  roomId: string,
  threadRoot?: string,
  /**
   * What the server's media sends support (ADR 0142 § 1). Without it, media
   * sends as ADR 0059's `image` and `file` kinds, with no `info` or poster.
   */
  support?: MediaSendSupport,
  outbox?: SendOutbox,
  /** Reads polls again as they change; without it, rows keep what they had. */
  polls?: PollsStore,
): TimelineStore {
  const events = signal<TimelineEvent[]>([])
  const loading = signal(true)
  const loadingOlder = signal(false)
  const loadingNewer = signal(false)
  const nextCursor = signal<string | null>(null)
  const reachedStart = signal(false)
  const reachedEnd = signal(true)
  const uploadProgress = signal<ReadonlyMap<string, number>>(new Map())
  const error = signal<string | null>(null)
  let portalHistory: PortalHistory | null = null
  const reactionTrustFailure = signal<ReactionTrustFailure | null>(null)
  let reactionAttempt = 0
  const replyTargets = signal<ReadonlyMap<string, EventDto>>(new Map())
  /** Reply-target ids already resolved or in flight (misses included). */
  const requestedTargets = new Set<string>()
  /**
   * Bumped by every slice replacement (`loadLatest`/`jumpTo`). A paged or
   * replacing request captures the value when it starts and discards its
   * result if it changed — otherwise a `loadOlder` in flight when a reconnect
   * gap-fill replaces the slice would prepend a page fetched against the old
   * cursor onto the new slice, leaving a silent gap and a stale cursor; and
   * of two racing replacements the *older* response could win (WCR-03).
   */
  // Zero means no jump or head has landed yet. A live frame can populate
  // this first slice before its first GET, so even that merge must be newer
  // than parkedGeneration to clear the loading placeholder.
  let sliceGeneration = 1
  /**
   * The generation of the newest replacement that moves the slice somewhere
   * other than the head — a jump, a date jump, or `resumeAtHead`. A head load
   * issued before one of these must not paint: the reader asked to be elsewhere.
   */
  let parkedGeneration = 0
  let pendingJump: Promise<HeadLoadOutcome> | undefined

  async function trackJump(jump: Promise<HeadLoadOutcome>) {
    pendingJump = jump
    try {
      return await jump
    } finally {
      if (pendingJump === jump) pendingJump = undefined
    }
  }

  /**
   * The issuing generation of the newest head page applied. Head loads ask for
   * the same thing, so whichever lands first may paint — but not one issued
   * before a head that already has, whose rows would be older.
   */
  let headGeneration = 0
  // An overlapping warm refresh keeps the same slice and pagination cursor.
  // A pre-suspension head arriving after recovery could therefore fold the
  // old tail *after* the missed events. Fence those reads independently.
  let recoveryGeneration = 0
  /**
   * Live events as they arrived, newest last, each with its arrival sequence.
   *
   * A load issues its page, and the bus keeps delivering while that page is in
   * flight. Those frames are applied as they come — nothing withholds them —
   * but a load that then *replaces* the slice writes a page issued before they
   * existed, which cannot carry them, and they are gone. That was a message
   * lost outright, not delayed, for anyone who opened a room while someone was
   * typing (#465).
   *
   * So every replacing load notes where the log stood when it issued, and
   * after it replaces, replays everything that arrived since through
   * `applyLive` — the same rules as the first time. A jump leaves `atEnd` false
   * and the replay drops new events exactly as a live frame would be; an id the
   * page already carries replaces in place rather than duplicating; an echo a
   * frame confirms is still reconciled.
   *
   * Replay rather than holding frames back, deliberately. An earlier version
   * buffered them until every load in flight settled, and a load can fail to
   * settle — a sibling stalled on a slow link is a documented case (see the
   * "later sibling stalls" tests). Holding on that withheld every live message
   * for as long as the stall lasted, with the timeline looking fully loaded
   * (review on #465). Applied immediately and replayed after, a frame is never
   * invisible and nothing waits on a load that may not come back.
   */
  const liveLog: { seq: number; event: EventDto }[] = []
  // A send response can arrive before a live frame, or while the reader is
  // in history. Keep one page's worth of recent reports so a later page or
  // refetch can preserve the badge even if the server read omits the report.
  const recentKeyReports = new Map<
    string,
    NonNullable<EventDto['room_key_withheld']>
  >()
  /** The arrival sequence of the newest live event logged. */
  let liveSeq = 0
  /** Rows `ingestLive` appended since `takeLiveAppended` last drained it. */
  let liveAppended = 0
  /**
   * The arrival sequence of each live-applied row still in the slice, by event
   * id. The log answers "what arrived since this load issued" for a replay; a
   * merge needs the same answer about rows that are *already there*, and needs
   * it exactly — past `LIVE_LOG_LIMIT` the log has forgotten the oldest of
   * them, but they are still rows. Pruned to the slice after every load, so it
   * is bounded by the slice rather than by the room's traffic.
   */
  const liveArrivals = new Map<string, number>()
  /**
   * The greatest `arrival_order` seen in any page or live frame, whether or not
   * the slice holds it, so that a send knows what came before it even from a
   * slice parked in history. Never lowered: the server's sequence only grows.
   */
  let newestArrival = -1
  /**
   * Events known to belong to one send: the server's answer named them, or they
   * settled its echo. A page or a replay can bring one again, and it must not
   * settle another send of the same text, which may never have gone out. One id
   * per send, so it stays small.
   */
  const claimedEvents = new Set<string>()
  /**
   * Pending sends whose echo an event of the same content replaced, by the
   * echo's id. The event counts as claimed until the send's answer confirms the
   * guess or `retractGuess` undoes it, so an entry lasts as long as its request.
   */
  const guesses = new Map<string, EventGuess>()
  const collapsedRelationTargets = new Map<string, string>()
  /**
   * In a thread store, live ends of polls that may be in another thread or in
   * none: the event names only its poll. `applyPoll` places those that closed
   * a poll of this thread.
   */
  const heldPollEnds = new Map<string, EventDto>()

  /**
   * Re-apply every live event that arrived after a load issued at `issuedAt`,
   * once that load has replaced the slice.
   *
   * If the log has already trimmed events from that window, a replay would look
   * contiguous without being so — so re-read the head instead and let it merge.
   */
  function replayLiveSince(issuedAt: number): void {
    if (liveSeq === issuedAt) {
      return
    }
    const oldest = liveLog[0]?.seq
    if (oldest === undefined || oldest > issuedAt + 1) {
      inBackground(refreshHead())
      return
    }
    for (const entry of liveLog) {
      if (entry.seq > issuedAt) {
        applyLive(entry.event)
      }
    }
    pruneLiveArrivals()
  }

  /** Forget arrivals for rows no longer in the slice. */
  function pruneLiveArrivals(): void {
    if (liveArrivals.size === 0) {
      return
    }
    const present = new Set(events.value.map((e) => e.event_id))
    for (const eventId of liveArrivals.keys()) {
      if (!present.has(eventId)) {
        liveArrivals.delete(eventId)
      }
    }
  }

  /**
   * Retire a media echo's local preview (ADR 0065). An echo that leaves the
   * slice — discarded, retried, or replaced by the confirmed event — takes its
   * object url with it; nothing points at the local blob afterwards, and an
   * echo dropped without this leaks it.
   */
  function revokePreview(event: TimelineEvent): void {
    const previewUrl = event.localEcho?.media?.previewUrl
    if (previewUrl !== undefined && previewUrl !== null) {
      URL.revokeObjectURL(previewUrl)
    }
  }

  /**
   * The echo `confirmed` settles, or `-1`: the one rule for a `live` frame, a
   * page and a replay. An echo that knows its event takes only that one. Of
   * several that match, a pending one goes first: when the user sends the same
   * text again after an unknown outcome, the new send's event must not settle
   * the old echo, which would hide a message that was never sent.
   */
  function confirmedEchoIndex(
    list: readonly TimelineEvent[],
    confirmed: EventDto,
    live = false,
  ): number {
    const own = list.findIndex(({ localEcho }) => {
      if (localEcho?.eventId !== undefined)
        return localEcho.eventId === confirmed.event_id
      return (
        (localEcho?.outboxTicket === undefined ||
          localEcho.status === 'pending') &&
        localEcho?.arrived?.event_id === confirmed.event_id
      )
    })
    if (
      own !== -1 ||
      claimedEvents.has(confirmed.event_id) ||
      guessOf(confirmed.event_id) !== undefined
    )
      return own
    const matches = (e: TimelineEvent) =>
      e.localEcho?.eventId === undefined &&
      (e.localEcho?.outboxTicket === undefined ||
        e.localEcho.status === 'pending') &&
      e.localEcho?.arrived === undefined &&
      confirmsLocalEcho(e, confirmed, live)
    const pending = list.findIndex(
      (e) => e.localEcho?.status === 'pending' && matches(e),
    )
    return pending !== -1 ? pending : list.findIndex(matches)
  }

  function guessOf(eventId: string): EventGuess | undefined {
    return [...guesses.values()].find(({ event }) => event.event_id === eventId)
  }

  /**
   * Record that `event` settles `echo`, which the caller takes out of the slice.
   * For a pending send whose answer is still to come, that is only a guess.
   */
  function claimEvent(echo: TimelineEvent, event: EventDto): void {
    if (
      echo.localEcho?.status === 'pending' &&
      echo.localEcho.eventId === undefined
    )
      guesses.set(echo.event_id, { echo, event })
    else {
      claimedEvents.add(event.event_id)
      retireOutbox(echo.localEcho?.outboxTicket)
    }
  }

  /** The guess for this send was right, or nothing will say otherwise. */
  function keepGuess(localId: string): void {
    const guess = guesses.get(localId)
    if (guess === undefined) return
    guesses.delete(localId)
    claimedEvents.add(guess.event.event_id)
  }

  /**
   * The event that replaced this echo was not its own. The echo comes back, and
   * the event goes to the send it does match, if any: usually an earlier one of
   * the same text, whose outcome was unknown (issue #1379).
   */
  function retractGuess(localId: string): void {
    const guess = guesses.get(localId)
    if (guess === undefined) return
    guesses.delete(localId)
    const { echo, event } = guess
    // Before the echo is back, or it would match again.
    const others = dropConfirmedEchoes(events.value, [event])
    const { localEcho } = echo
    const restored = {
      ...echo,
      localEcho: {
        ...localEcho,
        ...(localEcho?.media && {
          media: {
            ...localEcho.media,
            // The first one was revoked with the echo.
            previewUrl:
              localEcho.media.previewUrl &&
              URL.createObjectURL(localEcho.media.file),
          },
        }),
      },
    } as TimelineEvent
    const next = others.findIndex(
      (e) => e.localEcho !== undefined && e.origin_ts > echo.origin_ts,
    )
    events.value = insertAt(others, next, restored)
  }

  /** The server's answer named this send's event: check any guess against it. */
  function checkGuess(localId: string, eventId: string): void {
    const guess = guesses.get(localId)
    if (guess === undefined || guess.event.event_id === eventId) {
      keepGuess(localId)
      return
    }
    const holder = guessOf(eventId)
    if (holder !== undefined) {
      // Another pending send took it. Trade, and let that send's answer decide.
      holder.event = guess.event
      guesses.delete(localId)
    } else if (events.value.some((e) => e.event_id === eventId)) {
      // It settled the other send of this text, so both are in the room.
      keepGuess(localId)
    } else retractGuess(localId)
  }

  /** Remove events from a slice, revoking the preview of any echo among them —
   *  the one path by which an echo may leave `events`. */
  function dropEchoes(
    list: TimelineEvent[],
    doomed: (event: TimelineEvent, index: number) => boolean,
  ): TimelineEvent[] {
    return list.filter((event, index) => {
      if (!doomed(event, index)) {
        return true
      }
      revokePreview(event)
      return false
    })
  }

  /**
   * Bound a scrolled-back slice by dropping its newest end, and report whether
   * anything went. Only the newest end can go: `nextCursor` is opaque and
   * describes the page *below* the current oldest event, so trimming the head
   * would leave the cursor pointing past the events it dropped and the next
   * scroll-back would splice a silent gap into history (the WCR-03 hazard).
   *
   * Local echoes are never dropped — they are the user's unsent work, and the
   * cut stops short of the oldest one rather than taking it.
   */
  function trimRetainedTail(
    slice: TimelineEvent[],
    limit = RETAINED_EVENT_LIMIT,
  ): TimelineEvent[] {
    if (slice.length <= limit) {
      return slice
    }
    // The same history/echo split `loadNewer` and `refreshHead` use: echoes
    // are not history, they ride at the tail wherever the history ends.
    const history = slice.filter((event) => event.localEcho === undefined)
    if (history.length <= limit) {
      return slice
    }
    const echoes = slice.filter((event) => event.localEcho !== undefined)
    return [...history.slice(0, limit), ...echoes]
  }

  /**
   * The rows `trimRetainedTail` would drop if `incoming` older history rows
   * were prepended: the newest history past the bound, oldest first.
   */
  function trimmedBy(incoming: number): TimelineEvent[] {
    const history = events.value.filter((e) => e.localEcho === undefined)
    const excess = history.length + incoming - RETAINED_EVENT_LIMIT
    return excess > 0 ? history.slice(-excess) : []
  }

  /**
   * Every timeline page fetch — head, scroll-back, forward, and jump — goes
   * through here, which makes it the one place a slow link shows up as a
   * number rather than as a placeholder that will not go away. `kind`
   * separates them without a signature change: a head load is the one carrying
   * neither a cursor nor a timestamp, and it is the one that gates first paint.
   *
   * Marked at the exits rather than around an inner call, deliberately: an
   * extra `await` here is an extra microtask before every page resolves, and
   * the scroll-anchoring and auto-paging effects are tight enough to that
   * ordering that wrapping this function moved measured scroll positions and
   * broke nine tests. Instrumentation must not perturb what it measures.
   */
  async function fetchPage(
    query: {
      cursor?: string
      at_ts?: number
      after_event_id?: string
    },
    recovery?: Recovery,
  ): Promise<TimelinePage | null> {
    const issued = recoveryGeneration
    const pollMark = polls?.mark() ?? 0
    const kind =
      query.at_ts !== undefined
        ? 'jump'
        : query.cursor !== undefined || query.after_event_id !== undefined
          ? 'paged'
          : 'head'
    perfMark('timeline:fetch:start', {
      kind,
      roomId,
      thread: threadRoot !== undefined,
    })
    const cancelled = () =>
      recovery?.signal.aborted ||
      (kind === 'head' && issued !== recoveryGeneration)
    const settled = (page: TimelinePage | null): TimelinePage | null => {
      perfMark('timeline:fetch:end', {
        kind,
        roomId,
        thread: threadRoot !== undefined,
        ok: page !== null,
        events: page?.events.length ?? null,
      })
      return page
    }
    try {
      const pageQuery = { limit: PAGE_LIMIT, ...query }
      const { data, error: apiError } = await recoveryRead(
        recovery,
        threadRoot === undefined ? 'room' : 'thread',
        () =>
          threadRoot === undefined
            ? api.GET('/v1/accounts/{account_id}/rooms/{room_id}/timeline', {
                signal: recovery?.signal,
                params: {
                  path: { account_id: accountId, room_id: roomId },
                  query: { ...pageQuery, display_order: true },
                },
              })
            : api.GET(
                '/v1/accounts/{account_id}/rooms/{room_id}/threads/{root_id}/timeline',
                {
                  signal: recovery?.signal,
                  params: {
                    path: {
                      account_id: accountId,
                      room_id: roomId,
                      root_id: threadRoot,
                    },
                    query: pageQuery,
                  },
                },
              ),
      )
      if (cancelled()) return settled(null)
      if (apiError !== undefined) {
        error.value = apiErrorMessage(apiError)
        return settled(null)
      }
      error.value = null
      noteArrivals(data.data.events)
      noteFetchedPolls(data.data.events, pollMark)
      return settled({
        // Server order is newest-first; display order is oldest-first.
        events: data.data.events.map((event) => withKeyReport(event)).reverse(),
        next: data.data.next_cursor ?? null,
        portal: data.data.portal_history ?? null,
      })
    } catch (cause) {
      if (!cancelled())
        error.value = cause instanceof Error ? cause.message : String(cause)
      return settled(null)
    }
  }

  const pollRef = (eventId: string): PollRef => ({ accountId, roomId, eventId })

  function pollIds(list: readonly EventDto[]): Set<string> {
    return new Set(list.map(pollIdOf).filter((id) => id !== null))
  }

  /**
   * `fetched` was asked for at `mark`. A poll that changed since then may have
   * been counted before the change, and its rows would replace newer ones, so
   * it is read again. Any other can settle a vote that failed.
   */
  function noteFetchedPolls(fetched: readonly EventDto[], mark: number) {
    if (polls === undefined) return
    for (const event of fetched) {
      const id = pollIdOf(event)
      if (id === null) continue
      if (polls.changedSince(pollRef(id), mark)) polls.refresh(pollRef(id))
      else if (event.poll != null)
        polls.seen(pollRef(id), event.poll.my_answers)
    }
  }

  /**
   * Read every poll held here again, except those `page` brought. Changes to
   * them may have been missed while this client was not connected, and nothing
   * replays those.
   */
  function rereadHeldPolls(page: readonly EventDto[] = []) {
    if (polls === undefined) return
    const fresh = pollIds(page)
    const held = pollIds([
      ...events.peek(),
      ...heldPollEnds.values(),
      ...replyTargets.peek().values(),
    ])
    for (const id of held) {
      if (!fresh.has(id)) polls.refresh(pollRef(id))
    }
  }

  function holdsPoll(pollId: string): boolean {
    const shows = (event: EventDto) => pollIdOf(event) === pollId
    return (
      events.peek().some(shows) ||
      [...heldPollEnds.values()].some(shows) ||
      [...replyTargets.peek().values()].some(shows)
    )
  }

  function applyPoll(pollId: string, poll: PollDto | null): void {
    const shows = (event: EventDto) =>
      pollIdOf(event) === pollId && !event.redacted
    if (events.peek().some(shows)) {
      events.value = events
        .peek()
        .map((event) =>
          shows(event) ? { ...event, poll, pollPending: undefined } : event,
        )
    }
    const targets = [...replyTargets.peek()]
    if (targets.some(([, target]) => shows(target))) {
      replyTargets.value = new Map(
        targets.map(([id, target]) => [
          id,
          shows(target) ? { ...target, poll } : target,
        ]),
      )
    }
    for (const [id, end] of heldPollEnds) {
      if (pollIdOf(end) !== pollId) continue
      // One that closed nothing stays held: its sender may be given the power
      // to close the poll, or an earlier end may be deleted.
      if (poll !== null && poll.thread_root !== threadRoot)
        heldPollEnds.delete(id)
      else if (poll?.end_event_id === id) {
        heldPollEnds.delete(id)
        applyLive({ ...end, poll })
        // Placed now, so a page already in flight must not push it down.
        if (events.peek().some((event) => event.event_id === id))
          liveArrivals.set(id, liveSeq)
      }
    }
  }

  /**
   * A live event as a row. The frame never carries `poll`, so the row it
   * replaces lends its own until the read this asks for.
   */
  function liveRow(event: EventDto, previous?: TimelineEvent): TimelineEvent {
    const id = pollIdOf(event)
    if (id === null || event.redacted || event.poll != null) return event
    polls?.refresh(pollRef(id))
    if (previous?.type === event.type && previous.pollPending === undefined)
      return { ...event, poll: previous.poll }
    return isPollEnd(event) && polls !== undefined
      ? { ...event, pollPending: true }
      : event
  }

  function noteArrivals(seen: readonly EventDto[]): void {
    for (const { arrival_order } of seen) {
      if (arrival_order > newestArrival) newestArrival = arrival_order
    }
  }

  function withKeyReport(
    event: EventDto,
    previousReport?: EventDto['room_key_withheld'],
  ): EventDto {
    if (event.redacted || event.room_key_withheld != null) return event
    const report = previousReport ?? recentKeyReports.get(event.event_id)
    return report === undefined
      ? event
      : { ...event, room_key_withheld: report }
  }

  function resolveReplyTargets(slice: EventDto[]): void {
    const wanted = new Set<string>()
    for (const event of slice) {
      const target = inReplyToId(event)
      if (target !== null && !requestedTargets.has(target)) {
        wanted.add(target)
      }
    }
    if (wanted.size === 0) {
      return
    }
    // Resolve from the loaded slice first — the common case for replies to
    // nearby messages — then fetch the rest by id.
    const next = new Map(replyTargets.value)
    for (const event of events.value) {
      if (wanted.has(event.event_id)) {
        next.set(event.event_id, event)
        requestedTargets.add(event.event_id)
        wanted.delete(event.event_id)
      }
    }
    replyTargets.value = next
    for (const id of wanted) {
      requestedTargets.add(id)
      inBackground(
        api
          .GET('/v1/accounts/{account_id}/events/{event_id}', {
            params: { path: { account_id: accountId, event_id: id } },
          })
          .then(({ data }) => {
            if (data !== undefined) {
              replyTargets.value = new Map(replyTargets.value).set(
                id,
                data.data,
              )
            }
            // A miss (e.g. target outside stored history) renders as a stub;
            // `requestedTargets` prevents refetch loops either way.
          }),
      )
    }
  }

  /// Resolves to whether this call's page was actually applied — `false` when
  /// the fetch failed or a newer slice load superseded it. Callers that need to
  /// *know* the slice reflects what they asked for must read this rather than
  /// the store-wide `error` signal, which sends/edits/redactions and the
  /// re-decryption retry also write (PR review on #136).
  async function replaceSlice(
    query: {
      at_ts?: number
    },
    recovery?: Recovery,
  ): Promise<HeadLoadOutcome> {
    // `loading` swaps the whole timeline for a placeholder, which is right
    // for both callers — the first load has nothing to show and a jump is
    // *leaving* what is shown (the remount also re-anchors the view on the
    // new page's tail, the jump target). The reconnect gap-fill deliberately
    // does not come through here: raising `loading` there blanked the
    // timeline on every reconnect (see `refreshHead`).
    loading.value = true
    const generation = ++sliceGeneration
    const head = query.at_ts === undefined
    if (!head) {
      parkedGeneration = generation
    }
    const liveIssuedAt = liveSeq
    const issued = recoveryGeneration
    const page = await fetchPage(query, recovery)
    if (head && issued !== recoveryGeneration) return 'superseded'
    // A jump is owned by the newest replacement alone. A head load is also
    // owned past a *sibling head load*, since both ask for the same page:
    // waiting on the newest alone let a sibling stalled on a slow link hold
    // "Loading messages…" over a page that had already arrived.
    const owns = head
      ? parkedGeneration < generation && headGeneration < generation
      : generation === sliceGeneration
    if (page !== null && owns) {
      if (head && headGeneration > parkedGeneration) {
        // A sibling head painted first, and the reader may already be
        // scrolling it: fold this page in as a gap-fill would, not replace.
        const outcome = foldHead(page, generation, liveIssuedAt)
        loading.value = false
        return outcome
      }
      // A notification jump can land while an offline send is still pending.
      // Keep its preview and retry action unless the page confirms the send.
      portalHistory = page.portal
      events.value =
        events.value.length === 0
          ? page.events
          : [...page.events, ...unconfirmedEchoes(page.events)]
      nextCursor.value = page.next
      reachedStart.value = page.next === null
      // Only a *settled* head load may declare the slice live — flipping the
      // flag before the fetch resolves let a failed load leave `atEnd` true
      // while the slice was still parked in history, and live frames then
      // spliced "now" onto "then". A jump's page ends at `at_ts`, in history.
      reachedEnd.value = head
      if (head) {
        headGeneration = generation
      }
      resolveReplyTargets(page.events)
      replayLiveSince(liveIssuedAt)
      loading.value = false
      return 'applied'
    }
    // A superseding replacement owns the flag now; racing it here would
    // unveil the stale slice while the newer page is still in flight.
    if (generation === sliceGeneration) {
      loading.value = false
    }
    return page === null ? 'failed' : 'superseded'
  }

  async function replaceSliceForDate(
    startTs: number,
    endTs: number,
    anchor: ((event: EventDto) => boolean) | undefined,
  ): Promise<HeadLoadOutcome> {
    loading.value = true
    const generation = ++sliceGeneration
    parkedGeneration = generation
    const liveIssuedAt = liveSeq
    let page = await fetchPage({ at_ts: endTs })
    let anchors = page === null ? [] : dateJumpAnchors(page.events, anchor)
    while (
      page !== null &&
      generation === sliceGeneration &&
      page.next !== null &&
      page.events.length > 0 &&
      (anchors.length === 0 ||
        (page.portal === null
          ? anchors[0].origin_ts > startTs
          : comparePortalDates(page.portal, anchors[0].origin_ts, startTs) > 0))
    ) {
      page = await fetchPage({ cursor: page.next })
      anchors = page === null ? [] : dateJumpAnchors(page.events, anchor)
    }
    if (page !== null && generation === sliceGeneration) {
      portalHistory = page.portal
      // As in `replaceSlice`: unsent work outlives the jump.
      events.value = [...page.events, ...unconfirmedEchoes(page.events)]
      nextCursor.value = page.next
      reachedStart.value = page.next === null
      reachedEnd.value = false
      resolveReplyTargets(page.events)
      replayLiveSince(liveIssuedAt)
    }
    if (generation !== sliceGeneration) return 'superseded'
    loading.value = false
    return page === null ? 'failed' : 'applied'
  }

  function dateJumpAnchors(
    slice: readonly EventDto[],
    anchor: ((event: EventDto) => boolean) | undefined,
  ): readonly EventDto[] {
    if (anchor !== undefined) {
      return slice.filter(anchor)
    }
    return threadRoot === undefined
      ? slice.filter((event) => liveThreadRoot(event) === null)
      : slice
  }

  /**
   * Drop any echo the fetched page confirms (`confirmedEchoIndex`), so a send
   * never shows twice. Both of `refreshHead`'s outcomes need it: an overlapping
   * head and a disjoint one can each carry the confirmation of a send this
   * client is still waiting on.
   */
  function dropConfirmedEchoes(
    list: TimelineEvent[],
    fetched: readonly EventDto[],
  ): TimelineEvent[] {
    let rest = list
    for (const fresh of fetched) {
      const echoIndex = confirmedEchoIndex(rest, fresh)
      if (echoIndex !== -1) {
        claimEvent(rest[echoIndex], fresh)
        rest = dropEchoes(rest, (_, i) => i === echoIndex)
      }
    }
    return rest
  }

  function unconfirmedEchoes(page: readonly EventDto[]): TimelineEvent[] {
    return dropConfirmedEchoes(
      events.value.filter((e) => e.localEcho !== undefined),
      page,
    )
  }

  /**
   * The newest page, folded into an already-loaded slice (ADR 0061 gap-fill,
   * WCR-05). Replacing the slice wholesale teleported a scrolled-back user to
   * the newest page on every reconnect; instead, when the fresh head overlaps
   * what is loaded, the head's rows win by id (picking up edits/redactions
   * missed while offline), older history and the existing cursor chain are
   * kept, and pending local echoes stay at the end (dropping any the head
   * confirms, same rule as `ingestLive`). Only a head that shares nothing
   * with the loaded slice replaces it — the gap is real, the old cursor
   * chain no longer describes what would sit below the head.
   */
  /// Resolves to whether a head page was actually applied. `false` covers all
  /// three ways this declines — a failed fetch, a superseded generation, and the
  /// deliberate no-op on a parked slice below — which a caller cannot otherwise
  /// tell apart from success, since the no-op leaves every signal untouched.
  async function refreshHead(
    report?: FoldReport,
    recovery?: Recovery,
  ): Promise<HeadLoadOutcome> {
    const generation = sliceGeneration
    if (recovery) recoveryGeneration += 1
    const issued = recoveryGeneration
    const liveIssuedAt = liveSeq
    const page = await fetchPage({}, recovery)
    if (recovery?.signal.aborted || issued !== recoveryGeneration)
      return 'superseded'
    if (page === null) {
      // As `replaceSlice` does when its newest load fails: lift a placeholder
      // nothing else will. After `resumeAtHead` the flag can belong to a
      // discarded jump. Never under a jump still in flight.
      if (generation === sliceGeneration && parkedGeneration < generation) {
        loading.value = false
      }
      rereadHeldPolls()
      return 'failed'
    }
    if (generation !== sliceGeneration) {
      return 'superseded'
    }
    return foldHead(page, generation, liveIssuedAt, report)
  }

  /**
   * `refreshHead`'s reconciliation, for a head page issued at `issued`. Also
   * where a sibling head load lands when another already painted.
   *
   * Clears `loading` when it applies, unless a jump is still the newest
   * replacement: a live frame can reach an empty slice while the first page is
   * in flight, which sends the gap-fill here rather than through
   * `replaceSlice`, and a painted head with the placeholder still over it was a
   * room stuck on "Loading messages…".
   */
  function foldHead(
    page: TimelinePage,
    issued: number,
    liveIssuedAt: number,
    report?: FoldReport,
  ): HeadLoadOutcome {
    const painted = (): HeadLoadOutcome => {
      headGeneration = Math.max(headGeneration, issued)
      if (parkedGeneration < issued) {
        loading.value = false
      }
      return 'applied'
    }
    const loaded = events.value
    const headIds = new Set(page.events.map((e) => e.event_id))
    const overlaps =
      samePortal(portalHistory, page.portal) &&
      loaded.some((e) => headIds.has(e.event_id))
    if (!overlaps && !reachedEnd.value) {
      // A slice deliberately parked in history — a date jump, or a scroll-back
      // that trimmed its tail — shares nothing with the head *by design*, and
      // the cursor chain below it is still sound. Replacing it here would
      // teleport a reader to the newest page on every reconnect, which is the
      // very thing WCR-05 set out to stop; `loadNewer` is what walks forward.
      rereadHeldPolls()
      return 'declined'
    }
    if (!overlaps) {
      sliceGeneration += 1
      // The *history* is replaced; local echoes are not history. An unsent or
      // failed send is in-flight local work that no server page can speak to,
      // so it stays at the tail exactly as it does in the merge below —
      // dropping any this page confirms. Before this, re-entering a room whose
      // slice had moved on silently discarded the user's pending send.
      const echoes = unconfirmedEchoes(page.events)
      portalHistory = page.portal
      events.value = [...page.events, ...echoes]
      if (report !== undefined) {
        // The gap was wider than a page, so this is a lower bound.
        report.added = page.events.length
        report.replaced = true
      }
      nextCursor.value = page.next
      reachedStart.value = page.next === null
      // The slice *is* the head now, wherever it was parked before.
      reachedEnd.value = true
      rereadHeldPolls(page.events)
      resolveReplyTargets(page.events)
      replayLiveSince(liveIssuedAt)
      return painted()
    }
    // Overlap: merge. No generation bump — an in-flight `loadOlder` prepend
    // still applies, since the old history and cursor survive.
    if (report !== undefined) {
      const loadedIds = new Set(loaded.map((e) => e.event_id))
      report.added = page.events.filter(
        (e) => !loadedIds.has(e.event_id),
      ).length
    }
    const rest = dropConfirmedEchoes(
      loaded.filter((e) => !headIds.has(e.event_id)),
      page.events,
    )
    // A row the page lacks is older history — unless it arrived live while
    // the page was in flight. That one postdates the fetch, so it belongs
    // after the page, not before it; filing it as history left it sandwiched
    // between older rows for good (review on #465). Such rows keep their
    // place relative to the echoes, as `applyLive` placed them.
    const arrivedSince = (e: TimelineEvent): boolean =>
      (liveArrivals.get(e.event_id) ?? 0) > liveIssuedAt
    const history = rest.filter(
      (e) => e.localEcho === undefined && !arrivedSince(e),
    )
    const tail = rest.filter(
      (e) => e.localEcho !== undefined || arrivedSince(e),
    )
    events.value = placePortalEvents([...history, ...page.events, ...tail])
    rereadHeldPolls(page.events)
    pruneLiveArrivals()
    // The merged slice provably ends at the head just fetched.
    reachedEnd.value = true
    resolveReplyTargets(page.events)
    return painted()
  }

  /**
   * A page that *straddles* the loaded tail, found by probing `at_ts` above
   * it. The read API has no forward cursor — `at_ts` returns the page at or
   * before a timestamp — so forward progress means guessing a timestamp far
   * enough ahead to contain new events but near enough that the returned
   * page still overlaps what is loaded; overlap is what proves the appended
   * run is contiguous. The window doubles over quiet stretches (an empty
   * probe), and — one honesty improvement over the TUI original — a full
   * page floating entirely above the tail is never accepted on its own,
   * since it may hide a gap beneath itself.
   *
   * Once a page has floated, every later probe aims strictly between the
   * range already proved covered and that page's bottom. The first aims just
   * under the floating page: one read there either reaches down to the
   * covered range, which joins the two, or floats itself, a page lower.
   * Only then does the walk halve the gap, and after each halving it tries
   * just under again. Each probe either raises the covered range or lowers
   * the floating bottom, so the walk cannot revisit a timestamp. Aiming by
   * a window measured from the pivot instead let it alternate between a
   * covered probe (doubled back up) and the floating page (halved back
   * down) until the budget ran out: 12 h and 24 h above a bridge-noise
   * tail, 30-odd reads a second, and the slice never moved. Halving alone
   * stopped that, but proved an empty gap one bit at a time: ten reads, on
   * the same page each time, to close 284 ms under a burst of renames.
   */
  /**
   * Returning `null` means *inconclusive* (a fetch failed or the probe
   * budget ran out with no forward progress): the caller must leave `atEnd`
   * alone and let a later attempt retry. Only a definitive result — some
   * events, or a probe at the present that found nothing — comes back as an
   * array, because an empty array is read as "caught up".
   */
  async function fetchStraddlingRun(
    pivot: number,
  ): Promise<EventDto[] | 'portal' | null> {
    const DAY_MS = 86_400_000
    let window = DAY_MS
    /** Best overlapping page so far (ascending), and its events above pivot. */
    let chosen: EventDto[] | null = null
    let chosenAfter = 0
    /**
     * The range `(pivot, knownUpTo]` is fully covered by `chosen`: a page is
     * the newest events at-or-before its `at_ts`, so one that reaches down to
     * the pivot has shown *everything* up to where it was aimed.
     */
    let knownUpTo = pivot
    /**
     * The lowest page seen floating above `knownUpTo` (ascending). Once its
     * bottom meets the covered range, the two together are contiguous. That
     * union is how a burst wider than one page stays reachable: no single
     * window both overlaps the tail and bites into the burst, so neither
     * page alone can ever be accepted.
     */
    let floating: EventDto[] | null = null
    /** Whether the next aim at a floating page goes just under it. */
    let undercut = true
    const joined = (): EventDto[] | null =>
      floating !== null && floating[0].origin_ts <= knownUpTo + 1
        ? [...(chosen ?? []), ...floating].sort(
            (a, b) => a.origin_ts - b.origin_ts,
          )
        : null
    for (let probe = 0; probe < 32; probe += 1) {
      const now = Date.now()
      // `joined()` returned null last time round, so the floating bottom is
      // at least two above `knownUpTo`: both aims below lie strictly between
      // them. Just under the floating page, one probe either closes the join
      // or floats a page lower (and with events above the pivot already in
      // hand, ends the walk with that progress). After an undercut that
      // floated, halve the unknown range once.
      const under: boolean = floating !== null && (undercut || chosenAfter > 0)
      const atTs =
        floating === null
          ? Math.min(pivot + window, now)
          : under
            ? floating[0].origin_ts - 1
            : knownUpTo + Math.floor((floating[0].origin_ts - knownUpTo) / 2)
      undercut = true
      const page = await fetchPage({ at_ts: atTs })
      if (page === null) {
        return null
      }
      if (page.portal !== null) return 'portal'
      const slice = page.events // ascending, per fetchPage
      if (slice.length === 0) {
        if (atTs >= now) {
          return chosen ?? []
        }
        if (floating === null) {
          window *= 2
        } else {
          // Nothing at or before `atTs` at all, so nothing in the range up
          // to it either.
          knownUpTo = atTs
          const run = joined()
          if (run !== null) return run
        }
        continue
      }
      if (slice[0].origin_ts <= pivot) {
        // Overlaps the tail: contiguous by construction.
        chosen = slice
        chosenAfter = slice.filter((e) => e.origin_ts > pivot).length
        knownUpTo = Math.max(knownUpTo, atTs)
        if (atTs >= now || chosenAfter >= PAGE_LIMIT / 2) {
          return chosen
        }
        // An overlap aimed just under the floating page always joins it here.
        const run = joined()
        if (run !== null) return run
        if (floating === null) {
          window *= 2
        }
        continue
      }
      // The page floats above the tail, which may hide a gap beneath it —
      // *unless* its bottom meets the range an overlap page already proved
      // covered.
      if (floating === null || slice[0].origin_ts < floating[0].origin_ts) {
        floating = slice
      }
      // A floating page under the floating page: the gap holds more than a
      // page, so the next probe halves it rather than stepping down by one.
      undercut = !under
      const run = joined()
      if (run !== null) return run
      if (chosenAfter > 0) {
        // Contiguous progress in hand beats aiming for more (the TUI's rule,
        // and with the halving, the loop's termination guarantee).
        return chosen
      }
    }
    return chosenAfter > 0 ? chosen : null
  }

  async function loadNewer(): Promise<void> {
    if (reachedEnd.value || loadingNewer.value) {
      return
    }
    // Local echoes sit at the tail but are not history; the pivot is the
    // newest *confirmed* event.
    const pivotEvent = events.value.findLast((e) => e.localEcho === undefined)
    if (pivotEvent === undefined) {
      return
    }
    const pivot = pivotEvent.origin_ts
    loadingNewer.value = true
    const generation = sliceGeneration
    try {
      const portal = portalHistory
      const page =
        portal === null
          ? null
          : await fetchPage({ after_event_id: pivotEvent.event_id })
      const run =
        portal === null
          ? await fetchStraddlingRun(pivot)
          : (page?.events ?? null)
      if (generation !== sliceGeneration) {
        return
      }
      if (run === null) {
        return // fetch error; `error` is already set, the button stays
      }
      if (
        run === 'portal' ||
        (page !== null && !samePortal(portal, page.portal))
      ) {
        // A new setup boundary invalidates the cursor chain. Re-anchor near
        // the current row's date instead of splicing different orders.
        await trackJump(replaceSlice({ at_ts: pivot }))
        return
      }
      const current = events.value
      const have = new Set(current.map((e) => e.event_id))
      // `>=`, not `>`: origin_ts ties at the pivot millisecond are routine in
      // a burst, and a strict bound would read an unseen tied event as
      // "nothing newer" — flipping atEnd with messages still unloaded. The id
      // set is what actually separates new from already-loaded; adding as we
      // go also drops the duplicate a stitched run carries at its seam.
      const fresh = run.filter((e) => {
        if ((portal === null && e.origin_ts < pivot) || have.has(e.event_id)) {
          return false
        }
        have.add(e.event_id)
        return true
      })
      if (fresh.length === 0) {
        // Nothing above the tail: caught up. Live appends resume.
        reachedEnd.value = true
        return
      }
      const history = current.filter((e) => e.localEcho === undefined)
      events.value = [...history, ...fresh, ...unconfirmedEchoes(fresh)]
      resolveReplyTargets(fresh)
    } finally {
      // Unconditional: the `loadingNewer` guard means no sibling is in
      // flight, and a slice replacement that superseded this run must not
      // leave the flag latched.
      loadingNewer.value = false
    }
  }

  function comparePortalEvents(
    portal: PortalHistory,
    a: EventDto,
    b: EventDto,
  ) {
    return (
      comparePortalDates(portal, a.origin_ts, b.origin_ts) ||
      a.arrival_order - b.arrival_order
    )
  }

  function placePortalEvents(list: TimelineEvent[]): TimelineEvent[] {
    const portal = portalHistory
    if (portal === null) return list
    const leadingEchoes: TimelineEvent[] = []
    const groups: { event: EventDto; echoes: TimelineEvent[] }[] = []
    let echoes = leadingEchoes
    for (const event of list) {
      if (event.localEcho !== undefined) {
        echoes.push(event)
      } else {
        // Keep unsent rows with the confirmed message they followed. A
        // backdated insert before that message must not move it past them.
        echoes = []
        groups.push({ event, echoes })
      }
    }
    groups.sort((a, b) => comparePortalEvents(portal, a.event, b.event))
    return [
      ...leadingEchoes,
      ...groups.flatMap(({ event, echoes }) => [event, ...echoes]),
    ]
  }

  /**
   * Re-fetch one event and replace it in the loaded slice — how edits,
   * redactions, and reaction toggles become visible without resetting the
   * user's scroll-back position.
   */
  async function refreshEvent(eventId: string): Promise<EventDto | undefined> {
    // Best-effort by contract: the mutation already succeeded, so a refetch
    // that fails (miss *or* network drop) leaves the stale row for the next
    // live frame or page read to heal — it must never reject the mutation's
    // own promise (WCR-02).
    const pollMark = polls?.mark() ?? 0
    let data
    try {
      ;({ data } = await api.GET(
        '/v1/accounts/{account_id}/events/{event_id}',
        { params: { path: { account_id: accountId, event_id: eventId } } },
      ))
    } catch (err) {
      perfMark('timeline:refresh-event:failed', {
        stage: 'refresh',
        error: err instanceof Error ? err.name : typeof err,
      })
      return
    }
    if (data === undefined) {
      return
    }
    const loaded = events.value
    const index = loaded.findIndex((event) => event.event_id === eventId)
    const fresh = withKeyReport(data.data, loaded[index]?.room_key_withheld)
    if (index !== -1)
      events.value = loaded.map((event, i) => (i === index ? fresh : event))
    noteFetchedPolls([fresh], pollMark)
    return fresh
  }

  function ingestLive(event: EventDto): void {
    if (event.account_id !== accountId || event.room_id !== roomId) {
      return
    }
    noteArrivals([event])
    liveSeq += 1
    liveLog.push({ seq: liveSeq, event })
    if (liveLog.length > LIVE_LOG_LIMIT) {
      liveLog.shift()
    }
    // Only a row this frame *adds* counts as arrived: one it re-delivers or
    // updates in place already had its place in the slice, and a relation,
    // redaction or dropped frame adds no row at all, so recording those would
    // leave entries no prune reaches until the next racing load.
    const known = events.value.some((e) => e.event_id === event.event_id)
    applyLive(event)
    if (
      events
        .peek()
        .some(
          ({ sender, localEcho }) =>
            sender === event.sender &&
            localEcho?.status === 'unknown' &&
            localEcho.checkReceipt === true,
        )
    )
      scheduleReceiptCheck()
    if (!known && events.value.some((e) => e.event_id === event.event_id)) {
      liveArrivals.set(event.event_id, liveSeq)
      liveAppended += 1
    }
  }

  /** `ingestLive`'s rules, without logging — what a replay runs through. */
  function applyLive(event: EventDto): void {
    const relationTargetId = collapsedRelationTargetId(event)
    if (relationTargetId !== null) {
      collapsedRelationTargets.set(event.event_id, relationTargetId)
      const targetLoaded = events.value.some(
        (candidate) => candidate.event_id === relationTargetId,
      )
      if (targetLoaded) {
        inBackground(refreshEvent(relationTargetId))
      }
      return
    }
    const redactedEventId = redactsEventId(event)
    if (redactedEventId !== null) {
      const relationTarget =
        collapsedRelationTargets.get(redactedEventId) ??
        events.value.find((candidate) =>
          Object.values(candidate.reactions ?? {}).some((reaction) =>
            reaction.my_event_ids?.includes(redactedEventId),
          ),
        )?.event_id
      const targetId = relationTarget ?? redactedEventId
      const targetLoaded = events.value.some(
        (candidate) => candidate.event_id === targetId,
      )
      if (targetLoaded) {
        inBackground(refreshEvent(targetId))
      }
      return
    }
    if (isPollResponse(event)) {
      // Counted by the server, never a row. One that could not be decrypted
      // until now had one.
      if (events.value.some((e) => e.event_id === event.event_id)) {
        events.value = events.value.filter((e) => e.event_id !== event.event_id)
      }
      return
    }
    if (
      threadRoot !== undefined &&
      polls !== undefined &&
      isPollEnd(event) &&
      event.poll == null &&
      !events.value.some((e) => e.event_id === event.event_id)
    ) {
      const id = pollIdOf(event)
      if (id === null) return
      heldPollEnds.set(event.event_id, event)
      if (heldPollEnds.size > HELD_POLL_ENDS)
        heldPollEnds.delete(heldPollEnds.keys().next().value!)
      polls.refresh(pollRef(id))
      return
    }
    // A thread timeline only takes its own thread's replies; the main timeline
    // takes everything for the room (it hides thread members at the view, as it
    // already does for the paged read).
    if (threadRoot !== undefined && liveThreadRoot(event) !== threadRoot) {
      return
    }
    const list = events.value
    const idx = list.findIndex((e) => e.event_id === event.event_id)
    if (idx !== -1) {
      // Known id: replace in place (live edit/redact, or own send reconciled).
      const fresh = liveRow(
        withKeyReport(event, list[idx].room_key_withheld),
        list[idx],
      )
      events.value = list.map((e, i) => (i === idx ? fresh : e))
      return
    }
    if (!reachedEnd.value) {
      // Jumped into history: the slice does not end at the room's tail, so
      // appending a live event would splice the present onto the past. It is
      // not lost — `loadNewer` (or the reconnect head re-read) walks forward
      // to it. Known-id replacements above still apply to loaded rows.
      settleParkedEcho(event)
      return
    }
    event = liveRow(withKeyReport(event))
    // New event: drop the local echo it confirms (own-send live race,
    // where the broadcast beats this client's own reconcile), then append.
    // Only the *first* match: one frame confirms one send, and two quick
    // sends of the same body must keep their second echo for its own frame
    // (or reconcile) to confirm — the bus is lossy (WCR-07).
    const echoIndex = confirmedEchoIndex(list, event, true)
    if (echoIndex !== -1) {
      const echo = list[echoIndex]
      claimEvent(echo, event)
      const rest = dropEchoes(list, (_, i) => i === echoIndex)
      // Replace a pending echo *where it stands*, rather than dropping it and
      // appending. Appending is right for a genuinely new event, but this one
      // already had a place: the echo the user is watching. Moving it to the
      // tail reorders a multi-image send — a frame confirming image 1 while
      // 2..N are still pending renders the batch as 2, 3, …, 1, permanently,
      // because the server assigns room order and Matrix carries no album
      // marker (ADR 0081, #130).
      //
      // Any other echo may have waited long enough for messages to arrive
      // below it. The room has its event after those, but before the sends
      // still waiting.
      const place =
        echo.localEcho?.status === 'pending'
          ? echoIndex
          : Math.max(
              echoIndex,
              rest.findLastIndex((e) => e.localEcho === undefined) + 1,
            )
      events.value = placePortalEvents(insertAt(rest, place, event))
    } else {
      const first = list.find((existing) => existing.localEcho === undefined)
      if (
        portalHistory !== null &&
        nextCursor.value !== null &&
        first !== undefined &&
        comparePortalEvents(portalHistory, event, first) < 0
      ) {
        // Its place is below the loaded window. Paging back will reach it.
        return
      }
      events.value = placePortalEvents([...list, event])
    }
    resolveReplyTargets([event])
  }

  /**
   * `event` arrived while the slice is parked in history. The echo it confirms
   * goes, since the message is in the room and `loadNewer` will reach it. A
   * pending one stays for its own answer to replace, and only notes the arrival
   * in case that answer is lost.
   */
  function settleParkedEcho(event: EventDto): void {
    const settled = events.value[confirmedEchoIndex(events.value, event)]
    if (settled === undefined) return
    if (settled.localEcho?.status === 'pending')
      // Not claimed yet: the answer may still name another event.
      patchEcho(settled.event_id, { arrived: event })
    else dropSettledEcho(settled.event_id, event)
  }

  /** `event` is in the room, so its echo has nothing left to say. */
  function dropSettledEcho(localId: string, event: EventDto): void {
    claimedEvents.add(event.event_id)
    retireOutbox(echoOf(localId)?.outboxTicket)
    events.value = dropEchoes(events.value, (e) => e.event_id === localId)
  }

  /**
   * The event this echo noted while parked turned out not to be its own. Offer
   * it to the others: an older send of the same text may have been waiting.
   */
  function releaseArrival(localId: string): void {
    const event = echoOf(localId)?.arrived
    if (event === undefined) return
    patchEcho(localId, { arrived: undefined })
    settleParkedEcho(event)
  }

  /** Shared mutation wrapper: run, surface the envelope on failure. */
  async function mutate(
    call: () => Promise<{ error?: unknown }>,
  ): Promise<boolean> {
    try {
      const { error: apiError } = await call()
      if (apiError !== undefined) {
        error.value = apiErrorMessage(apiError)
        return false
      }
      error.value = null
      return true
    } catch (cause) {
      error.value = cause instanceof Error ? cause.message : String(cause)
      return false
    }
  }

  type MutationCall = () => Promise<{
    data?: { data: components['schemas']['SendResultDto'] }
    error?: unknown
    response?: Response
  }>

  type FailedMutation = {
    ok: false
    /** Nothing says whether the homeserver carried it out. */
    unknown: boolean
    /** What to tell the user; absent when no request was made. */
    message?: string
    status?: number
    missingRoute?: boolean
    code?: unknown
    trustFailure?: SendTrustFailure
  }

  /** Like `mutate`, but also returns the accepted send's event ID and report. */
  async function mutateWithResult(
    call: MutationCall,
  ): Promise<({ ok: true } & SentEvent) | FailedMutation> {
    const result = await attemptMutation(call)
    if (!result.ok) reportFailure(result)
    return result
  }

  function reportFailure({ message }: FailedMutation): void {
    if (message !== undefined) error.value = message
  }

  /**
   * `mutateWithResult` for a caller that decides for itself where a failure is
   * shown: this clears `error` on success, but never sets it.
   */
  async function attemptMutation(
    call: MutationCall,
    progress?: SendProgress,
  ): Promise<({ ok: true } & SentEvent) | FailedMutation> {
    // Persistence must succeed BEFORE the request starts. A response received
    // before its event id is persisted remains dispatching on disk.
    try {
      if (progress !== undefined) await progress('dispatching')
    } catch {
      return { ok: false, unknown: false }
    }
    try {
      const { data, error: apiError, response } = await call()
      if (apiError !== undefined || data === undefined) {
        const code = (apiError as { error?: { code?: unknown } } | undefined)
          ?.error?.code
        const status = response?.status
        const trustFailure = sendTrustFailure(status, apiError)
        const codes: Record<number, string[]> = {
          400: ['bad_request'],
          401: ['unauthorized'],
          403: ['forbidden'],
          404: ['not_found'],
          413: ['event_too_large', 'preview_too_large', 'payload_too_large'],
          429: ['too_many_requests'],
          // Axon only returns this envelope before a synchronous send dispatches.
          503: ['service_unavailable'],
        }
        const definite =
          trustFailure !== undefined ||
          (status !== undefined &&
            typeof code === 'string' &&
            codes[status]?.includes(code) === true)
        if (progress !== undefined)
          await progress(definite ? 'failed' : 'unknown')
        return {
          ok: false,
          unknown: !definite,
          message: apiErrorMessage(apiError),
          status,
          missingRoute:
            status !== undefined && isMissingRoute(status, apiError),
          code,
          trustFailure,
        }
      }
      error.value = null
      claimedEvents.add(data.data.event_id)
      if (progress !== undefined) await progress('sent', data.data.event_id)
      return {
        ok: true,
        eventId: data.data.event_id,
        roomKeyWithheld: data.data.room_key_withheld,
      }
    } catch (cause) {
      // A failed durable completion may have followed a real success. Keep
      // its dispatch intent for recovery, never turn it into safe retry.
      try {
        if (progress !== undefined) await progress('unknown')
      } catch {
        /* Native fence remains authoritative. */
      }
      return {
        ok: false,
        unknown: true,
        message: cause instanceof Error ? cause.message : String(cause),
      }
    }
  }

  /** `body` + the markdown-derived formatted pair, when formatting exists. */
  function formattedParts(
    body: string,
    formattedBody?: string | null,
  ): {
    body: string
    format?: 'org.matrix.custom.html'
    formatted_body?: string
  } {
    if (formattedBody !== undefined) {
      return formattedBody === null
        ? { body }
        : {
            body,
            format: 'org.matrix.custom.html',
            formatted_body: formattedBody,
          }
    }
    const html = markdownToHtmlIfFormatted(body)
    return html === null
      ? { body }
      : { body, format: 'org.matrix.custom.html', formatted_body: html }
  }

  /** The `m.relates_to` shape a local echo needs for display helpers
   *  (`inReplyToId`, `threadRootId`) to treat it like a real event. */
  function localRelatesTo(
    replyTo: string | undefined,
    targetThread: string | undefined,
  ): Record<string, unknown> | null {
    if (targetThread === undefined && replyTo === undefined) {
      return null
    }
    return {
      ...(targetThread !== undefined && {
        rel_type: 'm.thread',
        event_id: targetThread,
      }),
      ...(replyTo !== undefined && { 'm.in_reply_to': { event_id: replyTo } }),
    }
  }

  function buildLocalEcho(
    localId: string,
    body: string,
    options: SendOptions,
    senderId: string | undefined,
  ): TimelineEvent {
    const targetThread = options.threadRoot ?? threadRoot
    return {
      account_id: accountId,
      event_id: localId,
      room_id: roomId,
      sender: senderId ?? '',
      origin_ts: Date.now(),
      // An echo has not been ingested, so it has no arrival position — the real
      // one arrives with the confirming event (ADR 0089). `-1` cannot win the
      // max-by-`arrival_order` receipt selection in `RoomPage`, and cannot pass
      // the ephemeral sender's forward-only floor either, so an echo can never
      // be receipted whichever way it is reached. It is already excluded in
      // `RoomPage` by its `local:` id prefix; this is the belt to that brace.
      arrival_order: -1,
      type: 'm.room.message',
      body,
      content: {
        msgtype: 'm.text',
        ...formattedParts(body, options.formattedBody),
      },
      relates_to: localRelatesTo(options.replyTo, targetThread),
      redacted: false,
      edited: false,
      edit_count: 0,
      state_key: null,
      reactions: null,
      localEcho: {
        status: 'pending',
        body,
        options,
        began: options.mayHaveSent ?? {
          arrival: newestArrival,
          at: Date.now(),
        },
        ...(options.mayHaveSent && { mayHaveSent: true }),
      },
    } as unknown as TimelineEvent
  }

  let receiptTimer: ReturnType<typeof setTimeout> | undefined
  let outboxRefresh: Promise<void> | undefined
  let disposed = false

  function outboxFields(localId: string, body: string, options: SendOptions) {
    // Preview thumbnails and File objects belong to the running attempt.
    // Keep the preview selection, including the explicit empty marker.
    const previews =
      options.linkPreviews?.map((preview) => wirePreview(preview, null)) ??
      options.urlPreviews?.map((preview) => ({
        ...preview,
        image_upload_id: undefined,
      }))
    return {
      id: options.outboxTicket?.id ?? localId.slice('local:'.length),
      attempt: randomId(),
      accountId,
      roomId,
      threadRoot: options.threadRoot ?? threadRoot,
      replyTo: options.replyTo,
      senderId: options.senderId,
      body,
      formattedBody: options.formattedBody,
      previews,
      createdAt: Date.now(),
      phase: 'ready' as const,
    }
  }

  /** Commit the whole batch before the first file starts to upload. */
  async function coverSends(
    entries: { localId: string; entry: OutboxEntry; ticket?: OutboxTicket }[],
  ): Promise<boolean> {
    if (outbox === undefined) return true
    try {
      const fresh = entries.filter(({ ticket }) => ticket === undefined)
      const tickets =
        outbox.enabled.peek() && fresh.length > 0
          ? await outbox.add(fresh.map(({ entry }) => entry))
          : []
      if (disposed) return false
      if (
        tickets.some(
          (ticket) =>
            !outbox.isActive(ticket) && !outbox.recoveryRevoked(ticket),
        )
      )
        return false
      for (const [index, ticket] of tickets.entries())
        patchEcho(fresh[index].localId, { outboxTicket: ticket })
      for (const { localId, ticket } of entries)
        if (ticket !== undefined) patchEcho(localId, { outboxTicket: ticket })
      return true
    } catch {
      for (const { localId } of entries)
        patchEcho(localId, {
          status: 'failed',
          outboxError:
            'Could not save this send on this device. It is still here for Retry.',
        })
      return false
    }
  }

  /** A cached legacy answer cannot establish that an untracked POST can start. */
  async function prepareOutboxMessage(
    localId: string,
    requireReceipt: boolean | undefined,
  ): Promise<boolean | null> {
    if (globalThis.navigator?.onLine === false) {
      failEcho(localId)
      return null
    }
    if (
      requireReceipt === true ||
      (requireReceipt === undefined &&
        support?.messageSendReceipts?.peek() === true)
    )
      return true

    // Older servers still accept sends. Before falling back to an untracked
    // POST, verify the current server is reachable and still lacks receipts.
    // The send stays ready on disk throughout this read, even if the app is killed.
    try {
      const {
        data,
        error: capabilityError,
        response,
      } = await api.GET('/v1/capabilities', { cache: 'no-store' })
      if (data?.data !== undefined)
        return data.data.message_send_receipts === true
      if (isMissingRoute(response.status, capabilityError)) return false
    } catch {
      // Only a read was attempted, so no message can have been sent.
    }
    failEcho(localId)
    patchEcho(localId, {
      outboxError: 'Could not check send support. Retry when connected.',
    })
    return null
  }

  function sendProgress(
    localId: string,
    receipt: boolean,
  ): SendProgress | undefined {
    const ticket = echoOf(localId)?.outboxTicket
    if (outbox === undefined || ticket === undefined) return undefined
    const durable = outbox
    return async (phase, eventId) => {
      try {
        const saved = await durable.replace(ticket, (entry) => {
          if (phase === 'dispatching' && entry.phase !== 'ready')
            return undefined
          return { ...entry, phase, receipt, eventId }
        })
        if (!saved && !durable.recoveryRevoked(ticket))
          throw new Error('Send was superseded')
      } catch (error) {
        if (phase === 'dispatching') {
          patchEcho(localId, {
            status: 'failed',
            outboxError:
              'Could not save this send on this device. It is still here for Retry.',
          })
          throw error
        }
        // After dispatch the receipt remains recoverable. Apply the response
        // to the live echo even if the device could not persist it.
      }
    }
  }

  async function clearMissingReceiptRoute(localId: string) {
    // Only the POST's route miss proves that this attempt could not have
    // sent anything. A receipt GET on a downgraded server can't prove that.
    await sendProgress(localId, false)?.('failed')
    patchEcho(localId, { checkReceipt: undefined })
  }

  function retireOutbox(ticket: OutboxTicket | undefined) {
    if (ticket !== undefined) void outbox?.remove(ticket).catch(() => {})
  }

  function restoreEcho(
    entry: OutboxEntry,
    ticket: OutboxTicket,
  ): TimelineEvent {
    const options = {
      formattedBody: entry.formattedBody,
      replyTo: entry.replyTo,
      threadRoot: entry.threadRoot,
      urlPreviews: entry.previews,
    }
    const echo = buildLocalEcho(
      `local:${entry.id}`,
      entry.body,
      options,
      entry.senderId,
    )
    const sticker =
      entry.kind === 'sticker'
        ? { ...entry.sticker, body: entry.body }
        : undefined
    if (sticker !== undefined) {
      echo.type = 'm.sticker'
      echo.content = {
        body: sticker.body,
        url: sticker.url,
        info: sticker.info ?? {},
      } as unknown as EventDto['content']
    }
    echo.origin_ts = entry.createdAt
    echo.localEcho = {
      ...echo.localEcho!,
      outboxTicket: ticket,
      restoredFromOutbox: true,
      status:
        entry.phase === 'sent'
          ? 'pending'
          : entry.phase === 'unknown' || entry.phase === 'dispatching'
            ? 'unknown'
            : 'failed',
      eventId: entry.eventId,
      sticker,
      missingFile:
        entry.kind === 'file'
          ? { filename: entry.filename, caption: entry.caption }
          : undefined,
      checkReceipt: entry.receipt || entry.kind === 'file' ? true : undefined,
    }
    return echo
  }

  function scheduleReceiptCheck() {
    if (receiptTimer !== undefined) return
    // A live event can precede the receipt update in Axon's sync handler.
    receiptTimer = setTimeout(() => {
      receiptTimer = undefined
      void refreshOutbox()
    }, 750)
  }

  function refreshOutbox(): Promise<void> {
    if (outbox === undefined || !outbox.enabled.peek() || disposed)
      return Promise.resolve()
    if (outboxRefresh !== undefined) return outboxRefresh
    const durable = outbox
    outboxRefresh = (async () => {
      const saved = await durable.read(accountId, roomId, threadRoot)
      if (disposed) return
      for (const { ticket } of saved) {
        if (await durable.isAttemptRunning(ticket.id)) {
          if (!disposed) scheduleReceiptCheck()
          continue
        }
        // Confirm each version separately: fetching a previous receipt can
        // yield while this entry is sent, discarded, or claimed for a retry.
        const entry = await durable.readEntry(ticket)
        if (disposed || !durable.isActive(ticket)) return
        if (entry === undefined) continue
        const existing = events
          .peek()
          .find((event) => event.localEcho?.outboxTicket?.id === ticket.id)
        if (
          existing !== undefined &&
          existing.localEcho?.outboxTicket?.attempt !== ticket.attempt
        )
          continue
        const localId = existing?.event_id ?? `local:${entry.id}`
        if (existing === undefined)
          events.value = [...events.peek(), restoreEcho(entry, ticket)]
        if (entry.eventId !== undefined) {
          await reconcileEcho(localId, {
            eventId: entry.eventId,
            roomKeyWithheld: undefined,
          })
          continue
        }
        if (entry.phase !== 'dispatching' && entry.phase !== 'unknown') continue
        if (existing?.localEcho?.status === 'pending') continue
        if (entry.kind !== 'file' && !entry.receipt) continue
        try {
          const statusRoute =
            entry.kind === 'file'
              ? '/v1/accounts/{account_id}/rooms/{room_id}/send-media/status/{txn_id}'
              : '/v1/accounts/{account_id}/rooms/{room_id}/send-status/{txn_id}'
          const {
            data,
            error: receiptError,
            response,
          } = await api.GET(statusRoute, {
            params: {
              path: {
                account_id: accountId,
                room_id: roomId,
                txn_id: entry.id,
              },
            },
          })
          if (
            disposed ||
            echoOf(localId)?.outboxTicket !==
              (existing?.localEcho?.outboxTicket ?? ticket) ||
            !durable.isActive(ticket)
          )
            continue
          if (data !== undefined) {
            const saved = await durable.replace(ticket, (current) => ({
              ...current,
              phase: 'sent',
              eventId: data.data.event_id,
            }))
            if (!saved || disposed || !durable.isActive(ticket)) continue
            await reconcileEcho(localId, {
              eventId: data.data.event_id,
              roomKeyWithheld: data.data.room_key_withheld,
            })
          } else if (
            entry.kind !== 'file' &&
            response.status === 404 &&
            receiptError?.error.code === 'message_send_not_found'
          ) {
            // The server reserves before dispatch and retains receipts across
            // restart. A genuine miss leaves the original transaction safe.
            const reset = await durable.replace(ticket, (current) =>
              current.phase === 'dispatching' || current.phase === 'unknown'
                ? { ...current, phase: 'failed' }
                : undefined,
            )
            if (reset)
              patchEcho(localId, { status: 'failed', unknownReason: undefined })
          }
        } catch {
          // Keep the row until the next successful check.
        }
      }
    })()
      .catch(() => {})
      .finally(() => {
        outboxRefresh = undefined
      })
    return outboxRefresh
  }

  async function claimRetry(
    localId: string,
    echo: NonNullable<TimelineEvent['localEcho']>,
    file?: File,
  ) {
    const old = echo.outboxTicket
    if (old === undefined) return undefined
    if (outbox?.isActive(old) !== true)
      return outbox?.recoveryRevoked(old) ? undefined : null
    const attempt = randomId()
    try {
      const saved = await outbox?.replace(old, (entry) => {
        if (entry.phase !== 'failed' && entry.phase !== 'ready')
          return undefined
        return {
          ...entry,
          attempt,
          phase: 'ready',
          ...(echo.previewsRejected && { previews: [] }),
          ...(entry.kind === 'file' &&
            file !== undefined && {
              filename: uploadedName(file),
              body: entry.caption ?? uploadedName(file),
            }),
        }
      })
      if (saved) return { ...old, attempt }
    } catch {
      patchEcho(localId, {
        outboxError: 'Could not save the retry on this device.',
      })
    }
    return null
  }

  /** The local echo, including one tentatively replaced for display. */
  function echoOf(localId: string): TimelineEvent['localEcho'] {
    return (
      events.value.find((event) => event.event_id === localId)?.localEcho ??
      guesses.get(localId)?.echo.localEcho
    )
  }

  /** Update a local echo in place, if it is still in the slice. */
  function patchEcho(
    localId: string,
    patch: Partial<NonNullable<TimelineEvent['localEcho']>>,
  ): void {
    const patched = (event: TimelineEvent): TimelineEvent =>
      event.event_id === localId && event.localEcho !== undefined
        ? { ...event, localEcho: { ...event.localEcho, ...patch } }
        : event
    events.value = events.value.map(patched)
    // An echo that an event replaced may come back (`retractGuess`).
    const guess = guesses.get(localId)
    if (guess !== undefined) guess.echo = patched(guess.echo)
  }

  function detachRevokedTicket(localId: string): void {
    const ticket = echoOf(localId)?.outboxTicket
    if (ticket !== undefined && outbox?.recoveryRevoked(ticket))
      patchEcho(localId, { outboxTicket: undefined, checkReceipt: undefined })
  }

  function resumeLiveEchoGrace(localId: string): void {
    // Ids are never reused, so a departed echo has nothing to change.
    setTimeout(() => {
      if (echoOf(localId)?.status === 'unknown') failEcho(localId)
    }, UNKNOWN_SEND_GRACE_MS)
  }

  /** Mark a pending echo failed. Its body/options — and, for media, its `File`
   *  — are retained, so Retry has everything it needs. An event that replaced
   *  it was then another send's. */
  function failEcho(
    localId: string,
    {
      trustFailure,
      previewsRejected = false,
      uploadStalled = false,
    }: {
      trustFailure?: SendTrustFailure
      previewsRejected?: boolean
      uploadStalled?: boolean
    } = {},
  ): void {
    retractGuess(localId)
    detachRevokedTicket(localId)
    patchEcho(localId, {
      status: 'failed',
      ...(trustFailure !== undefined && { trustFailure }),
      ...(previewsRejected && { previewsRejected: true }),
      ...(uploadStalled && { uploadStalled: true }),
    })
    releaseArrival(localId)
  }

  /**
   * Whether the message is in the room although this attempt at it failed. Its
   * event has then replaced the echo already, or came while parked, and the
   * echo goes now. A live event may have replaced it despite its timestamp;
   * with no answer to go by, one too old is not taken for the send's own.
   */
  function landedAnyway(localId: string): boolean {
    // Body and filename matches are only display guesses for a saved send.
    if (echoOf(localId)?.outboxTicket !== undefined) return false
    const guess = guesses.get(localId)
    const began = guess?.echo.localEcho?.began
    if (guess && began && predatesSend(guess.event, began))
      retractGuess(localId)
    else keepGuess(localId)
    const echo = echoOf(localId)
    if (echo === undefined) return true
    if (echo.arrived === undefined) return false
    dropSettledEcho(localId, echo.arrived)
    return true
  }

  /**
   * Settle the echo of a send that came back without an event id, and resolve
   * to whether the message was sent after all.
   *
   * A definite failure marks it failed, unless it was a retry (`mayHaveSent`)
   * and an earlier attempt's event has arrived. An unknown outcome waits for
   * the event, and reads as failed only once `UNKNOWN_SEND_GRACE_MS` has passed
   * without one; even then a later event settles it.
   */
  function settleUnsentEcho(
    localId: string,
    result: FailedMutation,
    mayHaveSent: SendStart | undefined,
    marks?: Parameters<typeof failEcho>[1],
  ): boolean {
    detachRevokedTicket(localId)
    if ((result.unknown || mayHaveSent !== undefined) && landedAnyway(localId))
      return true
    if (!result.unknown) {
      reportFailure(result)
      failEcho(localId, marks)
      return false
    }
    patchEcho(localId, {
      status: 'unknown',
      mayHaveSent: true,
      unknownReason: result.message,
    })
    if (echoOf(localId)?.outboxTicket !== undefined) {
      // Release the tentative display match after the echo leaves pending,
      // so an arrival in history cannot match this saved send again.
      retractGuess(localId)
      releaseArrival(localId)
      scheduleReceiptCheck()
    } else {
      resumeLiveEchoGrace(localId)
    }
    return false
  }

  /**
   * Stage this attempt's thumbnails, in parallel, and build the wire list
   * (ADR 0132 § 7). A thumbnail that fails to upload costs its card the
   * image, not the card. Uploads left behind by a failed send expire on the
   * server's schedule.
   */
  async function stagePreviews(
    previews: readonly OutgoingLinkPreview[],
  ): Promise<PreviewInput[]> {
    return Promise.all(
      previews.map(async (preview) => {
        if (preview.image === null) return wirePreview(preview, null)
        const { bytes, mimeType } = preview.image
        const extension = mimeType.slice('image/'.length).replace('jpeg', 'jpg')
        const staged = await media.upload(
          accountId,
          new File([bytes], `preview.${extension}`, { type: mimeType }),
        )
        return wirePreview(preview, staged.ok ? staged.uploadId : null)
      }),
    )
  }

  /**
   * A send landed: fetch the confirmed event and patch it over its echo, same
   * as `refreshEvent` (a fetch miss — or a connection dropping right after the
   * send landed — silently no-ops, leaving the echo pending for the live frame
   * or the next page read to confirm).
   */
  async function reconcileEcho(
    localId: string,
    { eventId, roomKeyWithheld }: SentEvent,
  ): Promise<void> {
    const ticket = echoOf(localId)?.outboxTicket
    checkGuess(localId, eventId)
    patchEcho(localId, { eventId })
    if (echoOf(localId)?.arrived?.event_id !== eventId) releaseArrival(localId)
    if (roomKeyWithheld != null) {
      recentKeyReports.set(eventId, roomKeyWithheld)
      if (recentKeyReports.size > PAGE_LIMIT) {
        const oldest = recentKeyReports.keys().next().value
        if (oldest !== undefined) recentKeyReports.delete(oldest)
      }
      const loaded = events.value
      if (loaded.some((event) => event.event_id === eventId))
        events.value = loaded.map((event) =>
          event.event_id === eventId ? withKeyReport(event) : event,
        )
    }
    if (
      ticket !== undefined &&
      events.peek().some((event) => event.event_id === eventId)
    ) {
      retireOutbox(ticket)
      events.value = dropEchoes(
        events.peek(),
        (event) => event.event_id === localId,
      )
      return
    }
    let data
    try {
      ;({ data } = await api.GET(
        '/v1/accounts/{account_id}/events/{event_id}',
        { params: { path: { account_id: accountId, event_id: eventId } } },
      ))
    } catch (err) {
      perfMark('timeline:refresh-event:failed', {
        stage: 'reconcile-echo',
        error: err instanceof Error ? err.name : typeof err,
      })
      return
    }
    if (data === undefined) {
      return
    }
    // If the live frame already appended the confirmed event (its `confirmsEcho`
    // match can miss — e.g. the echo's sender was '' because rooms hadn't loaded
    // when the send was made), replacing the echo would put the same event_id in
    // the slice twice. Drop the echo instead (WCR-07).
    if (disposed) return
    retireOutbox(ticket)
    const confirmed = withKeyReport(data.data)
    noteArrivals([confirmed])
    const alreadyAppended = events.value.some(
      (event) => event.event_id === confirmed.event_id,
    )
    if (alreadyAppended) {
      events.value = dropEchoes(
        events.value,
        (event) => event.event_id === localId,
      )
      return
    }
    events.value = placePortalEvents(
      events.value.map((event) => {
        if (event.event_id !== localId) {
          return event
        }
        // The confirmed event renders from the media proxy, so the echo's local
        // blob is retired as it is replaced.
        revokePreview(event)
        return confirmed
      }),
    )
  }

  async function send(
    body: string,
    options: SendOptions = {},
  ): Promise<boolean> {
    const targetThread = options.threadRoot ?? threadRoot
    const localId = `local:${randomId()}`
    // Durable recovery owns its outcomes. A matching live echo is never proof
    // of its delivery, nor may the ordinary echo Retry bypass its unknown gate.
    if (options.progress === undefined)
      events.value = [
        ...events.value,
        buildLocalEcho(localId, body, options, options.senderId),
      ]

    const run = async () => {
      if (
        options.progress === undefined &&
        (outbox?.enabled.peek() === true ||
          options.outboxTicket !== undefined) &&
        !(await coverSends([
          {
            localId,
            entry: { ...outboxFields(localId, body, options), kind: 'text' },
            ticket: options.outboxTicket,
          },
        ]))
      )
        return false

      const ticket = echoOf(localId)?.outboxTicket
      const receipted =
        ticket === undefined
          ? false
          : await prepareOutboxMessage(localId, options.requireReceipt)
      if (receipted === null) return false
      const progress = options.progress ?? sendProgress(localId, receipted)
      if (ticket !== undefined && receipted)
        patchEcho(localId, { checkReceipt: true })
      const result = await attemptMutation(async () => {
        const previews =
          options.linkPreviews === undefined
            ? options.urlPreviews
            : await stagePreviews(options.linkPreviews)
        const path = { account_id: accountId, room_id: roomId }
        const message = {
          ...formattedParts(body, options.formattedBody),
          reply_to: options.replyTo ?? null,
          thread_root: targetThread ?? null,
          ...(previews === undefined ? {} : { url_previews: previews }),
        }
        return ticket !== undefined && receipted
          ? api.POST(
              '/v1/accounts/{account_id}/rooms/{room_id}/send-status/{txn_id}',
              {
                params: { path: { ...path, txn_id: ticket.id } },
                body: { kind: 'text', message },
              },
            )
          : api.POST('/v1/accounts/{account_id}/rooms/{room_id}/send', {
              params: { path },
              body: message,
            })
      }, progress)

      if (!result.ok) {
        if (receipted && result.missingRoute)
          await clearMissingReceiptRoute(localId)
        if (
          result.trustFailure !== undefined &&
          options.onTrustFailure !== undefined
        ) {
          // Native shares have their own draft and delivery state. Route
          // their trust retry through that state, without a second retry button.
          retractGuess(localId)
          events.value = dropEchoes(
            events.value,
            (event) => event.event_id === localId,
          )
          reportFailure(result)
          options.onTrustFailure(result.trustFailure)
          return false
        }
        if (options.progress !== undefined) {
          reportFailure(result)
          return false
        }
        const previewsRejected =
          (options.linkPreviews !== undefined ||
            (options.urlPreviews?.length ?? 0) > 0) &&
          isPreviewRejection(result.status, result.code)
        if (previewsRejected && ticket !== undefined) {
          await outbox
            ?.replace(ticket, (entry) =>
              entry.phase === 'failed' ? { ...entry, previews: [] } : undefined,
            )
            .catch(() => {})
        }
        return settleUnsentEcho(localId, result, options.mayHaveSent, {
          trustFailure: result.trustFailure,
          previewsRejected,
        })
      }
      await reconcileEcho(localId, result)
      return true
    }
    return outbox?.enabled.peek() === true &&
      options.outboxTicket === undefined &&
      options.progress === undefined
      ? outbox.withAttempt(localId.slice('local:'.length), run)
      : run()
  }

  async function sendSticker(
    sticker: StickerSend,
    options: SendOptions = {},
  ): Promise<boolean> {
    const localId = `local:${randomId()}`
    const echo = buildLocalEcho(
      localId,
      sticker.body,
      options,
      options.senderId,
    )
    events.value = [
      ...events.value,
      {
        ...echo,
        type: 'm.sticker',
        content: {
          body: sticker.body,
          url: sticker.url,
          info: sticker.info ?? {},
        },
        localEcho: { ...echo.localEcho!, sticker },
      } as unknown as TimelineEvent,
    ]
    const run = async () => {
      if (
        (outbox?.enabled.peek() === true ||
          options.outboxTicket !== undefined) &&
        !(await coverSends([
          {
            localId,
            entry: {
              ...outboxFields(localId, sticker.body, options),
              kind: 'sticker',
              sticker: { url: sticker.url, info: sticker.info },
            },
            ticket: options.outboxTicket,
          },
        ]))
      )
        return false
      const ticket = echoOf(localId)?.outboxTicket
      const receipted =
        ticket === undefined
          ? false
          : await prepareOutboxMessage(localId, options.requireReceipt)
      if (receipted === null) return false
      if (ticket !== undefined && receipted)
        patchEcho(localId, { checkReceipt: true })
      const path = { account_id: accountId, room_id: roomId }
      const message = {
        ...sticker,
        reply_to: options.replyTo ?? null,
        thread_root: options.threadRoot ?? threadRoot ?? null,
      }
      const result = await attemptMutation(
        () =>
          ticket !== undefined && receipted
            ? api.POST(
                '/v1/accounts/{account_id}/rooms/{room_id}/send-status/{txn_id}',
                {
                  params: { path: { ...path, txn_id: ticket.id } },
                  body: { kind: 'sticker', message },
                },
              )
            : api.POST(
                '/v1/accounts/{account_id}/rooms/{room_id}/send-sticker',
                {
                  params: { path },
                  body: message,
                },
              ),
        sendProgress(localId, receipted),
      )
      if (!result.ok) {
        if (receipted && result.missingRoute)
          await clearMissingReceiptRoute(localId)
        return settleUnsentEcho(localId, result, options.mayHaveSent, {
          trustFailure: result.trustFailure,
        })
      }
      await reconcileEcho(localId, result)
      return true
    }
    return outbox?.enabled.peek() === true && options.outboxTicket === undefined
      ? outbox.withAttempt(localId.slice('local:'.length), run)
      : run()
  }

  type MediaSendOptions = {
    outboxTicket?: OutboxTicket
    caption?: string
    formattedBody?: string | null
    replyTo?: string
    threadRoot?: string
    senderId?: string
    mayHaveSent?: SendStart
    /** What a retry carries from its failed echo. */
    retry?: { kind: UploadKind; plan: MediaSendPlan; began: SendStart }
  }

  /** ADR 0142 § 4's additions to a `send-media` body. */
  type MediaExtras = {
    info?: SendMediaInfo | null
    thumbnailUploadId?: string
    txnId?: string
  }

  async function sendStagedMedia(
    uploadId: string,
    caption: string,
    options: SendOptions = {},
  ): Promise<boolean> {
    const result = await dispatchMedia(uploadId, caption, options)
    if (result.ok) await refreshEvent(result.eventId)
    else {
      reportFailure(result)
      if (result.trustFailure !== undefined)
        options.onTrustFailure?.(result.trustFailure)
    }
    return result.ok
  }

  function dispatchMedia(
    uploadId: string,
    caption: string | undefined,
    options: SendOptions,
    extras: MediaExtras = {},
  ) {
    return attemptMutation(
      () =>
        api.POST('/v1/accounts/{account_id}/rooms/{room_id}/send-media', {
          params: { path: { account_id: accountId, room_id: roomId } },
          body: {
            upload_id: uploadId,
            caption: caption ?? null,
            ...(caption !== undefined && options.formattedBody
              ? {
                  format: 'org.matrix.custom.html',
                  formatted_body: options.formattedBody,
                }
              : {}),
            reply_to: options.replyTo ?? null,
            thread_root: options.threadRoot ?? threadRoot ?? null,
            ...(options.urlPreviews === undefined
              ? {}
              : { url_previews: options.urlPreviews }),
            ...(extras.info == null ? {} : { info: extras.info }),
            ...(extras.thumbnailUploadId === undefined
              ? {}
              : { thumbnail_upload_id: extras.thumbnailUploadId }),
            ...(extras.txnId === undefined ? {} : { txn_id: extras.txnId }),
          },
        }),
      options.progress,
    )
  }

  /** Record an echo's upload progress, or forget it once the upload ended. */
  function noteUploadProgress(localId: string, percent: number | null) {
    const current = uploadProgress.peek()
    if ((current.get(localId) ?? null) === percent) return
    // The whole file as the first report measures nothing: the shell makes it
    // before a small body has left the device (ADR 0150 § 3).
    if (percent === 100 && !current.has(localId)) return
    const next = new Map(current)
    if (percent === null) next.delete(localId)
    else next.set(localId, percent)
    uploadProgress.value = next
  }

  /** Update a media echo's plan in place. */
  function patchMediaPlan(localId: string, patch: Partial<MediaSendPlan>) {
    const echoMedia = echoMediaOf(localId)
    if (echoMedia === undefined) return
    patchEcho(localId, {
      media: { ...echoMedia, plan: { ...echoMedia.plan, ...patch } },
    })
  }

  /** The media on an echo in the slice, or on one an event has replaced. */
  function echoMediaOf(localId: string) {
    return (echoOf(localId) ?? guesses.get(localId)?.echo.localEcho)?.media
  }

  /**
   * Stage a probe's thumbnail as an `image` upload (ADR 0142 § 7), or `null`
   * when the probe made none.
   */
  async function stagePoster(
    probe: Promise<MediaProbe | null>,
  ): Promise<UploadResult | null> {
    const poster = (await probe)?.poster ?? null
    if (poster === null) return null
    const type = poster.type || 'image/jpeg'
    return media.upload(
      accountId,
      new File(
        [poster],
        type === 'image/png' ? 'thumbnail.png' : 'thumbnail.jpg',
        { type },
      ),
      'image',
    )
  }

  /**
   * Push the local echo for a media send and return its id, without starting
   * the upload.
   *
   * Split out so a batch can push *every* echo synchronously before any bytes
   * move: the gallery then appears complete the instant the user hits send,
   * rather than growing a row at a time as uploads finish (ADR 0081).
   */
  function pushMediaEcho(
    file: File,
    options: MediaSendOptions,
    { localId, txnId }: { localId: string; txnId: string },
    batch?: { index: number; total: number },
  ): void {
    const { retry, ...sendOptions } = options
    const kind =
      retry?.kind ?? uploadKind(file, support?.mediaUploadKinds.peek() ?? null)
    const plan: MediaSendPlan = { ...retry?.plan, txnId }
    // The server sets the event body to the caption, or to the filename when
    // there is none — so an echo built with the same rule is what the confirming
    // live frame's `confirmsEcho` body match recognizes, for free.
    const filename = uploadedName(file)
    const body = options.caption ?? filename
    const previewUrl = kind === 'image' ? URL.createObjectURL(file) : null

    const echo = buildLocalEcho(
      localId,
      body,
      sendOptions,
      sendOptions.senderId,
    )
    events.value = [
      ...events.value,
      // Cast for the same reason `buildLocalEcho` does: the generated schema
      // types `content` as an opaque `Record<string, never>`.
      {
        ...echo,
        content: {
          msgtype: `m.${kind}`,
          body,
          filename,
          ...(options.formattedBody
            ? {
                format: 'org.matrix.custom.html',
                formatted_body: options.formattedBody,
              }
            : {}),
          // No `url`: no mxc exists until the upload lands. `EventBody` renders
          // this echo from `localEcho.media`, not through `parseMedia` (ADR
          // 0065) — an image with a non-mxc url is deliberately *not* media.
          info: { mimetype: file.type, size: file.size },
        },
        localEcho: {
          ...echo.localEcho!,
          // Once a request has gone out, the server may join this retry to the
          // event that one made, which can be here already.
          ...(plan.sent !== undefined && retry !== undefined
            ? { began: retry.began }
            : {}),
          media: { file, kind, previewUrl, plan },
          ...(batch === undefined ? {} : { batch }),
        },
      } as unknown as TimelineEvent,
    ]
  }

  /**
   * Upload the bytes for an echo already in the slice, and send the event.
   *
   * A file the server cannot inspect itself is probed for its `info` and a
   * thumbnail ([`sendProbe`], ADR 0142 § 7) while its bytes upload, so on
   * any upload of more than a few seconds the probe adds no time. Only
   * against a server that applies what it finds (`send_media_thumbnails`); a
   * failed probe or thumbnail upload sends the media without them.
   */
  async function completeMediaSend(
    localId: string,
    file: File,
    options: MediaSendOptions,
  ): Promise<boolean> {
    if (disposed) return false
    const echoMedia = echoMediaOf(localId)
    const kind = echoMedia?.kind ?? uploadKind(file)
    let plan = echoMedia?.plan ?? { txnId: randomId() }
    const sent = plan.sent
    const enriched = support?.sendMediaThumbnails.peek() === true
    if (plan.probe === undefined && sent === undefined && enriched) {
      const probe = sendProbe(file, kind)
      if (probe !== null) {
        plan = { ...plan, probe }
        patchMediaPlan(localId, { probe })
      }
    }
    const probe = plan.probe ?? Promise.resolve(null)
    // A retry after a request went out sends what that request sent, so the
    // server recognises it (`MediaSendPlan`).
    const poster =
      sent === undefined || sent.thumbnail
        ? stagePoster(probe)
        : Promise.resolve(null)
    if (sent?.thumbnail === true) {
      // Without the poster this retry would differ from the request the
      // server may remember, and be answered 409 on every attempt. So it
      // fails here, before the original is uploaded again, and the next
      // Retry tries the poster again. A fresh upload id is fine: the server
      // compares whether a thumbnail is sent, not which.
      const staged = await poster
      if (staged === null || !staged.ok) {
        if (options.mayHaveSent !== undefined && landedAnyway(localId))
          return true
        error.value =
          staged === null ? 'Upload failed' : uploadFailureMessage(staged.error)
        failEcho(localId, { uploadStalled: staged?.error.kind === 'stalled' })
        return false
      }
    }

    const staged = await media
      .upload(accountId, file, kind, (sentBytes, total) =>
        noteUploadProgress(localId, Math.floor((sentBytes / total) * 100)),
      )
      .finally(() => noteUploadProgress(localId, null))
    if (!staged.ok) {
      if (options.mayHaveSent !== undefined && landedAnyway(localId))
        return true
      error.value = uploadFailureMessage(staged.error)
      failEcho(localId, { uploadStalled: staged.error.kind === 'stalled' })
      return false
    }

    const info = sent === undefined ? ((await probe)?.info ?? null) : sent.info
    const posterStaged = await poster
    if (disposed) return false
    const thumbnailUploadId = posterStaged?.ok
      ? posterStaged.uploadId
      : undefined
    patchMediaPlan(localId, {
      sent: { info, thumbnail: thumbnailUploadId !== undefined },
    })
    const ticket = echoOf(localId)?.outboxTicket
    if (ticket !== undefined) patchEcho(localId, { checkReceipt: true })
    const result = await dispatchMedia(
      staged.uploadId,
      options.caption,
      { ...options, progress: sendProgress(localId, false) },
      {
        info,
        thumbnailUploadId,
        txnId: plan.txnId,
      },
    )

    if (!result.ok) {
      // A `400` sent nothing and is not remembered, and an `info` or poster
      // the server refused would be refused again, so Retry sends the media
      // bare (ADR 0142 § 4: a thumbnail never costs a send).
      if (
        result.status === 400 &&
        (info !== null || thumbnailUploadId !== undefined)
      )
        patchMediaPlan(localId, { sent: { info: null, thumbnail: false } })
      return settleUnsentEcho(localId, result, options.mayHaveSent, {
        trustFailure: result.trustFailure,
      })
    }
    await reconcileEcho(localId, result)
    return true
  }

  async function sendMedia(
    file: File,
    options: MediaSendOptions = {},
  ): Promise<boolean> {
    return sendMediaBatch([file], options)
  }

  /**
   * Send several files as one gesture (ADR 0081).
   *
   * Every echo is pushed first and synchronously, so the run appears as one
   * gallery immediately. The uploads then run **sequentially** — not a
   * simplification but the only thing that preserves order, because the server
   * assigns it at send time and Matrix carries no album marker (#130).
   *
   * Each file fails independently: a failed echo keeps its retry affordance
   * and, being failed, drops out of its gallery into a full row where that
   * affordance is visible.
   */
  async function sendMediaBatch(
    files: readonly File[],
    options: MediaSendOptions = {},
  ): Promise<boolean> {
    if (files.length === 0) {
      return true
    }
    const jobs = files.map((file, index) => {
      const id = randomId()
      const retry = index === 0 ? options.retry : undefined
      return {
        file,
        // Caption and replyTo belong to the first image only. The thread
        // applies to the whole batch (ADR 0081). A retry is one file.
        options: {
          ...options,
          caption: index === 0 ? options.caption : undefined,
          formattedBody: index === 0 ? options.formattedBody : undefined,
          replyTo: index === 0 ? options.replyTo : undefined,
          retry,
        },
        localId: `local:${id}`,
        // Keep the original transaction when a retry first becomes durable.
        txnId: options.outboxTicket?.id ?? retry?.plan.txnId ?? id,
        release: undefined as (() => void) | undefined,
      }
    })
    for (const [index, job] of jobs.entries()) {
      pushMediaEcho(
        job.file,
        job.options,
        job,
        files.length > 1 ? { index, total: files.length } : undefined,
      )
    }

    const run = async () => {
      if (
        (outbox?.enabled.peek() === true ||
          options.outboxTicket !== undefined) &&
        !(await coverSends(
          jobs.map(({ localId, file, options, txnId }) => ({
            localId,
            entry: {
              ...outboxFields(
                localId,
                options.caption ?? uploadedName(file),
                options,
              ),
              id: txnId,
              kind: 'file',
              filename: uploadedName(file),
              caption: options.caption,
            },
            ticket: options.outboxTicket,
          })),
        ))
      )
        return false

      let failures = 0
      let unknown = 0
      for (const job of jobs) {
        const ok = await completeMediaSend(
          job.localId,
          job.file,
          job.options,
        ).finally(() => {
          job.release?.()
          job.release = undefined
        })
        if (!ok) {
          // An unknown outcome is not a failure to count: its own row says so.
          if (echoOf(job.localId)?.status === 'unknown') unknown += 1
          else failures += 1
        }
      }
      if (failures > 0 && files.length > 1) {
        // One error slot, so say how much of the batch it covers.
        error.value = `${failures} of ${files.length} files failed to send`
      }
      return failures + unknown === 0
    }
    if (
      outbox === undefined ||
      !outbox.enabled.peek() ||
      options.outboxTicket !== undefined
    )
      return run()
    try {
      // Save the whole batch before starting any upload. Each job carries
      // its lock only until that job settles, so its Retry can start at once.
      for (const job of jobs) {
        const release = await outbox.acquireAttempt(job.txnId)
        if (release === null) return false
        job.release = release
      }
      return await run()
    } finally {
      for (const job of jobs) job.release?.()
    }
  }

  function sendReaction(
    eventId: string,
    key: string,
    shortcode: string | null,
  ): Promise<boolean> {
    const target = JSON.stringify([accountId, roomId, eventId, key])
    let batches = reactionFlights.get(api)
    if (batches === undefined) {
      batches = new Map()
      reactionFlights.set(api, batches)
    }
    const flights = batches
    let flight = flights.get(target)
    const joined = flight !== undefined
    if (flight === undefined) {
      // Register before dispatch changes any reactive state. The initiating
      // timeline owns failure and retry, and each view refreshes on success.
      flight = {
        sent: Promise.resolve().then(() =>
          dispatchReaction(eventId, key, shortcode),
        ),
        views: new Map(),
      }
      flights.set(target, flight)
    }

    const { sent, views } = flight
    const existing = views.get(reactionTrustFailure)
    if (existing !== undefined) return existing

    const attempt = ++reactionAttempt
    const done = sent
      .then(async (result) => {
        if (result.ok) {
          await confirmReaction(eventId, key)
          return true
        }
        if (result.trustFailure !== undefined && attempt === reactionAttempt) {
          if (joined) {
            error.value = 'Reaction blocked by a verification problem.'
          } else {
            const refused: ReactionTrustFailure = {
              eventId,
              key,
              failure: result.trustFailure,
              retry: () =>
                reactionTrustFailure.peek() === refused
                  ? sendReaction(eventId, key, shortcode)
                  : Promise.resolve(false),
            }
            reactionTrustFailure.value = refused
          }
        }
        return false
      })
      .finally(() => {
        views.delete(reactionTrustFailure)
        // Keep the send registered until each view has reconciled its tally.
        if (views.size === 0) flights.delete(target)
      })
    views.set(reactionTrustFailure, done)
    reactionTrustFailure.value = null
    return done
  }

  function dispatchReaction(
    eventId: string,
    key: string,
    shortcode: string | null,
  ) {
    return mutateWithResult(() =>
      api.POST(
        '/v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}/reactions',
        {
          params: {
            path: { account_id: accountId, room_id: roomId, event_id: eventId },
          },
          body: { key, ...(shortcode === null ? {} : { shortcode }) },
        },
      ),
    )
  }

  async function confirmReaction(eventId: string, key: string) {
    const refused = reactionTrustFailure.peek()
    if (refused?.eventId === eventId && refused.key === key)
      reactionTrustFailure.value = null
    await refreshEvent(eventId)
  }

  let stopWatchingGrant: (() => void) | undefined

  function watchOutboxGrant(): () => void {
    const durable = outbox
    if (durable === undefined || disposed) return () => {}
    stopWatchingGrant?.()
    const unsubscribe = durable.onGrantChange(() => {
      const restored = new Set<string>()
      const uncertain = new Set<string>()
      for (const { event_id: localId, localEcho } of events.peek()) {
        if (
          localEcho?.outboxTicket === undefined ||
          !durable.recoveryRevoked(localEcho.outboxTicket)
        )
          continue
        if (localEcho.restoredFromOutbox) {
          restored.add(localId)
        } else if (localEcho.status !== 'pending') {
          // In-flight sends still need their transaction until they settle.
          detachRevokedTicket(localId)
          if (localEcho.status === 'unknown') uncertain.add(localId)
        }
      }
      if (restored.size > 0)
        events.value = dropEchoes(events.peek(), (e) =>
          restored.has(e.event_id),
        )
      if (uncertain.size === 0) return

      // A live frame may already be in the slice from when the ticket still
      // fenced this echo. Apply the usual in-memory matching rule to the
      // newly detached echoes before offering a retry.
      const list = events.peek()
      const confirmed = list.filter((e) => e.localEcho === undefined)
      const detached = list.filter((e) => uncertain.has(e.event_id))
      const remaining = dropConfirmedEchoes(detached, confirmed)
      const remainingIds = new Set(remaining.map((e) => e.event_id))
      if (remaining.length !== detached.length)
        events.value = list.filter(
          (e) => !uncertain.has(e.event_id) || remainingIds.has(e.event_id),
        )
      for (const localId of remainingIds) resumeLiveEchoGrace(localId)
    })
    const stop = () => {
      unsubscribe()
      if (stopWatchingGrant === stop) stopWatchingGrant = undefined
    }
    stopWatchingGrant = stop
    return stop
  }

  return {
    events: computed(() => events.value),
    loading: computed(() => loading.value),
    loadingOlder: computed(() => loadingOlder.value),
    loadingNewer: computed(() => loadingNewer.value),
    atStart: computed(() => reachedStart.value),
    atEnd: computed(() => reachedEnd.value),
    uploadProgress: computed(() => uploadProgress.value),
    error,
    replyTargets: computed(() => replyTargets.value),

    // First load replaces (nothing to merge); a reload over an existing
    // slice — the reconnect gap-fill — merges instead (WCR-05).
    // `atEnd` flips inside the load's success path, never eagerly — a failed
    // head fetch must leave a jumped-back slice marked as history.
    loadLatest: function loadLatest(recovery): Promise<HeadLoadOutcome> {
      void refreshOutbox()
      // A head replacement would supersede a cold jump. Let the jump win,
      // but still repair a missed head if it fails and we stayed here.
      if (recovery && pendingJump && parkedGeneration === sliceGeneration) {
        const generation = sliceGeneration
        return pendingJump.then((outcome) => {
          if (generation !== sliceGeneration || recovery.signal.aborted)
            return 'superseded'
          if (outcome === 'failed') return loadLatest(recovery)
          // The jump's page may be from before the reconnect.
          rereadHeldPolls()
          return 'declined'
        })
      }
      // When the load began, so the readout can tell a settle from an
      // abandoned open of this room apart from one belonging to the current
      // open: this store outlives the page, and nothing aborts its fetch.
      const startedAt = performance.now()
      // Filled only by a gap-fill merge: how many head rows the slice did not
      // already hold, i.e. what the live feed missed while the room was away.
      const report: FoldReport = { added: null, replaced: false }
      const load =
        events.value.length === 0
          ? replaceSlice({}, recovery)
          : refreshHead(report, recovery)
      // The room-open readout needs the outcome, because `timeline:fetch:end`
      // only says the request came back, not whether its page was applied.
      // Marked beside the returned promise rather than chained into it: an
      // extra microtask before callers resolve is the perturbation
      // `fetchPage`'s comment warns about.
      load.then(
        (outcome) =>
          perfMark('timeline:head:settled', {
            roomId,
            thread: threadRoot !== undefined,
            outcome,
            startedAt,
            added: report.added,
            replaced: report.replaced,
          }),
        // Defensive: neither loader rejects today (both resolve `'failed'`),
        // but this chain is discarded, so a future rejection must not surface
        // as an unhandled one.
        () => {},
      )
      return load
    },
    jumpTo: (atTs: number, recovery) => {
      // The page at `atTs` ends somewhere in history. Pessimistic on purpose:
      // a jump near the present costs one `loadNewer` that comes back empty
      // and flips this back, which is cheaper than ever faking contiguity.
      reachedEnd.value = false
      return trackJump(replaceSlice({ at_ts: atTs }, recovery))
    },
    jumpToDate: async (
      startTs: number,
      endTs: number,
      anchor?: (event: EventDto) => boolean,
    ) => {
      reachedEnd.value = false
      await trackJump(replaceSliceForDate(startTs, endTs, anchor))
    },
    loadNewer,

    ingestLive,
    holdsPoll,
    applyPoll,
    takeLiveAppended() {
      const appended = liveAppended
      liveAppended = 0
      return appended
    },

    threadRoot,
    reactionTrustFailure,
    send,
    sendStagedMedia,
    sendMedia,
    sendSticker,
    sendMediaBatch,

    async retrySend(localId) {
      const failed = events.value.find((event) => event.event_id === localId)
      const echo = failed?.localEcho
      const senderId = failed?.sender
      if (
        echo === undefined ||
        echo.status === 'pending' ||
        echo.missingFile !== undefined ||
        (echo.status === 'unknown' && echo.outboxTicket !== undefined)
      ) {
        return false
      }
      const { body, media: failedMedia, sticker, previewsRejected } = echo
      // A rejection for the previews retries the text with the "no previews"
      // marker (ADR 0132 § 6). `[]` passed the composer's size check whenever
      // the rejected cards did, since fewer previews are never larger.
      const run = async () => {
        const ticket =
          echo.outboxTicket === undefined
            ? undefined
            : await claimRetry(localId, echo)
        if (ticket === null) return false
        const options: SendOptions = {
          ...echo.options,
          outboxTicket: ticket,
          requireReceipt: echo.checkReceipt === true,
          ...(previewsRejected && { linkPreviews: [], urlPreviews: [] }),
          ...(echo.mayHaveSent && {
            mayHaveSent: echo.began,
          }),
        }
        // Drops the old echo (and its preview url); the retry builds a fresh one.
        events.value = dropEchoes(
          events.value,
          (event) => event.event_id === localId,
        )
        if (sticker !== undefined)
          return sendSticker(sticker, { ...options, senderId })
        return failedMedia === undefined
          ? send(body, { ...options, senderId })
          : // The retained `File` is re-uploaded — a failed send never costs the
            // user the file they picked.
            sendMedia(failedMedia.file, {
              ...options,
              // Invert the echo's `caption ?? filename` body rule. A caption that
              // *was* the filename round-trips as "no caption" unless formatted
              // HTML must be preserved alongside it.
              caption:
                body === uploadedName(failedMedia.file) &&
                options.formattedBody == null
                  ? undefined
                  : body,
              senderId,
              // The same id, kind and probe, so the server can join this retry
              // to a send that in fact went through (ADR 0142 § 4).
              retry: {
                kind: failedMedia.kind,
                plan: failedMedia.plan,
                began: echo.began,
              },
            })
      }
      const ticket = echo.outboxTicket
      return ticket !== undefined && outbox !== undefined
        ? outbox.withAttempt(ticket.id, run)
        : run()
    },

    async retryAttachment(localId, file) {
      const echo = echoOf(localId)
      const missingFile = echo?.missingFile
      if (missingFile === undefined || echo?.status !== 'failed') return false
      const run = async () => {
        const ticket = await claimRetry(localId, echo, file)
        if (ticket === null) return false
        const senderId = events
          .peek()
          .find((event) => event.event_id === localId)?.sender
        events.value = dropEchoes(
          events.peek(),
          (event) => event.event_id === localId,
        )
        return sendMedia(file, {
          ...echo.options,
          senderId,
          caption: missingFile.caption,
          outboxTicket: ticket,
        })
      }
      const ticket = echo.outboxTicket
      return ticket !== undefined && outbox !== undefined
        ? outbox.withAttempt(ticket.id, run)
        : run()
    },

    watchOutboxGrant,
    refreshOutbox,

    discardSend(localId) {
      const ticket = echoOf(localId)?.outboxTicket
      if (ticket !== undefined) {
        void outbox?.remove(ticket).then(
          () => {
            events.value = dropEchoes(
              events.peek(),
              (event) => event.event_id === localId,
            )
          },
          () => {
            patchEcho(localId, {
              outboxError: 'Could not discard the saved send. Try again.',
            })
          },
        )
        return
      }
      events.value = dropEchoes(
        events.value,
        (event) => event.event_id === localId,
      )
    },

    resumeAtHead() {
      // Discard results from requests issued against the parked cursor. Park
      // *at* the generation they carry, then bump past it: the head load that
      // follows is issued at the bumped value, and parking there too left
      // `foldHead` unable to clear a `loading` raised by a jump that will never
      // apply (PR #389 review).
      parkedGeneration = sliceGeneration
      sliceGeneration += 1
      events.value = events.value.filter(
        (event) => event.localEcho !== undefined,
      )
      nextCursor.value = null
      // Cursor-unknown: only a settled load may claim the room's start.
      reachedStart.value = false
      // A slice of nothing but echoes ends at the tail by construction, which
      // is what lets the following `refreshHead` replace rather than refuse.
      reachedEnd.value = true
    },

    dispose() {
      disposed = true
      stopWatchingGrant?.()
      clearTimeout(receiptTimer)
      reactionAttempt++
      reactionTrustFailure.value = null
      events.value = dropEchoes(
        events.value,
        (event) => event.localEcho !== undefined,
      )
    },

    async edit(eventId, body, options = {}) {
      const previews = options.linkPreviews
      const result = await mutateWithResult(async () => {
        const urlPreviews =
          previews === undefined
            ? undefined
            : wireEditPreviews(
                previews,
                await stagePreviews(
                  previews.flatMap((p) =>
                    p.kind === 'new' ? [p.preview] : [],
                  ),
                ).then((staged) =>
                  staged.map((p) => p.image_upload_id ?? null),
                ),
              )
        return api.PUT(
          '/v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}',
          {
            params: {
              path: {
                account_id: accountId,
                room_id: roomId,
                event_id: eventId,
              },
            },
            body: {
              ...formattedParts(body, options.formattedBody),
              ...(urlPreviews !== undefined && { url_previews: urlPreviews }),
            },
          },
        )
      })
      if (!result.ok) {
        if (result.trustFailure !== undefined)
          options.onTrustFailure?.(result.trustFailure)
        if (previews !== undefined) {
          if (result.status === 409 && result.code === 'previews_changed')
            options.onPreviewFailure?.('changed', await refreshEvent(eventId))
          // Only a new card can be what the server refused: with `keep`
          // entries alone, a 404 or 400 is the event or the text, and the
          // failure is reported as any other edit's is.
          else if (
            previews.some((p) => p.kind === 'new') &&
            isPreviewRejection(result.status, result.code)
          )
            options.onPreviewFailure?.('rejected')
        }
        return false
      }
      await refreshEvent(eventId)
      return true
    },

    async redact(eventId) {
      const ok = await mutate(() =>
        api.DELETE(
          '/v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}',
          {
            params: {
              path: {
                account_id: accountId,
                room_id: roomId,
                event_id: eventId,
              },
            },
          },
        ),
      )
      if (ok) {
        await refreshEvent(eventId)
      }
      return ok
    },

    async toggleReaction(event, key, shortcode) {
      const mine = event.reactions?.[key]
      const name =
        customReactionMxc(key) === null
          ? null
          : reactionShortcode(shortcode ?? mine?.shortcode)
      const myReactionId =
        mine?.me === true ? mine.my_event_ids?.[0] : undefined
      if (myReactionId === undefined)
        return sendReaction(event.event_id, key, name)

      reactionAttempt++
      reactionTrustFailure.value = null
      // The raw m.reaction rows are collapsed out of the timeline, so the
      // existing reaction event id is the only handle for withdrawing it.
      const ok = await mutate(() =>
        api.DELETE(
          '/v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}',
          {
            params: {
              path: {
                account_id: accountId,
                room_id: roomId,
                event_id: myReactionId,
              },
            },
          },
        ),
      )
      if (ok) await refreshEvent(event.event_id)
      return ok
    },

    async loadOlder(options) {
      const cursor = nextCursor.value
      if (cursor === null || loadingOlder.value) {
        return false
      }
      const mayTrim = options?.mayTrim
      const grow = options?.refusal === 'grow'
      const refused = (incoming: number): boolean => {
        if (mayTrim === undefined) return false
        const dropped = trimmedBy(incoming)
        return dropped.length > 0 && !mayTrim(dropped)
      }
      // A full page is the most the server can return, so checking against
      // it here saves the fetch. The check after the fetch is the one that
      // counts: live rows can land while the page is in flight.
      if (!grow && refused(PAGE_LIMIT)) {
        perfMark('timeline:older:kept-tail', {
          roomId,
          loaded: events.value.length,
          fetched: false,
        })
        return false
      }
      loadingOlder.value = true
      const generation = sliceGeneration
      try {
        const page = await fetchPage({ cursor })
        // A slice replacement while this page was in flight means the cursor
        // it was fetched against no longer describes the loaded slice —
        // prepending would splice unrelated history in. Drop it (WCR-03).
        if (page === null || generation !== sliceGeneration) {
          return false
        }
        const keep = refused(page.events.length)
        if (keep && !grow) {
          // Dropped whole. Prepending only part of it would leave the cursor
          // pointing past rows the slice never held.
          perfMark('timeline:older:kept-tail', {
            roomId,
            loaded: events.value.length,
            fetched: true,
          })
          return false
        }
        const merged = [...page.events, ...events.value]
        const retained = trimRetainedTail(
          merged,
          keep ? GROWN_EVENT_LIMIT : RETAINED_EVENT_LIMIT,
        )
        if (keep) {
          perfMark('timeline:older:grew', {
            roomId,
            loaded: merged.length,
            trimmed: merged.length - retained.length,
          })
        }
        if (retained.length !== merged.length) {
          // The slice no longer runs to the room's tail. That is exactly the
          // state a date jump creates, so the machinery for it already
          // exists: `ingestLive` stops appending the present onto the past,
          // the bottom sentinel appears, and `loadNewer` walks forward when
          // the reader comes back down.
          reachedEnd.value = false
        }
        events.value = retained
        nextCursor.value = page.next
        reachedStart.value = page.next === null
        resolveReplyTargets(page.events)
        // The cursor moved, whether or not the page carried anything this
        // view will draw.
        return true
      } finally {
        // `finally`, so a throw between here and the fetch cannot strand the
        // flag: a latched `loadingOlder` makes every later page a no-op.
        loadingOlder.value = false
      }
    },
  }
}
