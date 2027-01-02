import {
  lookupImageShortcode,
  inlineImageShortcode,
  standaloneStickerShortcode,
  type CustomEmoji,
} from '../emoji-packs'
import { resolveEmojiShortcode } from '../emoji'
import {
  parseInlineEmoji,
  rebaseInlineEmoji,
  formatInlineEmoji,
  inlineEmojiDraftFits,
  MAX_INLINE_EMOJI,
  type InlineEmojiReference,
} from '../inline-emoji'
import { EmojiPicker } from './EmojiPicker'
import type { JSX } from 'preact'
import { useImagePackCompletions } from './use-image-pack-completions'
import { ReactionContent } from './ReactionContent'
import { ComposerTools } from './ComposerTools'
import type { StickerPickerOptions } from './StickerPicker'
import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks'
import {
  createComposerLinkPreviews,
  type LinkPreviewCache,
  type PreviewSources,
} from '../composer-link-previews'
import type { EditPreviewDraft, EditPreviewSeed } from '../edit-link-previews'
import { ComposerLinkPreviews } from './ComposerLinkPreviews'
import {
  SendTrustRecovery,
  type SendTrustRecoveryProps,
} from './SendTrustRecovery'
import { lowercaseLinkSchemes } from '../html/linkify'
import { markdownCodeRanges } from '../markdown/markdown'
import { MESSAGE_TOUCH_HOLD_MS } from '../gestures'
import { SINGLE_PANE_QUERY, useMediaQuery } from '../layout'
import { needsCameraCaptureButtons } from '../platform'
import {
  canFallBackToClipboardImage,
  clipboardImageProblem,
  readClipboardImage,
  supportsNativeImagePaste,
} from '../platform/clipboard-image'
import { humanSize } from '../media/human-size'
import {
  applyFormatEdit,
  formatEdit,
  formatKindForEvent,
} from '../composer-formatting'
import {
  hasModifier,
  isApplePlatform,
  isPrimaryModifier,
  KEYS,
  keyAria,
} from '../shortcuts'
import {
  SLASH_COMMAND,
  SLASH_COMMANDS,
  canonicalSlashCommandName,
  type SlashCommandSpec,
} from '../slash-commands'
import { useBackDismiss } from '../back-dismiss'

export interface ComposerAutocompleteOption {
  value: string
  label: string
  description: string
  image?: CustomEmoji
}

type AutocompleteKind =
  'command' | 'room' | 'mention' | 'room-reference' | 'emoji'

function markdownLinkForSelection(
  label: string,
  pasted: string,
): string | null {
  const url = pasted.trim()
  if (url === '' || !isHttpUrl(url)) {
    return null
  }
  return `[${escapeMarkdownLinkLabel(label)}](${markdownLinkDestination(url)})`
}

function isHttpUrl(value: string): boolean {
  if (/\s/.test(value)) {
    return false
  }
  try {
    const parsed = new URL(value)
    return parsed.protocol === 'http:' || parsed.protocol === 'https:'
  } catch {
    return false
  }
}

function initialEmojiHistory(text: string, refs: InlineEmojiReference[]) {
  return { entries: [{ text, refs }], cursor: 0, textLength: text.length }
}

const COMPOSER_MIN_HEIGHT = 38
const COMPOSER_KEYBOARD_RESIZE_STEP = 24
const MOBILE_COMPOSER_MAX_LINES = 4
const WIDE_COMPOSER_MAX_LINES = 10
/** Share of the window height the wide composer may auto-grow to. */
const WIDE_COMPOSER_MAX_VIEWPORT = 0.4
/** From here two rows of buttons fit beside the field without raising it. */
const SEPARATE_TOOLS_LINES = 3
/** How long after a long press ends a click on the paperclip is still treated
 *  as that press's own release. */
const ATTACH_CLICK_GRACE_MS = 400

function cssPixelValue(value: string, fallback: number): number {
  const parsed = Number.parseFloat(value)
  return Number.isFinite(parsed) ? parsed : fallback
}

function escapeMarkdownLinkLabel(value: string): string {
  return value
    .replace(/\\/g, '\\\\')
    .replace(/\[/g, '\\[')
    .replace(/\]/g, '\\]')
}

/**
 * `url` as a Markdown link destination. A URL whose parentheses pair up, as
 * in `https://en.wikipedia.org/wiki/Four_Freedoms_(Rockwell)`, goes in as it
 * is: CommonMark allows balanced parentheses there, and the body then carries
 * the link as written, so `matchUrls` and the server find it for a preview.
 * Any other goes between angle brackets, where a parenthesis needs no escape
 * and the link still reads as written. A backslash escaping a parenthesis
 * would stay in the body and become part of the link the preview names.
 *
 * No backslash goes in at all, as a Markdown escape for one would stay in
 * the body in the same way. An http(s) URL's parser reads a backslash in the
 * path as a slash, so the parsed form names the same page; one left in the
 * query or fragment is percent-encoded, which a server decodes back.
 */
function markdownLinkDestination(url: string): string {
  const destination = url.includes('\\')
    ? new URL(url).href.replace(/\\/g, '%5C')
    : url
  if (!/[<>]/.test(destination) && balancedParentheses(destination)) {
    return destination
  }
  // `<` and `>` cannot appear inside the brackets, and a URL parser encodes
  // them this way in any case.
  const bracketed = destination.replace(/</g, '%3C').replace(/>/g, '%3E')
  return `<${bracketed}>`
}

function balancedParentheses(value: string): boolean {
  let depth = 0
  for (const char of value) {
    if (char === '(') depth += 1
    else if (char === ')' && --depth < 0) return false
  }
  return depth === 0
}

const ICON_STROKE = {
  fill: 'none',
  stroke: 'currentColor',
  'stroke-linecap': 'round',
  'stroke-linejoin': 'round',
  'stroke-width': '2',
} as const

function PaperclipIcon(): JSX.Element {
  return (
    <svg class="composer-attach-icon" viewBox="0 0 24 24" aria-hidden="true">
      <path
        d="M21.44 11.05 12.25 20.24a6 6 0 1 1-8.49-8.48l10.6-10.61a4 4 0 0 1 5.66 5.66L9.4 17.43a2 2 0 0 1-2.83-2.83l9.9-9.9"
        {...ICON_STROKE}
      />
    </svg>
  )
}

function CameraIcon(): JSX.Element {
  return (
    <svg class="composer-attach-icon" viewBox="0 0 24 24" aria-hidden="true">
      <path
        d="M23 19a2 2 0 0 1-2 2H3a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h4l2-3h6l2 3h4a2 2 0 0 1 2 2z"
        {...ICON_STROKE}
      />
      <circle cx="12" cy="13" r="4" {...ICON_STROKE} />
    </svg>
  )
}

function VideoIcon(): JSX.Element {
  return (
    <svg class="composer-attach-icon" viewBox="0 0 24 24" aria-hidden="true">
      <path d="m23 7-7 5 7 5V7z" {...ICON_STROKE} />
      <rect x="1" y="5" width="15" height="14" rx="2" ry="2" {...ICON_STROKE} />
    </svg>
  )
}

/**
 * Hand a file input's selection to `onAttach`, then clear it so choosing the
 * same file twice in a row still fires `change` the second time.
 */
function pickFiles(
  input: HTMLInputElement,
  onAttach: (files: FileList) => void,
): void {
  const picked = input.files
  if (picked !== null && picked.length > 0) {
    onAttach(picked)
  }
  input.value = ''
}

/** The previews a submitted message carries (ADR 0132 § 6). */
export interface SubmittedPreviews {
  draft: EditPreviewDraft
  /**
   * The user chose to send a message too long for its "no previews" marker,
   * though a link they discarded is in it.
   */
  allowUnmarked: boolean
}

/** What the composer needs to author link previews (ADR 0132). */
export interface ComposerLinkPreviewOptions {
  sources: PreviewSources
  cache: LinkPreviewCache
  /**
   * Whether this message, sent now, can carry its "no previews" marker. Asked
   * only when it holds a link the user discarded, which is the one case where
   * leaving the field out would expose a link without the user's choice.
   */
  markerFits(
    body: string,
    inlineEmoji: readonly InlineEmojiReference[] | undefined,
    draft: EditPreviewDraft,
  ): Promise<boolean>
  /**
   * The message this draft edits (ADR 0132 § 8): its cards, which edit mode
   * starts from, and the account their images load as. `hasField` says the
   * message has a preview field, whose "no previews" marker an edit too long
   * for it would lose, so the user is asked first.
   */
  edit?: { seed: EditPreviewSeed; accountId: string; hasField: boolean }
}

/**
 * The message composer (ADR 0046, M-W7): a plain textarea with
 * markdown-on-send (conversion happens in the timeline store). Enter sends,
 * Shift+Enter inserts a newline, Escape cancels the active reply/edit.
 *
 * Submitting clears the draft immediately rather than waiting on `onSubmit`'s
 * network round trip — the UI must never lock up while a send is in flight.
 * The store already renders the outcome (a pending/failed row with
 * retry/discard for sends, the top-level error banner for edit/redact), so
 * the composer doesn't need to hold the draft hostage to confirm it first.
 *
 * The parent owns the mode: a `banner` describes an in-progress reply or
 * edit with its cancel action; `initialValue` prefills an edit (parents
 * remount with `key` to reset).
 */
export function Composer({
  placeholder,
  ariaLabel = placeholder,
  status,
  banner,
  editTrustRecovery,
  initialValue = '',
  initialInlineEmoji = [],
  onSubmit,
  onCommand,
  roomCompletions,
  mentionCompletions,
  roomReferenceCompletions,
  emojiCompletions,
  onDraftChange,
  onEditLast,
  attachments,
  attachmentScope,
  onAttach,
  stickers,
  emoji,
  autoFocus = false,
  onFocus,
  focusRequest,
  height,
  onHeightChange,
  linkPreviews,
  onNewPoll,
}: {
  placeholder: string
  ariaLabel?: string
  status?: string
  editTrustRecovery?: Omit<SendTrustRecoveryProps, 'onRetry' | 'disabled'>
  banner?: {
    label: string
    excerpt: string
    /** A line below it, such as what saving an edit does to its previews. */
    note?: string
    onCancel: () => void
  }
  initialValue?: string
  initialInlineEmoji?: readonly InlineEmojiReference[]
  onSubmit(
    body: string,
    inlineEmoji?: readonly InlineEmojiReference[],
    previews?: SubmittedPreviews,
  ): Promise<boolean>
  /**
   * Intercepts submitted slash commands. Return true when the command was
   * handled and the composer should clear; false leaves the text in place.
   */
  onCommand?(body: string): boolean | Promise<boolean>
  roomCompletions?(query: string): ComposerAutocompleteOption[]
  mentionCompletions?(query: string): ComposerAutocompleteOption[]
  roomReferenceCompletions?(query: string): ComposerAutocompleteOption[]
  emojiCompletions?(query: string): ComposerAutocompleteOption[]
  /**
   * Called on every edit (and with `''` on send) so the parent can persist the
   * draft (M-W6 step 5b). The parent debounces the write; the composer just
   * reports keystrokes.
   */
  onDraftChange?(
    value: string,
    inlineEmoji?: readonly InlineEmojiReference[],
  ): void
  /**
   * `ArrowUp` on an empty composer, with no reply/edit already in progress
   * (ADR 0078). The parent decides which message that is, and whether one
   * exists at all — omit to disable, as the thread panel's composer does.
   */
  onEditLast?(): void
  /**
   * The file staged for a media send (ADR 0065), owned by the parent — the same
   * split as `banner`. Rendered as a chip above the field; the composer's text
   * becomes its caption on submit.
   */
  attachments?: {
    items: readonly { id: string; file: File; previewUrl: string | null }[]
    /** Files the caps refused — surfaced, never silently dropped. */
    skipped: number
    skippedReason: 'count' | 'size' | null
    /** The batch's own total, so the strip does not re-add the sizes. */
    totalBytes: number
    onRemove(id: string): void
  }
  /**
   * A file arrived from the picker or a paste. Omit to disable attaching, as
   * the edit-mode composer does — an edit replaces text, not media.
   */
  onAttach?(files: FileList | readonly File[]): void
  /** Scope of the attachment staging bucket. Enables native image paste. */
  attachmentScope?: string
  stickers?: StickerPickerOptions
  emoji?: Pick<
    StickerPickerOptions,
    'api' | 'accountId' | 'roomId' | 'packRevision'
  >
  /** Focus this composer when it first mounts. */
  autoFocus?: boolean
  onFocus?(): void
  /**
   * A counter the parent bumps to pull focus here (ADR 0078). The value is
   * meaningless; only a change matters.
   */
  focusRequest?: number
  /** Persisted textarea height in CSS pixels; undefined keeps local-only state. */
  height?: number | null
  onHeightChange?(height: number | null): void
  /**
   * Link previews for this draft (ADR 0132), or absent for none, as in edit
   * mode. The composer owns the draft's cards; the parent plans the send.
   */
  linkPreviews?: ComposerLinkPreviewOptions
  /**
   * Open the dialog that creates a poll. Omit it where the server takes no
   * polls, or in edit mode; `/poll` is then not suggested either.
   */
  onNewPoll?(): void
}) {
  const [draft, setDraft] = useState(initialValue)
  // The shared result cache, as the latest props name it: previews can be
  // turned on after this composer mounted, and their results still belong in
  // the graph's cache, which sign-out wipes.
  const previewCache = useRef(linkPreviews?.cache)
  useEffect(() => {
    previewCache.current = linkPreviews?.cache
  })
  // The message an edit starts from, as the latest props name it, for the
  // resets below. Declared before them, so it is current when they run.
  const editSeed = useRef(linkPreviews?.edit?.seed)
  useLayoutEffect(() => {
    editSeed.current = linkPreviews?.edit?.seed
  })
  // One draft's cards. Created with the draft it starts from, whose links
  // are restored rather than added (ADR 0132 § 5).
  const [previews] = useState(() => {
    const created = createComposerLinkPreviews({
      get: (identity) => previewCache.current?.get(identity),
      writer: () => previewCache.current?.writer() ?? (() => {}),
      clear: () => previewCache.current?.clear(),
    })
    created.reset(initialValue, linkPreviews?.edit?.seed)
    return created
  })
  useEffect(() => () => previews.dispose(), [previews])
  /** The next `change` came from a paste or a drop. */
  const insertedEdit = useRef(false)
  const [markerQuestion, setMarkerQuestion] = useState(false)
  const markerCheck = useRef(false)
  const inline = useRef(parseInlineEmoji(initialValue, initialInlineEmoji))
  const pendingInline = useRef<InlineEmojiReference[] | null>(null)
  const convertedEmoji = useRef<{
    text: string
    start: number
    end: number
    shortcode: string
  } | null>(null)
  const beforeInput = useRef<{
    text: string
    start: number
    end: number
    type: string
  } | null>(null)
  const emojiHistory = useRef(initialEmojiHistory(initialValue, inline.current))
  const initialEmojiKey = JSON.stringify(
    parseInlineEmoji(initialValue, initialInlineEmoji),
  )
  const syncedEmoji = useRef(initialEmojiKey)
  const emojiButton = useRef<HTMLButtonElement>(null)
  const [emojiSelection, setEmojiSelection] = useState<{
    text: string
    start: number
    end: number
    anchor: DOMRectReadOnly
  } | null>(null)
  const [checkingSticker, setCheckingSticker] = useState(false)
  const [stickerProblem, setStickerProblem] = useState<string | null>(null)
  const stickerLookup = useRef<AbortController | null>(null)
  const stickerScope = useRef(0)
  const emojiScope = emoji ?? stickers
  const bindingScope = useRef({
    api: emojiScope?.api,
    accountId: emojiScope?.accountId,
    roomId: emojiScope?.roomId,
  })
  const [composerHeight, setComposerHeight] = useState<number | null>(null)
  const singlePane = useMediaQuery(SINGLE_PANE_QUERY)
  // The field grows with its draft from a resting height: one row, or the
  // height set with the grip on a wide screen. Single-pane screens hide the
  // grip, so a height saved on a wider one (a phone in landscape, an iPad
  // window since narrowed) could not be undone there. It is kept, and applies
  // again when wide.
  const currentComposerHeight = singlePane
    ? null
    : height === undefined
      ? composerHeight
      : height
  // A height set while a draft was in the field holds until that draft is gone,
  // so growing cannot undo a drag that made the field smaller than its text.
  const [sizedDraft, setSizedDraft] = useState(false)
  const [autocompleteDismissedFor, setAutocompleteDismissedFor] = useState<
    string | null
  >(null)
  const [selectedCommand, setSelectedCommand] = useState(0)
  /** The chosen emoji suggestion, by value: the list can change under it. */
  const [emojiChoice, setEmojiChoice] = useState<{
    query: string
    value: string
  } | null>(null)
  const [caret, setCaret] = useState(initialValue.length)
  /** The draft value this field is in sync with — the last `initialValue`. */
  const synced = useRef(initialValue)
  /** The edit seed the cards were last reset with. */
  const syncedSeed = useRef(linkPreviews?.edit?.seed)
  const textarea = useRef<HTMLTextAreaElement>(null)
  const clipboardPaste = useRef<Promise<File | null> | null>(null)
  const [pastingImage, setPastingImage] = useState(false)
  const [pasteProblem, setPasteProblem] = useState<string | null>(null)
  const attachPastedImage = useRef(onAttach)
  useLayoutEffect(() => {
    attachPastedImage.current = onAttach
  }, [onAttach])
  const pasteScope = onAttach === undefined ? undefined : attachmentScope
  // A read may survive a callback change within the same attachment scope.
  useLayoutEffect(() => {
    setPastingImage(false)
    setPasteProblem(null)
    return () => {
      clipboardPaste.current = null
    }
  }, [pasteScope])
  const fileInput = useRef<HTMLInputElement>(null)
  const photoInput = useRef<HTMLInputElement>(null)
  const videoInput = useRef<HTMLInputElement>(null)
  const cameraButtons = needsCameraCaptureButtons()
  // The attach menu (Android shell only): long-press the paperclip for
  // "Attach a file / Take a photo / Record a video". Same hold-and-suppress
  // pattern as the message action buttons in MessageEventRow.
  const [attachMenuOpen, setAttachMenuOpen] = useState(false)
  const attachHoldTimer = useRef<number | null>(null)
  const suppressAttachClick = useRef(false)
  const attachMenu = useRef<HTMLDivElement>(null)
  useBackDismiss(attachMenuOpen, () => setAttachMenuOpen(false))

  const clearAttachHold = () => {
    if (attachHoldTimer.current !== null) {
      window.clearTimeout(attachHoldTimer.current)
      attachHoldTimer.current = null
    }
  }

  useEffect(
    () => () => {
      clearAttachHold()
    },
    [],
  )

  // RoomPage can reuse the composer across rooms. Invalidate its pending
  // lookup before callbacks from the previous scope can send or change UI.
  useLayoutEffect(() => {
    const scope = stickerScope.current
    setCheckingSticker(false)
    setStickerProblem(null)
    return () => {
      stickerScope.current = scope + 1
      const pending = stickerLookup.current
      stickerLookup.current = null
      pending?.abort()
    }
  }, [stickers?.api, stickers?.accountId, stickers?.roomId])

  // Bindings and text cross an ownership boundary together. Initial-value
  // hydration within the same scope still follows the clean-draft rule below.
  useLayoutEffect(() => {
    const next = {
      api: emojiScope?.api,
      accountId: emojiScope?.accountId,
      roomId: emojiScope?.roomId,
    }
    const previous = bindingScope.current
    if (
      previous.api === next.api &&
      previous.accountId === next.accountId &&
      previous.roomId === next.roomId
    )
      return
    bindingScope.current = next
    const refs = parseInlineEmoji(initialValue, JSON.parse(initialEmojiKey))
    inline.current = refs
    pendingInline.current = null
    convertedEmoji.current = null
    beforeInput.current = null
    emojiHistory.current = initialEmojiHistory(initialValue, refs)
    synced.current = initialValue
    syncedEmoji.current = initialEmojiKey
    setDraft(initialValue)
    setSizedDraft(false)
    syncedSeed.current = editSeed.current
    previews.reset(initialValue, editSeed.current)
    setMarkerQuestion(false)
    setCaret(initialValue.length)
    setEmojiSelection(null)
    setStickerProblem(null)
  }, [
    emojiScope?.api,
    emojiScope?.accountId,
    emojiScope?.roomId,
    initialValue,
    initialEmojiKey,
    previews,
  ])

  useEffect(() => {
    if (!attachMenuOpen) {
      return
    }
    // Opened by a finger that is still down, so only a *later* touch outside the
    // menu counts as dismissing it; a touch inside is an item being chosen.
    const close = (event: Event) => {
      if (
        event.target instanceof Node &&
        attachMenu.current?.contains(event.target)
      ) {
        return
      }
      setAttachMenuOpen(false)
    }
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        setAttachMenuOpen(false)
      }
    }
    document.addEventListener('pointerdown', close)
    document.addEventListener('touchstart', close)
    document.addEventListener('scroll', close, true)
    document.addEventListener('keydown', closeOnEscape)
    return () => {
      document.removeEventListener('pointerdown', close)
      document.removeEventListener('touchstart', close)
      document.removeEventListener('scroll', close, true)
      document.removeEventListener('keydown', closeOnEscape)
    }
  }, [attachMenuOpen])
  /** Only a composer with a command handler treats a leading `/` as a command. */
  const commandsEnabled = onCommand !== undefined
  // No cards beside a staged attachment or for a slash command (ADR 0132
  // § 5). `configure` only acts when one of these actually changes.
  const previewsSuspendedFor = (value: string) =>
    (attachments?.items.length ?? 0) > 0 ||
    (commandsEnabled && isSlashCommandDraft(value))
  const configurePreviews = (value: string) =>
    previews.configure(
      linkPreviews?.sources ?? { setting: 'off' },
      previewsSuspendedFor(value),
    )
  useEffect(() => {
    configurePreviews(draft)
  })
  const commandQuery = commandsEnabled ? slashCommandQuery(draft) : null
  const roomQuery = commandsEnabled ? roomCommandQuery(draft) : null
  const referenceQuery = referenceTokenQuery(draft, caret)
  const reactionEmojiQuery = commandsEnabled
    ? reactCommandEmojiQuery(draft, caret)
    : null
  const emojiQuery =
    reactionEmojiQuery ??
    (referenceQuery?.kind === 'emoji' ? referenceQuery : null)
  const commandMatches =
    commandQuery === null
      ? []
      : SLASH_COMMANDS.filter(
          (command) =>
            commandMatchesQuery(command, commandQuery) &&
            (command.name !== SLASH_COMMAND.poll || onNewPoll !== undefined),
        )
  const roomMatches =
    roomQuery === null || roomCompletions === undefined
      ? []
      : roomCompletions(roomQuery)
  const mentionMatches =
    referenceQuery?.kind !== 'mention' || mentionCompletions === undefined
      ? []
      : mentionCompletions(referenceQuery.query)
  const roomReferenceMatches =
    referenceQuery?.kind !== 'room-reference' ||
    roomReferenceCompletions === undefined
      ? []
      : roomReferenceCompletions(referenceQuery.query)
  // A sticker occupies its own event, so suggest one only where its token
  // would be a complete standalone message (never in captions or /react).
  const stickerQuery =
    emojiQuery !== null &&
    reactionEmojiQuery === null &&
    (attachments?.items.length ?? 0) === 0 &&
    draft.slice(0, emojiQuery.start).trim() === '' &&
    draft.slice(emojiQuery.end).trim() === ''
      ? emojiQuery.query
      : null
  const { matches: packMatches, loaded: packsLoaded } = useImagePackCompletions(
    stickers ?? emoji,
    reactionEmojiQuery?.query ??
      stickerQuery ??
      (commandsEnabled && isSlashCommandDraft(draft)
        ? null
        : (emojiQuery?.query ?? null)),
    reactionEmojiQuery !== null || stickerQuery === null
      ? 'emoticon'
      : 'sticker',
  )
  const emojiChoiceQuery =
    emojiQuery === null
      ? null
      : `${emojiQuery.start}\0${reactionEmojiQuery !== null}\0${stickerQuery !== null}\0${emojiQuery.query}`
  const packValues = new Set(
    packMatches.map((match) => match.value.toLowerCase()),
  )
  const unicodeMatches =
    emojiQuery === null || emojiCompletions === undefined
      ? []
      : emojiCompletions(emojiQuery.query)
  const emojiMatches = [
    ...packMatches,
    ...unicodeMatches.filter(
      (match) => !packValues.has(match.value.toLowerCase()),
    ),
  ].slice(0, 20)
  // One menu at a time: the command names while the name is still being typed,
  // the room matches once `/room ` has moved on to its argument. Both the open
  // state and the rendered kind come off this single candidate, so an Escape
  // that dismisses the menu can't be answered by the other kind reopening it.
  const candidate =
    commandQuery !== null && commandMatches.length > 0
      ? {
          kind: 'command' as const,
          query: commandQuery,
          length: commandMatches.length,
        }
      : roomQuery !== null && roomMatches.length > 0
        ? {
            kind: 'room' as const,
            query: roomQuery,
            length: roomMatches.length,
          }
        : referenceQuery?.kind === 'mention' && mentionMatches.length > 0
          ? {
              kind: 'mention' as const,
              query: referenceQuery.query,
              length: mentionMatches.length,
            }
          : referenceQuery?.kind === 'room-reference' &&
              roomReferenceMatches.length > 0
            ? {
                kind: 'room-reference' as const,
                query: referenceQuery.query,
                length: roomReferenceMatches.length,
              }
            : emojiQuery !== null && emojiMatches.length > 0
              ? {
                  kind: 'emoji' as const,
                  query: emojiQuery.query,
                  length: emojiMatches.length,
                }
              : null
  const autocomplete =
    candidate !== null &&
    dismissKey(candidate.kind, candidate.query) !== autocompleteDismissedFor
      ? candidate
      : null
  const autocompleteOpen = autocomplete !== null
  useBackDismiss(autocompleteOpen, () => {
    if (autocomplete !== null) {
      setAutocompleteDismissedFor(
        dismissKey(autocomplete.kind, autocomplete.query),
      )
    }
  })
  const autocompleteKind = autocomplete?.kind ?? null
  const selectedAutocompleteCommand =
    commandMatches[Math.min(selectedCommand, commandMatches.length - 1)]
  const selectedRoomCompletion =
    roomMatches[Math.min(selectedCommand, roomMatches.length - 1)]
  const selectedMention =
    mentionMatches[Math.min(selectedCommand, mentionMatches.length - 1)]
  const selectedRoomReference =
    roomReferenceMatches[
      Math.min(selectedCommand, roomReferenceMatches.length - 1)
    ]
  // A choice whose suggestion is gone leaves none selected (-1), so that Enter
  // does not insert another one in its place.
  const selectedEmojiIndex =
    emojiChoice !== null && emojiChoice.query === emojiChoiceQuery
      ? emojiMatches.findIndex((match) => match.value === emojiChoice.value)
      : 0
  const selectedEmoji = emojiMatches[selectedEmojiIndex]
  // The first suggestion is a choice too once the packs are in. Before that it
  // gives way to theirs, which go above the Unicode ones.
  const firstEmoji = packsLoaded ? emojiMatches[0]?.value : undefined
  useEffect(() => {
    if (emojiChoiceQuery === null) {
      // The same query later on is a new one, and starts from the first.
      setEmojiChoice(null)
      return
    }
    if (firstEmoji === undefined) return
    setEmojiChoice((current) =>
      current?.query === emojiChoiceQuery
        ? current
        : { query: emojiChoiceQuery, value: firstEmoji },
    )
  }, [emojiChoiceQuery, firstEmoji])
  const exactCommand =
    commandQuery !== null &&
    commandMatches.some((command) => commandMatchesExact(command, commandQuery))
  const exactRoom =
    roomQuery !== null &&
    roomMatches.some(
      (room) => room.value.toLowerCase() === roomQuery.toLowerCase(),
    )
  const exactMention =
    referenceQuery?.kind === 'mention' &&
    mentionMatches.some(
      (member) =>
        member.value.toLowerCase() === `@${referenceQuery.query}`.toLowerCase(),
    )
  const exactRoomReference =
    referenceQuery?.kind === 'room-reference' &&
    roomReferenceMatches.some(
      (room) =>
        room.value.toLowerCase() === `#${referenceQuery.query}`.toLowerCase(),
    )
  const exactReactionEmoji =
    reactionEmojiQuery !== null &&
    emojiMatches.some((emoji) =>
      emojiOptionMatchesQuery(emoji, reactionEmojiQuery.query),
    )
  const autocompleteId = 'composer-slash-commands'
  const activeOptionId =
    autocompleteKind === 'command'
      ? selectedAutocompleteCommand === undefined
        ? undefined
        : slashCommandOptionId(selectedAutocompleteCommand)
      : autocompleteKind === 'room'
        ? selectedRoomCompletion === undefined
          ? undefined
          : roomCompletionOptionId(selectedRoomCompletion)
        : autocompleteKind === 'mention'
          ? selectedMention === undefined
            ? undefined
            : tokenCompletionOptionId('mention', selectedMention)
          : autocompleteKind === 'room-reference'
            ? selectedRoomReference === undefined
              ? undefined
              : tokenCompletionOptionId('room-reference', selectedRoomReference)
            : autocompleteKind === 'emoji'
              ? selectedEmoji === undefined
                ? undefined
                : tokenCompletionOptionId('emoji', selectedEmoji)
              : undefined

  // Adopt a late-arriving `initialValue` — a draft hydrated after mount, or one
  // pushed from another device, including that device clearing it (`''`). Only
  // a "clean" field adopts: empty, or still holding exactly the value we last
  // synced. Anything else is an unsynced local edit we must not clobber. This
  // is the TUI's `buffer_clean` rule (app/drafts.rs), so the two clients agree.
  //
  // An edit's cards follow its seed, not its text: a reopen after a failed
  // save carries a new seed (the message as it now is, the links the server
  // refused) whether or not the text changed or the field is clean (§ 8).
  const seed = linkPreviews?.edit?.seed
  useEffect(() => {
    const reseed = seed !== syncedSeed.current
    syncedSeed.current = seed
    if (
      initialValue === synced.current &&
      initialEmojiKey === syncedEmoji.current
    ) {
      if (reseed) previews.reseed(seed)
      return
    }
    const clean = draft === '' || draft === synced.current
    synced.current = initialValue
    syncedEmoji.current = initialEmojiKey
    if (clean) {
      convertedEmoji.current = null
      inline.current = parseInlineEmoji(
        initialValue,
        JSON.parse(initialEmojiKey),
      )
      emojiHistory.current = initialEmojiHistory(initialValue, inline.current)
      setDraft(initialValue)
      setSizedDraft(false)
      // A draft from elsewhere is restored, not typed (ADR 0132 § 5).
      previews.reset(initialValue, seed)
    } else if (reseed) previews.reseed(seed)
  }, [initialValue, initialEmojiKey, draft, previews, seed])

  // Focus when entering a reply/edit so typing can start immediately.
  useEffect(() => {
    if (banner !== undefined) {
      textarea.current?.focus()
    }
  }, [banner])

  useEffect(() => {
    if (autoFocus) {
      textarea.current?.focus()
    }
  }, [autoFocus])

  // Focus on request (ADR 0078). Only on a *change*: focusing on mount would
  // fight the narrow-layout heading focus RoomPage takes on room open.
  const focusedAt = useRef(focusRequest)
  useEffect(() => {
    if (focusRequest === focusedAt.current) {
      return
    }
    focusedAt.current = focusRequest
    textarea.current?.focus()
  }, [focusRequest])

  useEffect(() => {
    setSelectedCommand(0)
  }, [
    commandQuery,
    roomQuery,
    referenceQuery?.kind,
    referenceQuery?.query,
    reactionEmojiQuery?.query,
  ])

  useLayoutEffect(() => {
    if (draft === '') setSizedDraft(false)
  }, [draft])

  const [tall, setTall] = useState(false)
  // Without the paperclip under them the separate buttons would be wider than
  // the one they replace, and re-wrap the draft whose height chose them.
  const separateTools = tall && !singlePane && onAttach !== undefined
  // The effect below owns the textarea's inline `height` and `overflow-y`.
  useLayoutEffect(() => {
    const el = textarea.current
    if (el === null) {
      return
    }
    let measuredWidth = 0
    const fit = () => {
      measuredWidth = el.offsetWidth
      // Asked live: a window resize can cross the breakpoint before the render
      // that drops the saved height.
      const narrow = window.matchMedia?.(SINGLE_PANE_QUERY).matches ?? false
      const resting = narrow ? null : currentComposerHeight
      const style = getComputedStyle(el)
      const lineHeight = cssPixelValue(style.lineHeight, COMPOSER_MIN_HEIGHT)
      const padding =
        cssPixelValue(style.paddingTop, 0) +
        cssPixelValue(style.paddingBottom, 0)
      // The field is `border-box`, and `scrollHeight` leaves its border out.
      const border =
        cssPixelValue(style.borderTopWidth, 0) +
        cssPixelValue(style.borderBottomWidth, 0)
      // A long placeholder must not grow an empty phone composer, so one row
      // is set outright there.
      if (narrow && draft === '') {
        el.style.height = `${lineHeight + padding + border}px`
        el.style.overflowY = 'hidden'
        return
      }
      if (draft === '' || (resting !== null && sizedDraft)) {
        if (resting === null) {
          el.style.removeProperty('height')
        } else {
          el.style.height = `${resting}px`
        }
        el.style.removeProperty('overflow-y')
        return
      }
      const lines = narrow ? MOBILE_COMPOSER_MAX_LINES : WIDE_COMPOSER_MAX_LINES
      let maxHeight = lineHeight * lines + padding + border
      if (!narrow) {
        maxHeight = Math.min(
          maxHeight,
          window.innerHeight * WIDE_COMPOSER_MAX_VIEWPORT,
        )
      }
      // Measuring at `height: auto` collapses the field to one row while
      // `scrollHeight` is read, and that collapse is real layout: the timeline
      // above takes the freed height, and a timeline pinned to its newest
      // message has its `scrollTop` clamped down to fit. Restoring the height
      // does not restore the scroll position, so the scroll event that follows
      // reads as the reader leaving the live end and the timeline's resize
      // re-pin stands down — the newest message ended up hidden behind every
      // line the draft had grown by. Holding the shell at its current height
      // for the read keeps the collapse inside the composer.
      const shell = el.parentElement
      shell?.style.setProperty('min-height', `${shell.offsetHeight}px`)
      el.style.height = 'auto'
      // A scrollbar that takes width would wrap the text more than the grown
      // field will, and inflate the measurement.
      el.style.overflowY = 'hidden'
      const contentHeight = el.scrollHeight + border
      shell?.style.removeProperty('min-height')
      // A saved height taller than the cap is still the resting size.
      const grown = Math.min(contentHeight, maxHeight)
      el.style.height = `${Math.max(grown, resting ?? 0)}px`
      if (contentHeight > Math.max(maxHeight, resting ?? 0)) {
        el.style.overflowY = 'auto'
      } else if (narrow || contentHeight >= (resting ?? 0)) {
        // Sized to the text: engines round a fractional line height into a
        // pixel of overflow, which must not raise a scrollbar.
        el.style.overflowY = 'hidden'
      } else {
        el.style.removeProperty('overflow-y')
      }
    }
    const resize = () => {
      fit()
      const style = getComputedStyle(el)
      const needed =
        SEPARATE_TOOLS_LINES *
          cssPixelValue(style.lineHeight, COMPOSER_MIN_HEIGHT) +
        cssPixelValue(style.paddingTop, 0) +
        cssPixelValue(style.paddingBottom, 0)
      // `clientHeight` is rounded, and so is the text height it was set from.
      setTall(el.clientHeight + 1 >= needed)
    }
    resize()
    window.addEventListener('resize', resize)
    // A side panel opening or closing re-wraps the draft without a window
    // resize. Only the width matters: the height is what `resize` sets.
    let frame: number | null = null
    const observer =
      typeof ResizeObserver === 'undefined'
        ? null
        : new ResizeObserver(() => {
            if (el.offsetWidth === measuredWidth || frame !== null) return
            // Resizing inside the callback would change the observed box and
            // raise "ResizeObserver loop" errors.
            frame = window.requestAnimationFrame(() => {
              frame = null
              resize()
            })
          })
    observer?.observe(el)
    return () => {
      window.removeEventListener('resize', resize)
      observer?.disconnect()
      if (frame !== null) window.cancelAnimationFrame(frame)
    }
  }, [currentComposerHeight, sizedDraft, draft])

  useEffect(() => {
    if (activeOptionId === undefined) {
      return
    }
    document
      .getElementById(activeOptionId)
      ?.scrollIntoView?.({ block: 'nearest' })
  }, [activeOptionId])

  const change = (
    value: string,
    nextCaret = value.length,
    supplied?: readonly InlineEmojiReference[],
    historyDirection?: number,
    edit?: { start: number; end: number },
  ) => {
    convertedEmoji.current = null
    const history = emojiHistory.current
    let refs: InlineEmojiReference[] | undefined
    if (historyDirection) {
      for (
        let i = history.cursor + historyDirection;
        i >= 0 && i < history.entries.length;
        i += historyDirection
      ) {
        if (history.entries[i].text === value) {
          history.cursor = i
          refs = history.entries[i].refs
          break
        }
      }
    }
    const unknownHistory = !!historyDirection && refs === undefined
    refs = parseInlineEmoji(
      value,
      unknownHistory
        ? []
        : (refs ??
            supplied ??
            rebaseInlineEmoji(draft, value, inline.current, edit)),
    )
    inline.current = refs
    if (unknownHistory) {
      // The browser can coalesce edits or undo beyond the retained window.
      // Start a new history origin instead of attaching orphaned snapshots.
      emojiHistory.current = initialEmojiHistory(value, refs)
    } else if (!historyDirection) {
      for (const removed of history.entries.splice(history.cursor + 1))
        history.textLength -= removed.text.length
      history.entries.push({ text: value, refs })
      history.textLength += value.length
      while (
        history.entries.length > 128 ||
        (history.entries.length > 1 && history.textLength > 1_048_576)
      )
        history.textLength -= history.entries.shift()!.text.length
      history.cursor = history.entries.length - 1
    }
    setDraft(value)
    // Suspension follows the new text, before its links are reconciled: a
    // pasted `/spoiler <link>` must not start a lookup that a later effect
    // would only cancel, after the site had seen the request.
    configurePreviews(value)
    previews.edit(value, insertedEdit.current)
    insertedEdit.current = false
    setMarkerQuestion(false)
    setCaret(nextCaret)
    setAutocompleteDismissedFor(null)
    if (!commandsEnabled || !isSlashCommandDraft(value)) {
      if (refs.length) onDraftChange?.(value, refs)
      else onDraftChange?.(value)
    }
  }

  const toggleEmojiPicker = () => {
    if (emojiSelection !== null) {
      setEmojiSelection(null)
      return
    }
    const el = textarea.current
    if (!el) return
    setEmojiSelection({
      text: el.value,
      start: el.selectionStart,
      end: el.selectionEnd,
      anchor: el.getBoundingClientRect(),
    })
  }

  // One insertion path owns name validation, metadata limits, and native undo
  // for both picker selections and custom shortcode completions.
  const insertEmojiText = (
    start: number,
    end: number,
    value: string,
    image?: CustomEmoji,
    suffix = '',
  ): boolean => {
    const el = textarea.current
    if (!el) return false
    const name = image ? inlineImageShortcode(image.shortcode) : null
    if (image && name === null) {
      setStickerProblem(
        'This emoji name cannot be inserted inline. Choose another emoji.',
      )
      return false
    }
    const token = image ? `:${name}:` : value
    const insert = token + suffix
    const next = el.value.slice(0, start) + insert + el.value.slice(end)
    const refs = rebaseInlineEmoji(el.value, next, inline.current, {
      start,
      end,
    })
    if (image) {
      if (refs.length >= MAX_INLINE_EMOJI) {
        setStickerProblem('A message can contain up to 64 custom emoji.')
        return false
      }
      refs.push({
        start,
        end: start + token.length,
        shortcode: name!,
        mxc: image.url,
      })
      if (!inlineEmojiDraftFits(next, refs)) {
        setStickerProblem(
          'This message has too much custom emoji data. Shorten the text or remove an emoji.',
        )
        return false
      }
    }
    setStickerProblem(null)
    pendingInline.current = refs
    applyFormatEdit(el, {
      from: start,
      to: end,
      insert,
      selectionStart: start + insert.length,
      selectionEnd: start + insert.length,
    })
    pendingInline.current = null
    return true
  }

  const insertEmoji = (
    key: string,
    _shortcode?: string,
    image?: CustomEmoji,
  ) => {
    const selection = emojiSelection
    setEmojiSelection(null)
    if (!selection || textarea.current?.value !== selection.text) return
    insertEmojiText(selection.start, selection.end, key, image)
  }

  const completeCommand = (command: SlashCommandSpec | undefined) => {
    if (command === undefined) {
      return
    }
    change(`${command.name} `, command.name.length + 1)
    setAutocompleteDismissedFor(null)
    textarea.current?.focus()
  }

  const completeRoom = (room: ComposerAutocompleteOption | undefined) => {
    if (room === undefined) {
      return
    }
    change(
      `${SLASH_COMMAND.room} ${room.value} `,
      SLASH_COMMAND.room.length + room.value.length + 2,
    )
    setAutocompleteDismissedFor(dismissKey('room', room.value))
    textarea.current?.focus()
  }

  const completeToken = (
    option: ComposerAutocompleteOption | undefined,
    kind: 'mention' | 'room-reference',
  ) => {
    if (option === undefined || referenceQuery?.kind !== kind) {
      return
    }
    const suffix = draft.slice(referenceQuery.end)
    const spacer = suffix === '' || !/^[\s.,!?;:)\]}]/.test(suffix) ? ' ' : ''
    const next = `${draft.slice(0, referenceQuery.start)}${option.value}${spacer}${suffix}`
    const nextCaret = referenceQuery.start + option.value.length + spacer.length
    change(next, nextCaret)
    setAutocompleteDismissedFor(dismissKey(kind, option.value))
    textarea.current?.focus()
    requestAnimationFrame(() => {
      textarea.current?.setSelectionRange(nextCaret, nextCaret)
    })
  }

  const completeEmoji = (option: ComposerAutocompleteOption | undefined) => {
    if (option === undefined || emojiQuery === null) {
      return
    }
    const regularMessage = !commandsEnabled || !isSlashCommandDraft(draft)
    const value =
      !option.image && regularMessage
        ? (resolveEmojiShortcode(option.value) ?? option.value)
        : option.value
    const suffix = draft.slice(emojiQuery.end)
    const spacer = suffix === '' || !/^[\s.,!?;:)\]}]/.test(suffix) ? ' ' : ''
    const next = `${draft.slice(0, emojiQuery.start)}${value}${spacer}${suffix}`
    const nextCaret = emojiQuery.start + value.length + spacer.length
    if (
      (!option.image && regularMessage) ||
      (option.image && reactionEmojiQuery === null && stickerQuery === null)
    ) {
      if (
        !insertEmojiText(
          emojiQuery.start,
          emojiQuery.end,
          value,
          option.image,
          spacer,
        )
      )
        return
    } else {
      change(
        next,
        nextCaret,
        rebaseInlineEmoji(draft, next, inline.current, emojiQuery),
      )
    }
    setAutocompleteDismissedFor(dismissKey('emoji', option.value))
    textarea.current?.focus()
    requestAnimationFrame(() => {
      textarea.current?.setSelectionRange(nextCaret, nextCaret)
    })
  }

  const completeAutocomplete = () => {
    if (autocompleteKind === 'room') {
      completeRoom(selectedRoomCompletion)
    } else if (autocompleteKind === 'command') {
      completeCommand(selectedAutocompleteCommand)
    } else if (autocompleteKind === 'mention') {
      completeToken(selectedMention, 'mention')
    } else if (autocompleteKind === 'room-reference') {
      completeToken(selectedRoomReference, 'room-reference')
    } else if (autocompleteKind === 'emoji') {
      completeEmoji(selectedEmoji)
    }
  }

  const pasteNativeImage = () => {
    if (clipboardPaste.current !== null) return

    const pending = readClipboardImage()
    clipboardPaste.current = pending
    setPastingImage(true)
    void pending
      .then((file) => {
        if (clipboardPaste.current === pending && file !== null) {
          attachPastedImage.current?.([file])
        }
      })
      .catch((error: unknown) => {
        if (clipboardPaste.current === pending) {
          setPasteProblem(clipboardImageProblem(error))
        }
      })
      .finally(() => {
        if (clipboardPaste.current === pending) {
          clipboardPaste.current = null
          setPastingImage(false)
        }
      })
  }

  const submit = (allowUnmarked = false) => {
    if (markerCheck.current || clipboardPaste.current !== null) return
    convertedEmoji.current = null
    if (stickerLookup.current !== null) {
      setStickerProblem(
        'Still checking sticker packs. Wait before sending another message.',
      )
      return
    }
    setStickerProblem(null)
    setPasteProblem(null)
    const body = draft.trim()
    // A staged file is itself a message: sending it bare, with no caption, is
    // the common case, so an empty draft is only inert when nothing is attached.
    if (body === '' && (attachments?.items.length ?? 0) === 0) {
      return
    }
    if (commandsEnabled && isSlashCommandDraft(body)) {
      if (inline.current.length) {
        setStickerProblem(
          'Custom emoji inserted inline can be sent in regular messages. Remove the slash command to send this draft.',
        )
        return
      }
      const submittedDraft = draft
      const result = onCommand?.(body)
      if (isPromiseLike(result)) {
        void result
          .then((handled) => {
            if (handled && textarea.current?.value === submittedDraft) {
              setDraft('')
              previews.reset('')
              onDraftChange?.('')
            }
          })
          .catch(() => {})
      } else if (result === true) {
        setDraft('')
        previews.reset('')
        onDraftChange?.('')
      }
      return
    }
    // `//` escapes a literal leading slash — but only where a bare `/` would
    // have meant a command. A composer without commands sends both verbatim.
    const unescaped =
      commandsEnabled && body.startsWith('//') ? body.slice(1) : body
    // `Https://` (a capitalized first word) becomes `https://`, outside
    // code: the server only matches lowercase schemes for previews, and not
    // every recipient's client linkifies the other. Same length, so the
    // inline-emoji offsets below still hold.
    const message = lowercaseLinkSchemes(
      unescaped,
      markdownCodeRanges(unescaped),
    )
    const offset =
      draft.length - draft.trimStart().length + (unescaped === body ? 0 : 1)
    const references = parseInlineEmoji(
      message,
      inline.current.map((ref) => ({
        ...ref,
        start: ref.start - offset,
        end: ref.end - offset,
      })),
    )
    const shortcode =
      references.length === 0 &&
      stickers !== undefined &&
      (attachments?.items.length ?? 0) === 0
        ? standaloneStickerShortcode(message)
        : null
    if (stickers !== undefined && shortcode !== null) {
      const controller = new AbortController()
      stickerLookup.current = controller
      setCheckingSticker(true)
      // Keep the submitted draft until discovery succeeds. A subsequent edit
      // belongs to the next message and must survive the pending lookup.
      const submittedDraft = draft
      const scope = stickerScope.current
      const currentScope = () =>
        stickerScope.current === scope && textarea.current !== null
      const active = () =>
        currentScope() && stickerLookup.current === controller
      let timedOut = false
      const deadline = setTimeout(() => {
        timedOut = true
        controller.abort()
      }, 10_000)
      controller.signal.addEventListener(
        'abort',
        () => clearTimeout(deadline),
        { once: true },
      )
      const dispatch = (image: CustomEmoji | null) => {
        if (!active() || (controller.signal.aborted && !timedOut)) return
        setStickerProblem(null)
        const sendProblem = () => {
          if (currentScope()) {
            setStickerProblem(
              'Could not send the message. Check the timeline before retrying.',
            )
          }
        }
        // Callback failures may follow an accepted send; keep them distinct
        // from discovery errors and never claim that nothing was sent.
        try {
          const sent = image ? stickers.onSelect(image) : onSubmit(message)
          void Promise.resolve(sent).catch(sendProblem)
          if (currentScope() && textarea.current?.value === submittedDraft) {
            setDraft('')
            previews.reset('')
            onDraftChange?.('')
          }
        } catch {
          sendProblem()
        }
      }
      const lookupFailed = () => {
        if (!active() || (controller.signal.aborted && !timedOut)) return
        if (resolveEmojiShortcode(message) !== null) {
          dispatch(null)
        } else {
          setStickerProblem(
            timedOut
              ? 'Sticker lookup timed out. Your message has not been sent. Try Send again.'
              : 'Could not check sticker packs. Your message has not been sent. Try Send again.',
          )
        }
      }
      void lookupImageShortcode(
        stickers.api,
        stickers.accountId,
        stickers.roomId,
        shortcode,
        controller.signal,
      )
        .then((image) => {
          if (timedOut) lookupFailed()
          else dispatch(image)
        }, lookupFailed)
        .finally(() => {
          clearTimeout(deadline)
          if (stickerLookup.current === controller) {
            stickerLookup.current = null
            if (currentScope()) setCheckingSticker(false)
          }
        })
      return
    }
    const dispatch = (unmarked: boolean) => {
      const submitted =
        linkPreviews === undefined
          ? undefined
          : { draft: previews.take(), allowUnmarked: unmarked }
      setDraft('')
      setMarkerQuestion(false)
      inline.current = []
      emojiHistory.current = initialEmojiHistory('', [])
      onDraftChange?.('')
      if (submitted !== undefined)
        void onSubmit(
          message,
          references.length ? references : undefined,
          submitted,
        )
      else if (references.length) void onSubmit(message, references)
      else void onSubmit(message)
    }
    if (
      linkPreviews !== undefined &&
      !allowUnmarked &&
      (previews.hasDiscardedLink(message) ||
        linkPreviews.edit?.hasField === true)
    ) {
      // The one use of the discard record at send time (ADR 0132 § 6): a
      // message too long for even `[]` would expose a discarded link if the
      // field were left out, so the user is asked first. The draft stays put
      // until the check answers; an edit meanwhile belongs to the user.
      const submittedDraft = draft
      const scope = stickerScope.current
      markerCheck.current = true
      const settle = (fits: boolean) => {
        markerCheck.current = false
        if (
          stickerScope.current !== scope ||
          textarea.current?.value !== submittedDraft
        )
          return
        if (fits) dispatch(false)
        else setMarkerQuestion(true)
      }
      void linkPreviews
        .markerFits(
          message,
          references.length ? references : undefined,
          previews.snapshot(),
        )
        .then(settle, () => settle(true))
      return
    }
    dispatch(allowUnmarked)
  }

  const clampComposerHeight = (height: number): number =>
    Math.round(
      Math.min(
        Math.max(height, COMPOSER_MIN_HEIGHT),
        Math.max(160, window.innerHeight * 0.5),
      ),
    )

  const setHeight = (next: number | null) => {
    setSizedDraft(next !== null && draft !== '')
    if (height === undefined) {
      setComposerHeight(next)
    }
    onHeightChange?.(next)
  }

  const beginComposerResize = (
    event: JSX.TargetedPointerEvent<HTMLButtonElement>,
  ) => {
    event.preventDefault()
    const startY = event.clientY
    const startHeight = textarea.current?.getBoundingClientRect().height ?? 0
    event.currentTarget.setPointerCapture(event.pointerId)

    const resize = (move: PointerEvent) => {
      // Hiding the grip does not end this drag, and `singlePane` here is the
      // value from when it began, so ask the live query: a height saved after
      // the screen narrows would go unseen until it widened again.
      if (window.matchMedia(SINGLE_PANE_QUERY).matches) {
        return
      }
      setHeight(clampComposerHeight(startHeight + startY - move.clientY))
    }
    const stop = () => {
      window.removeEventListener('pointermove', resize)
      window.removeEventListener('pointerup', stop)
      window.removeEventListener('pointercancel', stop)
    }
    window.addEventListener('pointermove', resize)
    window.addEventListener('pointerup', stop)
    window.addEventListener('pointercancel', stop)
  }

  const resizeComposerByKeyboard = (delta: number) => {
    const current = textarea.current?.getBoundingClientRect().height
    if (current === undefined) {
      return
    }
    setHeight(clampComposerHeight(current + delta))
  }

  return (
    <div class="composer">
      {status !== undefined && (
        <div class="composer-status" role="status" aria-live="polite">
          {status}
        </div>
      )}
      {banner !== undefined && (
        <div class="composer-banner">
          <span>
            <strong>{banner.label}</strong>{' '}
            <span class="muted">{banner.excerpt}</span>
            {banner.note !== undefined && (
              <span class="composer-banner-note" role="status">
                {banner.note}
              </span>
            )}
          </span>
          <button type="button" class="ghost" onClick={banner.onCancel}>
            Cancel
          </button>
        </div>
      )}
      {editTrustRecovery !== undefined && (
        <div class="trust-warning">
          <SendTrustRecovery
            {...editTrustRecovery}
            disabled={draft.trim() === ''}
            onRetry={() => submit()}
          />
        </div>
      )}
      <ComposerLinkPreviews
        cards={previews.cards.value}
        accountId={linkPreviews?.edit?.accountId}
        onDiscard={(identity) => previews.discard(identity)}
        onAskHomeserver={(identity) => previews.askHomeserver(identity)}
      />
      {previews.plainHttp.value && (
        <div class="composer-link-preview-note" role="status">
          Only https:// links are previewed
        </div>
      )}
      {markerQuestion && (
        <div class="composer-link-preview-marker" role="alert">
          {linkPreviews?.edit === undefined ? (
            <>
              This message is too long to carry its “no previews” marker, so
              other apps could preview a link you removed the preview of.
              Shorten it, or send it anyway.{' '}
              <button type="button" onClick={() => submit(true)}>
                Send anyway
              </button>
            </>
          ) : (
            <>
              This edit is too long to carry its “no previews” marker, so other
              apps could preview its links. Shorten it, or save it anyway.{' '}
              <button type="button" onClick={() => submit(true)}>
                Save anyway
              </button>
            </>
          )}
        </div>
      )}
      {attachments !== undefined && attachments.items.length > 0 && (
        <>
          {attachments.items.length === 1 ? (
            /* One file keeps the original chip verbatim, so the
               single-attachment path looks and behaves exactly as before. */
            <div class="composer-attachment">
              {attachments.items[0].previewUrl !== null && (
                <img
                  class="composer-attachment-preview"
                  src={attachments.items[0].previewUrl!}
                  alt=""
                />
              )}
              <span class="composer-attachment-name">
                {attachments.items[0].file.name}
              </span>
              <span class="muted">
                {humanSize(attachments.items[0].file.size)}
              </span>
              <button
                type="button"
                class="ghost"
                aria-label={`Remove ${attachments.items[0].file.name}`}
                onClick={() => attachments.onRemove(attachments.items[0].id)}
              >
                ✕
              </button>
            </div>
          ) : (
            <div class="composer-attachment-strip">
              <ul
                class="composer-attachment-list"
                aria-label={`${attachments.items.length} files to send`}
              >
                {attachments.items.map((item, index) => (
                  <li key={item.id} class="composer-attachment-item">
                    {item.previewUrl !== null ? (
                      <img
                        class="composer-attachment-thumb"
                        src={item.previewUrl}
                        alt=""
                      />
                    ) : (
                      <span class="composer-attachment-thumb muted">
                        {item.file.name}
                      </span>
                    )}
                    <button
                      type="button"
                      class="ghost composer-attachment-remove"
                      // Position as well as name: staging is additive and
                      // keyed by id, so two pastes of the same screenshot are
                      // two items with one name. Named alone, they would be
                      // indistinguishable to a screen reader. This branch only
                      // renders for two or more, so the position is never
                      // noise — the single-file chip keeps the bare name.
                      aria-label={`Remove file ${index + 1} of ${
                        attachments.items.length
                      }, ${item.file.name}`}
                      onClick={() => attachments.onRemove(item.id)}
                    >
                      ✕
                    </button>
                    {index === 0 && (
                      <span
                        class="composer-attachment-first"
                        aria-hidden="true"
                      >
                        1
                      </span>
                    )}
                  </li>
                ))}
              </ul>
              <p class="muted composer-attachment-summary">
                {attachments.items.length} files ·{' '}
                {humanSize(attachments.totalBytes)} — your message captions the
                first attachment
              </p>
            </div>
          )}
          {attachments.skipped > 0 && (
            <p class="muted composer-attachment-skipped" role="status">
              {attachments.skipped}{' '}
              {attachments.skipped === 1 ? 'file' : 'files'} not added —{' '}
              {attachments.skippedReason === 'size'
                ? 'the batch would be too large'
                : 'too many at once'}
            </p>
          )}
        </>
      )}
      {autocompleteOpen && (
        <div
          id={autocompleteId}
          class={`slash-command-menu${packMatches.length > 0 ? ' sticker-suggestions' : ''}`}
          role="listbox"
          aria-label={
            autocompleteKind === 'mention'
              ? 'User matches'
              : autocompleteKind === 'emoji'
                ? 'Emoji matches'
                : autocompleteKind === 'room' ||
                    autocompleteKind === 'room-reference'
                  ? 'Room matches'
                  : 'Slash commands'
          }
        >
          {autocompleteKind === 'command'
            ? commandMatches.map((command) => {
                const selected = command === selectedAutocompleteCommand
                return (
                  <button
                    id={slashCommandOptionId(command)}
                    key={command.name}
                    type="button"
                    role="option"
                    aria-selected={selected}
                    class={`slash-command-option${selected ? ' selected' : ''}`}
                    onMouseDown={(event) => {
                      event.preventDefault()
                      completeCommand(command)
                    }}
                  >
                    <span class="slash-command-name">{command.usage}</span>
                    <span class="slash-command-description">
                      {command.description}
                    </span>
                  </button>
                )
              })
            : (autocompleteKind === 'room'
                ? roomMatches
                : autocompleteKind === 'mention'
                  ? mentionMatches
                  : autocompleteKind === 'room-reference'
                    ? roomReferenceMatches
                    : emojiMatches
              ).map((room) => {
                const selected = room === selectedRoomCompletion
                const selectedToken =
                  room === selectedMention ||
                  room === selectedRoomReference ||
                  room === selectedEmoji
                const isSelected =
                  autocompleteKind === 'room' ? selected : selectedToken
                return (
                  <button
                    id={
                      autocompleteKind === 'room'
                        ? roomCompletionOptionId(room)
                        : tokenCompletionOptionId(autocompleteKind!, room)
                    }
                    key={`${room.value}\u0000${room.description}`}
                    type="button"
                    role="option"
                    aria-selected={isSelected}
                    class={`slash-command-option${room.image ? ' sticker-completion' : ''}${isSelected ? ' selected' : ''}`}
                    onMouseDown={(event) => {
                      event.preventDefault()
                      if (autocompleteKind === 'room') {
                        completeRoom(room)
                      } else if (autocompleteKind === 'emoji') {
                        completeEmoji(room)
                      } else {
                        completeToken(room, autocompleteKind!)
                      }
                    }}
                  >
                    <span class="slash-command-name">
                      {room.image && stickers && (
                        <ReactionContent
                          accountId={stickers.accountId}
                          reaction={room.image.url}
                          shortcode={room.image.shortcode}
                        />
                      )}
                      {room.label}
                    </span>
                    <span class="slash-command-description">
                      {room.description}
                    </span>
                  </button>
                )
              })}
        </div>
      )}
      <form
        onSubmit={(event) => {
          event.preventDefault()
          submit()
        }}
      >
        <div class="composer-input-shell">
          <button
            type="button"
            class="composer-resize"
            aria-label="Resize message input"
            title="Drag up to resize"
            onPointerDown={beginComposerResize}
            onDblClick={() => setHeight(null)}
            onKeyDown={(event) => {
              if (event.key === 'ArrowUp') {
                event.preventDefault()
                resizeComposerByKeyboard(COMPOSER_KEYBOARD_RESIZE_STEP)
              } else if (event.key === 'ArrowDown') {
                event.preventDefault()
                resizeComposerByKeyboard(-COMPOSER_KEYBOARD_RESIZE_STEP)
              } else if (event.key === 'Home') {
                event.preventDefault()
                setHeight(null)
              }
            }}
          />
          <textarea
            ref={textarea}
            value={draft}
            placeholder={placeholder}
            aria-label={ariaLabel}
            aria-keyshortcuts={keyAria(KEYS.insertEmoji)}
            aria-autocomplete="list"
            aria-controls={autocompleteOpen ? autocompleteId : undefined}
            aria-expanded={autocompleteOpen}
            aria-activedescendant={activeOptionId}
            rows={1}
            enterkeyhint={singlePane ? 'enter' : 'send'}
            onBeforeInput={(event) => {
              const el = event.currentTarget
              const converted = convertedEmoji.current
              convertedEmoji.current = null
              beforeInput.current = {
                text: el.value,
                start: el.selectionStart,
                end: el.selectionEnd,
                type: event.inputType,
              }
              if (
                event.cancelable &&
                !event.isComposing &&
                event.inputType === 'deleteContentBackward' &&
                converted &&
                el.value === converted.text &&
                el.selectionStart === converted.end &&
                el.selectionEnd === converted.end &&
                insertEmojiText(
                  converted.start,
                  converted.end,
                  `\\:${converted.shortcode}:`,
                )
              ) {
                event.preventDefault()
                return
              }
              // Replace the token in the same native edit as the closing
              // colon, retaining undo and avoiding edits during IME or paste.
              if (
                event.cancelable &&
                event.inputType === 'insertText' &&
                event.data === ':' &&
                !event.isComposing &&
                el.selectionStart === el.selectionEnd &&
                !(commandsEnabled && isSlashCommandDraft(el.value))
              ) {
                const query = referenceTokenQuery(el.value, el.selectionStart)
                const unicode =
                  query?.kind === 'emoji'
                    ? resolveEmojiShortcode(query.query)
                    : null
                if (
                  query &&
                  unicode !== null &&
                  insertEmojiText(query.start, query.end, unicode)
                ) {
                  convertedEmoji.current = {
                    text: el.value,
                    start: query.start,
                    end: query.start + unicode.length,
                    shortcode: query.query,
                  }
                  event.preventDefault()
                }
              }
            }}
            onInput={(event) => {
              const saved = beforeInput.current
              beforeInput.current = null
              // A pasted or dropped link is complete at once (ADR 0132 § 5).
              // (jsdom's synthetic input events may carry no `inputType`.)
              insertedEdit.current = /^insertFrom/.test(event.inputType ?? '')
              let edit =
                saved?.text === draft
                  ? { start: saved.start, end: saved.end }
                  : undefined
              if (
                saved &&
                edit &&
                saved.start === saved.end &&
                saved.type.startsWith('delete')
              ) {
                const removed =
                  saved.text.length - event.currentTarget.value.length
                if (saved.type.endsWith('Backward'))
                  edit = { start: saved.start - removed, end: saved.end }
                else if (saved.type.endsWith('Forward'))
                  edit = { start: saved.start, end: saved.end + removed }
              }
              change(
                event.currentTarget.value,
                event.currentTarget.selectionStart,
                pendingInline.current ?? undefined,
                event.inputType === 'historyUndo'
                  ? -1
                  : event.inputType === 'historyRedo'
                    ? 1
                    : undefined,
                edit,
              )
            }}
            onClick={(event) => setCaret(event.currentTarget.selectionStart)}
            onPointerDown={(event) => {
              convertedEmoji.current = null
              if (event.pointerType === 'touch') {
                event.currentTarget.dataset.touchFocus = ''
              } else {
                delete event.currentTarget.dataset.touchFocus
              }
            }}
            onFocus={onFocus}
            onBlur={(event) => {
              convertedEmoji.current = null
              delete event.currentTarget.dataset.touchFocus
            }}
            onKeyUp={(event) => setCaret(event.currentTarget.selectionStart)}
            onSelect={(event) => {
              const el = event.currentTarget
              const converted = convertedEmoji.current
              if (
                converted &&
                (el.selectionStart !== converted.end ||
                  el.selectionEnd !== converted.end)
              )
                convertedEmoji.current = null
              setCaret(el.selectionStart)
            }}
            onPaste={(event) => {
              convertedEmoji.current = null
              setPasteProblem(null)
              const clipboard = event.clipboardData
              const nativeImagePaste = supportsNativeImagePaste(event)
              let files: FileList | File[] | undefined = clipboard?.files
              if (nativeImagePaste && files?.length) {
                // Some WebKitGTK versions expose an image placeholder with no
                // bytes. Keep any usable files from the same paste.
                files = Array.from(files).filter(
                  (file) => file.size > 0 || !file.type.startsWith('image/'),
                )
              }
              if (onAttach !== undefined && files?.length) {
                event.preventDefault()
                onAttach(files)
                return
              }
              const pasted = clipboard?.getData?.('text/plain') ?? ''
              if (
                pasteScope !== undefined &&
                nativeImagePaste &&
                clipboard != null &&
                canFallBackToClipboardImage(clipboard, pasted)
              ) {
                event.preventDefault()
                pasteNativeImage()
                return
              }
              const start = event.currentTarget.selectionStart
              const end = event.currentTarget.selectionEnd
              if (start === end) {
                return
              }
              const selected = event.currentTarget.value.slice(start, end)
              const link = markdownLinkForSelection(selected, pasted)
              if (link === null) {
                return
              }
              event.preventDefault()
              const next = `${event.currentTarget.value.slice(0, start)}${link}${event.currentTarget.value.slice(end)}`
              const nextCaret = start + link.length
              insertedEdit.current = true
              change(next, nextCaret)
              requestAnimationFrame(() => {
                textarea.current?.setSelectionRange(nextCaret, nextCaret)
              })
            }}
            onKeyDown={(event) => {
              if (
                event.key !== 'Backspace' ||
                hasModifier(event) ||
                event.isComposing
              )
                convertedEmoji.current = null
              if (
                event.key === ';' &&
                isPrimaryModifier(event) &&
                !event.altKey &&
                !event.shiftKey &&
                !event.isComposing &&
                event.keyCode !== 229
              ) {
                event.preventDefault()
                toggleEmojiPicker()
                return
              }
              // Markdown formatting chords (ADR 0123). Claimed here, before the
              // app-wide handlers see the event, so `mod+b` is bold in the box
              // and the sidebar toggle only where nothing is being typed.
              const format = formatKindForEvent(event)
              if (format !== null) {
                event.preventDefault()
                const el = event.currentTarget
                const edit = formatEdit(
                  format,
                  el.value,
                  el.selectionStart,
                  el.selectionEnd,
                )
                pendingInline.current = formatInlineEmoji(
                  el.value,
                  inline.current,
                  edit,
                )
                applyFormatEdit(el, edit)
                pendingInline.current = null
                setCaret(el.selectionStart)
                return
              }
              const wholeMessageCaret =
                autocomplete === null ? wholeMessageCaretTarget(event) : null
              if (wholeMessageCaret !== null) {
                event.preventDefault()
                moveWholeMessageCaret(event.currentTarget, wholeMessageCaret)
                setCaret(wholeMessageCaret)
                return
              }
              // Resize from the composer itself (ADR 0078 keyboard reach): the
              // drag grip's arrow keys only work once it has focus, and its tab
              // position is not consistent across browsers. `mod+shift` + a
              // punctuation key is browser-safe and — unlike any arrow chord —
              // does not fight the textarea's native caret/selection editing.
              // Matched on `event.key` (the character the active layout emits,
              // shifted to `>`/`<`/`)`), not `event.code`, so the chord follows
              // the user's keyboard layout — Dvorak included — rather than the
              // physical QWERTY key position. This is what the app's `chordOf`
              // does too. The unshifted forms are accepted as a belt-and-braces
              // fallback for layouts that don't shift these to the glyph.
              const resizeMod =
                !singlePane &&
                (event.ctrlKey || event.metaKey) &&
                event.shiftKey
              if (resizeMod && (event.key === '.' || event.key === '>')) {
                event.preventDefault()
                resizeComposerByKeyboard(COMPOSER_KEYBOARD_RESIZE_STEP)
              } else if (
                resizeMod &&
                (event.key === ',' || event.key === '<')
              ) {
                event.preventDefault()
                resizeComposerByKeyboard(-COMPOSER_KEYBOARD_RESIZE_STEP)
              } else if (
                resizeMod &&
                (event.key === '0' || event.key === ')')
              ) {
                event.preventDefault()
                setHeight(null)
              } else if (
                autocomplete !== null &&
                (event.key === 'ArrowDown' || event.key === 'ArrowUp')
              ) {
                event.preventDefault()
                const count = autocomplete.length
                const step = (current: number) =>
                  event.key === 'ArrowDown'
                    ? (current + 1) % count
                    : (Math.max(current, 0) + count - 1) % count
                if (autocomplete.kind !== 'emoji') setSelectedCommand(step)
                else if (emojiChoiceQuery !== null) {
                  setEmojiChoice({
                    query: emojiChoiceQuery,
                    value: emojiMatches[step(selectedEmojiIndex)].value,
                  })
                }
              } else if (autocompleteOpen && event.key === 'Tab') {
                event.preventDefault()
                completeAutocomplete()
              } else if (
                autocompleteOpen &&
                event.key === 'Enter' &&
                !event.shiftKey &&
                !exactCommand &&
                !exactRoom &&
                !exactMention &&
                !exactRoomReference &&
                !exactReactionEmoji
              ) {
                event.preventDefault()
                completeAutocomplete()
              } else if (autocomplete !== null && event.key === 'Escape') {
                event.preventDefault()
                setAutocompleteDismissedFor(
                  dismissKey(autocomplete.kind, autocomplete.query),
                )
              } else if (
                event.key === 'Enter' &&
                !event.shiftKey &&
                !event.isComposing &&
                !singlePane
              ) {
                event.preventDefault()
                submit()
              } else if (event.key === 'Escape' && banner !== undefined) {
                // Claim the Escape so the staged handler in RoomPage doesn't
                // also close the thread panel behind this banner.
                event.preventDefault()
                banner.onCancel()
              } else if (
                event.key === 'ArrowUp' &&
                // Bare `↑` only: modified arrows are platform text navigation
                // or room stepping, and claiming one here would hide it from
                // the document-level shortcut layer.
                !hasModifier(event) &&
                draft === '' &&
                banner === undefined &&
                onEditLast !== undefined
              ) {
                event.preventDefault()
                onEditLast()
              }
            }}
          />
        </div>
        <div
          class="composer-actions"
          data-separate={separateTools || undefined}
        >
          {onAttach !== undefined && (
            <>
              <input
                ref={fileInput}
                type="file"
                multiple
                class="composer-file-input"
                aria-label="Attach a file"
                onChange={(event) => pickFiles(event.currentTarget, onAttach)}
              />
              {/* A mouse affordance that proxies clicks to the input above —
                which is the real, labelled control, and the one a keyboard or
                screen reader reaches. Hidden from the a11y tree so "Attach a
                file" names exactly one thing. */}
              <span class="composer-attach-wrap">
                <button
                  type="button"
                  class="ghost composer-attach"
                  title={
                    cameraButtons
                      ? 'Attach a file (hold for photo or video)'
                      : 'Attach a file'
                  }
                  aria-hidden="true"
                  tabIndex={-1}
                  onTouchStart={
                    cameraButtons
                      ? () => {
                          clearAttachHold()
                          suppressAttachClick.current = false
                          attachHoldTimer.current = window.setTimeout(() => {
                            suppressAttachClick.current = true
                            setAttachMenuOpen(true)
                          }, MESSAGE_TOUCH_HOLD_MS)
                        }
                      : undefined
                  }
                  onTouchMove={cameraButtons ? clearAttachHold : undefined}
                  onTouchEnd={
                    cameraButtons
                      ? () => {
                          clearAttachHold()
                          // The click that ends a long press follows the release
                          // at once. If this WebView sent none, drop the flag
                          // rather than swallow the next real click (a mouse or
                          // keyboard on the same device).
                          if (suppressAttachClick.current) {
                            window.setTimeout(() => {
                              suppressAttachClick.current = false
                            }, ATTACH_CLICK_GRACE_MS)
                          }
                        }
                      : undefined
                  }
                  onTouchCancel={cameraButtons ? clearAttachHold : undefined}
                  // Android raises its own context menu on a long press; this
                  // one is ours.
                  onContextMenu={
                    cameraButtons
                      ? (event) => event.preventDefault()
                      : undefined
                  }
                  onClick={(event) => {
                    if (suppressAttachClick.current) {
                      // The release that ends a long press, not a tap.
                      event.preventDefault()
                      suppressAttachClick.current = false
                      return
                    }
                    fileInput.current?.click()
                  }}
                >
                  <PaperclipIcon />
                </button>
                {/* The packaged Android app only (`needsCameraCaptureButtons`):
                  its chooser has no camera entry, and `capture` goes straight
                  to the camera, so photo and video are one input each, behind
                  this menu rather than two more buttons in a row that is already
                  tight on a phone. Each item proxies to a labelled input, the
                  same shape as the attach control. */}
                {cameraButtons && attachMenuOpen && (
                  <div
                    ref={attachMenu}
                    class="composer-attach-menu"
                    role="menu"
                    aria-label="Attach"
                  >
                    <button
                      type="button"
                      role="menuitem"
                      aria-label="Attach a file"
                      title="Attach a file"
                      onClick={() => {
                        setAttachMenuOpen(false)
                        fileInput.current?.click()
                      }}
                    >
                      <PaperclipIcon />
                    </button>
                    <button
                      type="button"
                      role="menuitem"
                      aria-label="Take a photo"
                      title="Take a photo"
                      onClick={() => {
                        setAttachMenuOpen(false)
                        photoInput.current?.click()
                      }}
                    >
                      <CameraIcon />
                    </button>
                    <button
                      type="button"
                      role="menuitem"
                      aria-label="Record a video"
                      title="Record a video"
                      onClick={() => {
                        setAttachMenuOpen(false)
                        videoInput.current?.click()
                      }}
                    >
                      <VideoIcon />
                    </button>
                  </div>
                )}
              </span>
              {cameraButtons && (
                <>
                  <input
                    ref={photoInput}
                    type="file"
                    accept="image/*"
                    capture="environment"
                    class="composer-file-input"
                    aria-label="Take a photo"
                    onChange={(event) =>
                      pickFiles(event.currentTarget, onAttach)
                    }
                  />
                  <input
                    ref={videoInput}
                    type="file"
                    accept="video/*"
                    capture="environment"
                    class="composer-file-input"
                    aria-label="Record a video"
                    onChange={(event) =>
                      pickFiles(event.currentTarget, onAttach)
                    }
                  />
                </>
              )}
            </>
          )}
          <ComposerTools
            separate={separateTools}
            onInsertEmoji={
              emojiScope === undefined ? undefined : toggleEmojiPicker
            }
            emojiButton={emojiButton}
            stickers={stickers}
            onNewPoll={onNewPoll}
          />
          {emojiSelection !== null && (
            <EmojiPicker
              anchor={emojiSelection.anchor}
              accountId={
                commandsEnabled && isSlashCommandDraft(draft)
                  ? undefined
                  : emojiScope?.accountId
              }
              roomId={
                commandsEnabled && isSlashCommandDraft(draft)
                  ? undefined
                  : emojiScope?.roomId
              }
              action="insert"
              relatedControls={() => emojiButton.current}
              restoreTo={() => textarea.current}
              onClose={() => setEmojiSelection(null)}
              onSelect={insertEmoji}
            />
          )}
          <button
            type="submit"
            class="composer-send"
            aria-label="Send"
            title="Send"
            disabled={
              checkingSticker ||
              pastingImage ||
              (draft.trim() === '' && (attachments?.items.length ?? 0) === 0)
            }
          >
            <svg
              class="composer-send-icon"
              viewBox="0 0 24 24"
              aria-hidden="true"
            >
              <path
                d="M5 12h14M13 6l6 6-6 6"
                fill="none"
                stroke="currentColor"
                stroke-linecap="round"
                stroke-linejoin="round"
                stroke-width="2"
              />
            </svg>
            <span class="composer-send-label">Send</span>
          </button>
        </div>
      </form>
      {checkingSticker && <p role="status">Checking sticker packs…</p>}
      {pastingImage && <p role="status">Reading clipboard image…</p>}
      {stickerProblem && <p role="alert">{stickerProblem}</p>}
      {pasteProblem && <p role="alert">{pasteProblem}</p>}
    </div>
  )
}

function isSlashCommandDraft(value: string): boolean {
  return value.startsWith('/') && !value.startsWith('//')
}

function slashCommandQuery(value: string): string | null {
  if (!isSlashCommandDraft(value)) {
    return null
  }
  const trimmedStart = value.trimStart()
  if (/\s/.test(trimmedStart)) {
    return null
  }
  return trimmedStart
}

function isPromiseLike<T>(
  value: T | PromiseLike<T> | undefined,
): value is PromiseLike<T> {
  return (
    value !== undefined &&
    typeof value === 'object' &&
    value !== null &&
    'then' in value &&
    typeof value.then === 'function'
  )
}

function roomCommandQuery(value: string): string | null {
  if (!isSlashCommandDraft(value)) {
    return null
  }
  const trimmedStart = value.trimStart()
  const rest = trimmedStart.slice(SLASH_COMMAND.room.length)
  if (
    !trimmedStart.startsWith(SLASH_COMMAND.room) ||
    (rest !== '' && !/^\s/.test(rest))
  ) {
    return null
  }
  return rest.trim()
}

function reactCommandEmojiQuery(
  value: string,
  caret: number,
): {
  kind: 'emoji'
  query: string
  start: number
  end: number
} | null {
  if (!isSlashCommandDraft(value)) {
    return null
  }
  const before = value.slice(0, caret)
  const match = /^(\/\S+)\s+(:?[A-Za-z0-9_+-]+)$/.exec(before)
  if (match === null) {
    return null
  }
  const commandName = canonicalSlashCommandName(match[1])
  if (commandName !== SLASH_COMMAND.react) {
    return null
  }
  const token = match[2]
  const query = token.startsWith(':') ? token.slice(1) : token
  if (query === '') {
    return null
  }
  return {
    kind: 'emoji',
    query,
    start: caret - token.length,
    end: caret,
  }
}

function slashCommandOptionId(command: SlashCommandSpec): string {
  return `composer-slash-command-${command.name.slice(1)}`
}

function commandMatchesQuery(
  command: SlashCommandSpec,
  query: string,
): boolean {
  const normalized = query.toLowerCase()
  return [command.name, ...(command.aliases ?? [])].some((candidate) =>
    candidate.toLowerCase().startsWith(normalized),
  )
}

function commandMatchesExact(
  command: SlashCommandSpec,
  query: string,
): boolean {
  const normalized = query.toLowerCase()
  return [command.name, ...(command.aliases ?? [])].some(
    (candidate) => candidate.toLowerCase() === normalized,
  )
}

function roomCompletionOptionId(room: ComposerAutocompleteOption): string {
  return `composer-room-${encodeURIComponent(room.value)}`
}

/** What an Escape dismisses: this menu for this query, not the query alone. */
function dismissKey(kind: AutocompleteKind, query: string): string {
  return `${kind}\u0000${query}`
}

function tokenCompletionOptionId(
  kind: 'mention' | 'room-reference' | 'emoji',
  option: ComposerAutocompleteOption,
): string {
  return `composer-${kind}-${encodeURIComponent(option.value)}`
}

function emojiOptionMatchesQuery(
  option: ComposerAutocompleteOption,
  query: string,
): boolean {
  return (
    option.value.replace(/^:/, '').replace(/:$/, '').toLowerCase() ===
    query.toLowerCase()
  )
}

function wholeMessageCaretTarget(
  event: JSX.TargetedKeyboardEvent<HTMLTextAreaElement>,
): number | null {
  if (event.altKey || event.shiftKey) {
    return null
  }
  const apple = isApplePlatform()
  const start =
    apple &&
    event.metaKey &&
    !event.ctrlKey &&
    (event.key === 'ArrowUp' || event.key === 'Home')
  const end =
    apple &&
    event.metaKey &&
    !event.ctrlKey &&
    (event.key === 'ArrowDown' || event.key === 'End')
  const windowsStart =
    !apple && event.ctrlKey && !event.metaKey && event.key === 'Home'
  const windowsEnd =
    !apple && event.ctrlKey && !event.metaKey && event.key === 'End'

  if (start || windowsStart) {
    return 0
  }
  if (end || windowsEnd) {
    return event.currentTarget.value.length
  }
  return null
}

function moveWholeMessageCaret(
  element: HTMLTextAreaElement,
  target: number,
): void {
  const move = () => {
    element.setSelectionRange(target, target)
    element.scrollTop = target === 0 ? 0 : element.scrollHeight
  }
  move()
  requestAnimationFrame(move)
}

function referenceTokenQuery(
  value: string,
  caret: number,
): {
  kind: 'mention' | 'room-reference' | 'emoji'
  query: string
  start: number
  end: number
} | null {
  const before = value.slice(0, caret)
  const match =
    /(^|\s)([@#][^\s@#]*)$/.exec(before) ??
    /(^|\s)(:[A-Za-z0-9_+-]+)$/.exec(before)
  if (match === null) {
    return null
  }
  const token = match[2]
  const trigger = token[0]
  if (trigger === ':') {
    return {
      kind: 'emoji',
      query: token.slice(1),
      start: caret - token.length,
      end: caret,
    }
  }
  return {
    kind: trigger === '@' ? 'mention' : 'room-reference',
    query: token.slice(1),
    start: caret - token.length,
    end: caret,
  }
}
