import type { ComponentChildren } from 'preact'
import {
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'preact/hooks'
import {
  currentEmojiEntries,
  emojiNameMap,
  hasEmojiCandidate,
  loadEmojiEntries,
} from '../emoji'
import { highlightCode } from '../code/highlight'
import { matchUrls } from '../html/linkify'
import {
  localRoomPath,
  parseMatrixRoomReference,
  resolveMatrixToRoomLink,
  resolveMatrixToUserLink,
} from '../matrix-to'
import { renderMatrixHtml, SPOILER_CLASS } from '../html/sanitize'
import type { MediaHandle } from '../media/media-service'
import type { ParsedMedia } from '../media/parse-media'
import { useServices } from '../services'
import { userIdDisplay, type RoomDto } from '../stores/room-list'
import type { RoomsStore } from '../stores/rooms'
import { appPathnameOf, appPathOf, navigate } from '../app-base'
import { Lightbox, LightboxImage } from './Lightbox'

const EMPTY_EMOJI_NAMES: ReadonlyMap<string, string> = new Map()

type GraphemeSegment = {
  segment: string
}

type SegmenterLike = {
  segment(input: string): Iterable<GraphemeSegment>
}

type IntlWithSegmenter = typeof Intl & {
  Segmenter?: new (
    locale?: string,
    options?: { granularity?: 'grapheme' },
  ) => SegmenterLike
}

/**
 * The display name a pill should show for `userId`, or `null` when the lookup
 * only has the `@localpart` / raw-id fallback (the members store answers with
 * those for a user it does not know). Matrix names are per room, so callers
 * pass the room's own `MembersStore.displayName`.
 */
function pillDisplayName(
  userId: string,
  resolveName: ((userId: string) => string) | undefined,
): string | null {
  const name = resolveName?.(userId)?.trim()
  if (
    name === undefined ||
    name === '' ||
    name === userId ||
    name === userIdDisplay(userId)
  ) {
    return null
  }
  return name
}

/**
 * Every user id a body links to through matrix.to, in order of appearance.
 * The id is taken before decoding, because clients emit both `@adam:hs` and
 * `%40adam%3Ahs` and `parseMatrixToTarget` accepts either. An id this scan
 * misses just keeps the sender's label.
 */
function mentionedUserIds(...texts: readonly unknown[]): string[] {
  const ids = new Set<string>()
  for (const text of texts) {
    if (typeof text !== 'string') {
      continue
    }
    for (const match of text.matchAll(
      /https:\/\/matrix\.to\/#\/([^"'<>\s?/]+)/gi,
    )) {
      try {
        const id = decodeURIComponent(match[1])
        if (id.startsWith('@')) {
          ids.add(id)
        }
      } catch {
        // A malformed escape is not a user id; the resolver rejects it too.
      }
    }
  }
  return [...ids]
}

type EmojiTextPart = {
  text: string
  title?: string
}

/**
 * Linkify bare URLs in plain text, as VNodes — never via innerHTML, so the
 * text needs no escaping. Formatted bodies get the same treatment inside
 * the sanitizer (`linkifyDomTree`).
 */
function linkify(
  text: string,
  context: {
    accountId: string
    rooms: readonly RoomDto[]
    roomTitles: ReadonlyMap<string, string>
    resolveName?: (userId: string) => string
  },
  emojiNames: ReadonlyMap<string, string>,
): ComponentChildren {
  const matches = matchUrls(text)
  if (matches.length === 0) {
    return emojiTooltippedText(text, emojiNames)
  }
  const parts: ComponentChildren[] = []
  let last = 0
  for (const { url, start, end } of matches) {
    if (start > last) {
      parts.push(...emojiTooltippedParts(text.slice(last, start), emojiNames))
    }
    const userLink = resolveMatrixToUserLink(url, '', { localDm: true })
    const roomLink =
      userLink === null ? resolveMatrixToRoomLink(url, context) : null
    parts.push(
      userLink !== null ? (
        <a
          class="mention-pill"
          href={userLink.href}
          title={`Open DM with ${userLink.userId}`}
        >
          {pillDisplayName(userLink.userId, context.resolveName) ??
            userLink.label}
        </a>
      ) : roomLink !== null ? (
        <a
          class={`room-pill${roomLink.action === 'join' ? ' join-pill' : ''}${roomLink.isEventLink ? ' event-pill' : ''}`}
          href={roomLink.href}
          title={roomPillTitle(roomLink)}
        >
          {roomLink.label}
        </a>
      ) : (
        <a href={url} target="_blank" rel="noopener noreferrer">
          {url}
        </a>
      ),
    )
    last = end
  }
  if (last < text.length) {
    parts.push(...emojiTooltippedParts(text.slice(last), emojiNames))
  }
  return parts
}

function roomPillTitle(roomLink: {
  action: 'open' | 'join'
  isEventLink: boolean
}): string {
  if (roomLink.action === 'join') {
    return roomLink.isEventLink ? 'Join room and jump to message' : 'Join room'
  }
  return roomLink.isEventLink
    ? 'Open existing room at this message'
    : 'Open existing room'
}

/**
 * Route a click on a room link inside the app: a local link navigates, and a
 * Matrix link to a room the account has not joined joins it first. Shared with
 * Matrix-link cards (`MatrixLinkCards`), which pass their own `selector`.
 */
export function routeRoomPillClick(
  event: MouseEvent,
  accountId: string,
  rooms: RoomsStore,
  onError: (message: string) => void,
  selector = 'a.room-pill',
): boolean {
  if (
    event.defaultPrevented ||
    event.button !== 0 ||
    event.ctrlKey ||
    event.metaKey ||
    event.altKey ||
    event.shiftKey
  ) {
    return false
  }
  const anchor = (event.target as Element | null)?.closest?.(selector)
  if (!(anchor instanceof HTMLAnchorElement)) {
    return false
  }
  if (anchor.target !== '' || anchor.download !== '') {
    return false
  }
  const sameOrigin = anchor.origin === window.location.origin
  // A same-origin link outside this instance's base (another instance on the
  // origin) is not ours to route; the browser follows it.
  const path = sameOrigin ? appPathOf(anchor.href) : null
  if (sameOrigin && path === null) {
    return false
  }
  event.preventDefault()
  if (!sameOrigin) {
    const reference = parseMatrixRoomReference(anchor.href)
    if (reference === null) {
      return true
    }
    void rooms
      .joinRoom(accountId, reference.roomIdOrAlias, reference.serverNames)
      .then((result) => {
        if (!result.ok) {
          onError(
            `Could not join ${reference.roomIdOrAlias}: ${result.message}`,
          )
          return
        }
        navigate(localRoomPath(accountId, result.roomId, reference.eventId))
      })
    return true
  }
  navigate(path!)
  return true
}

function routeLocalMentionPillClick(
  event: MouseEvent,
  accountId: string,
  rooms: RoomsStore,
): boolean {
  if (
    event.defaultPrevented ||
    event.button !== 0 ||
    event.ctrlKey ||
    event.metaKey ||
    event.altKey ||
    event.shiftKey
  ) {
    return false
  }
  const anchor = (event.target as Element | null)?.closest?.('a.mention-pill')
  if (!(anchor instanceof HTMLAnchorElement)) {
    return false
  }
  if (
    anchor.target !== '' ||
    anchor.download !== '' ||
    anchor.origin !== window.location.origin ||
    // The resolved href carries the base; compare the app path (ADR 0144 § 4).
    appPathnameOf(anchor.href) !== '/rooms/dm'
  ) {
    return false
  }
  const userId = new URL(anchor.href).searchParams.get('user')
  if (userId === null || !userId.startsWith('@')) {
    return false
  }
  event.preventDefault()
  // preact-iso follows the href from a window listener and ignores
  // defaultPrevented, so the click has to stop before it reaches window.
  // Otherwise /rooms/dm opens before createDm can select an existing room.
  event.stopPropagation()
  const fallback = appPathOf(anchor.href) ?? '/rooms/dm'
  void rooms.createDm(accountId, userId).then((result) => {
    navigate(
      result.ok ? localRoomPath(accountId, result.roomId, null) : fallback,
    )
  })
  return true
}

function emojiTooltippedText(
  text: string,
  emojiNames: ReadonlyMap<string, string>,
): ComponentChildren {
  const parts = emojiTooltippedParts(text, emojiNames)
  return parts.length === 1 && typeof parts[0] === 'string' ? parts[0] : parts
}

function emojiTooltippedParts(
  text: string,
  emojiNames: ReadonlyMap<string, string>,
): ComponentChildren[] {
  return emojiTextParts(text, emojiNames).map((part) =>
    part.title === undefined ? (
      part.text
    ) : (
      <span class="emoji-tooltip" title={part.title}>
        {part.text}
      </span>
    ),
  )
}

function addEmojiTooltipsToHtml(
  html: string,
  emojiNames: ReadonlyMap<string, string>,
): string {
  if (emojiNames.size === 0 || !hasEmojiCandidate(html)) {
    return html
  }
  const template = document.createElement('template')
  template.innerHTML = html
  const walker = document.createTreeWalker(
    template.content,
    NodeFilter.SHOW_TEXT,
  )
  const textNodes: Text[] = []
  let node = walker.nextNode()
  while (node !== null) {
    textNodes.push(node as Text)
    node = walker.nextNode()
  }
  for (const textNode of textNodes) {
    if (textNode.parentElement?.closest('a, code, pre') != null) {
      continue
    }
    const parts = emojiTextParts(textNode.data, emojiNames)
    if (parts.every((part) => part.title === undefined)) {
      continue
    }
    const fragment = document.createDocumentFragment()
    for (const part of parts) {
      if (part.title === undefined) {
        fragment.append(part.text)
        continue
      }
      const span = document.createElement('span')
      span.className = 'emoji-tooltip'
      span.title = part.title
      span.textContent = part.text
      fragment.append(span)
    }
    textNode.replaceWith(fragment)
  }
  return template.innerHTML
}

function emojiTextParts(
  text: string,
  emojiNames: ReadonlyMap<string, string>,
): EmojiTextPart[] {
  if (emojiNames.size === 0 || !hasEmojiCandidate(text)) {
    return [{ text }]
  }
  const parts: EmojiTextPart[] = []
  let pending = ''
  for (const segment of graphemeSegments(text)) {
    const title = emojiNames.get(normalizeTooltipEmoji(segment))
    if (title === undefined) {
      pending += segment
      continue
    }
    if (pending !== '') {
      parts.push({ text: pending })
      pending = ''
    }
    parts.push({ text: segment, title })
  }
  if (pending !== '') {
    parts.push({ text: pending })
  }
  return parts.length === 0 ? [{ text }] : parts
}

function graphemeSegments(text: string): string[] {
  const Segmenter = (Intl as IntlWithSegmenter).Segmenter
  if (Segmenter === undefined) {
    return Array.from(text)
  }
  return [
    ...new Segmenter(undefined, { granularity: 'grapheme' }).segment(text),
  ].map((segment) => segment.segment)
}

function normalizeTooltipEmoji(emoji: string): string {
  return emoji.replaceAll('\uFE0F', '')
}

/**
 * A message body: sanitized Matrix HTML when the event carries
 * `format: "org.matrix.custom.html"`, plain text (with bare URLs linkified)
 * otherwise. Spoilers render hidden and reveal on click / Enter (ADR 0046,
 * M-W5).
 */
export function FormattedBody({
  accountId,
  body,
  content,
  className,
  hideImages = false,
  resolveName,
}: {
  accountId: string
  body: string | null | undefined
  content: unknown
  className?: string
  /** Members-store lookup (`MembersStore.displayName`): user pills show the
   *  member's current display name instead of the Matrix id. */
  resolveName?: (userId: string) => string
  /** Collapsed timelines retain inline custom emoji and image alt text. */
  hideImages?: boolean
}) {
  const { media, rooms } = useServices()
  const rootRef = useRef<HTMLSpanElement>(null)
  const [roomLinkError, setRoomLinkError] = useState<string | null>(null)
  const [openImage, setOpenImage] = useState<{
    accountId: string
    media: ParsedMedia
    opener: HTMLButtonElement
  } | null>(null)
  const roomList = rooms.rooms.value
  const roomTitles = rooms.titles.value
  const formattedBody = (
    content as { formatted_body?: unknown } | null | undefined
  )?.formatted_body
  const bodyHasEmoji =
    hasEmojiCandidate(body) ||
    (typeof formattedBody === 'string' && hasEmojiCandidate(formattedBody))
  const [emojiEntries, setEmojiEntries] = useState(() => currentEmojiEntries())
  useEffect(() => {
    if (!bodyHasEmoji) {
      return
    }
    let cancelled = false
    void loadEmojiEntries().then((entries) => {
      if (!cancelled) {
        setEmojiEntries(entries)
      }
    })
    return () => {
      cancelled = true
    }
  }, [bodyHasEmoji])
  const emojiNames = useMemo(
    () => (bodyHasEmoji ? emojiNameMap(emojiEntries) : EMPTY_EMOJI_NAMES),
    [bodyHasEmoji, emojiEntries],
  )
  // `resolveName` reads signals, which a memo that does not rerun cannot see
  // change. So the mentioned names are resolved on every render, outside the
  // memo below: that subscribes this render to the roster, and the memo then
  // depends only on `pillNames`, whose identity changes when a name does. That
  // also keeps an inline `resolveName` from re-running the sanitizer.
  const mentionedIds = useMemo(
    () => mentionedUserIds(formattedBody, body),
    [formattedBody, body],
  )
  const pillNamesKey = JSON.stringify(
    mentionedIds.flatMap((userId) => {
      const name = pillDisplayName(userId, resolveName)
      return name === null ? [] : [[userId, name]]
    }),
  )
  const pillNames = useMemo(
    () =>
      new Map<string, string>(JSON.parse(pillNamesKey) as [string, string][]),
    [pillNamesKey],
  )
  const html = useMemo(() => {
    const roomLinkContext = {
      accountId,
      rooms: roomList,
      roomTitles,
    }
    const c = content as
      { format?: unknown; formatted_body?: unknown } | null | undefined
    if (
      c?.format === 'org.matrix.custom.html' &&
      typeof c.formatted_body === 'string'
    ) {
      let rendered = renderMatrixHtml(c.formatted_body, {
        resolveUserLink: (href, label) => {
          const link = resolveMatrixToUserLink(href, label, { localDm: true })
          const name = link === null ? undefined : pillNames.get(link.userId)
          return link !== null && name !== undefined
            ? { ...link, label: name }
            : link
        },
        resolveRoomLink: (href, label) =>
          resolveMatrixToRoomLink(href, roomLinkContext, label),
      })
      if (hideImages) {
        const template = document.createElement('template')
        template.innerHTML = rendered
        for (const img of template.content.querySelectorAll(
          'img:not([data-mx-emoticon])',
        )) {
          img.replaceWith(
            document.createTextNode(img.getAttribute('alt') ?? '[image]'),
          )
        }
        rendered = template.innerHTML
      }
      return bodyHasEmoji
        ? addEmojiTooltipsToHtml(rendered, emojiNames)
        : rendered
    }
    return null
  }, [
    content,
    accountId,
    roomList,
    roomTitles,
    bodyHasEmoji,
    emojiNames,
    hideImages,
    pillNames,
  ])

  // An edit can replace the thumbnail DOM while the reader is viewing the
  // original. Clear the selection when formatted images leave this surface.
  const selectedImage =
    html !== null && !hideImages && openImage?.accountId === accountId
      ? openImage
      : null
  if (selectedImage !== openImage) {
    setOpenImage(null)
  }

  // Resolve inline `<img data-mxc>` (the sanitizer moved a safe `mxc://` src
  // here) to authenticated blob URLs after mount. This is imperative DOM
  // because the subtree came from `dangerouslySetInnerHTML`; each handle is
  // released on cleanup so the blob can be revoked. A failed acquire leaves the
  // `<img>` srcless, so its `alt` renders.
  useLayoutEffect(() => {
    const root = rootRef.current
    if (root === null || html === null) {
      return
    }
    const handles: MediaHandle[] = []
    const imageButtons: HTMLButtonElement[] = []
    // Captions can also render inside a viewer that already owns focus.
    const canOpenImages = root.closest('[role="dialog"]') === null
    let cancelled = false
    for (const img of root.querySelectorAll<HTMLImageElement>(
      'img[data-mxc]',
    )) {
      const mxc = img.getAttribute('data-mxc')
      if (mxc === null) {
        continue
      }
      void media.acquire(accountId, mxc).then((handle) => {
        if (cancelled) {
          handle.release()
          return
        }
        handles.push(handle)
        if (!handle.result.ok) {
          return
        }
        img.src = handle.result.url
        // The HTML owns links and spoilers. Give standalone pictures a
        // native button so they can also open the viewer from the keyboard.
        if (
          !canOpenImages ||
          img.matches(`[data-mx-emoticon], a *, .${SPOILER_CLASS} *`)
        ) {
          return
        }
        const button = document.createElement('button')
        button.type = 'button'
        button.className = 'media-open'
        button.setAttribute(
          'aria-label',
          img.alt ? `Open image: ${img.alt}` : 'Open image',
        )
        button.onclick = () =>
          setOpenImage({
            accountId,
            opener: button,
            media: {
              kind: 'image',
              url: mxc,
              thumbnailUrl: null,
              filename: img.alt || 'Image',
              caption: null,
              encrypted: false,
            },
          })
        img.replaceWith(button)
        button.append(img)
        imageButtons.push(button)
      })
    }
    return () => {
      cancelled = true
      for (const button of imageButtons) {
        button.replaceWith(...button.childNodes)
      }
      for (const handle of handles) {
        handle.release()
      }
    }
  }, [media, accountId, html])

  // Syntax-highlight fenced code blocks (ADR 0073). The sanitizer already
  // preserves spec-shaped `language-*` classes on `<code>`, which is the only
  // signal Matrix gives for a block's language. Same imperative shape as the
  // image resolution above, and for the same reason: the subtree came from
  // `dangerouslySetInnerHTML`.
  useLayoutEffect(() => {
    const root = rootRef.current
    if (root === null || html === null) {
      return
    }
    let cancelled = false
    for (const el of root.querySelectorAll<HTMLElement>('pre code[class]')) {
      const declared = [...el.classList]
        .find((cls) => cls.startsWith('language-'))
        ?.slice('language-'.length)
      if (declared === undefined) {
        continue
      }
      const source = el.textContent ?? ''
      void highlightCode(source, declared).then((highlighted) => {
        // `textContent` still matching guards the race where the effect re-ran
        // for new content before this resolved.
        if (!cancelled && highlighted !== null && el.textContent === source) {
          el.innerHTML = highlighted
          el.classList.add('hljs')
        }
      })
    }
    return () => {
      cancelled = true
    }
  }, [html])

  if (html === null) {
    const roomLinkContext = {
      accountId,
      rooms: roomList,
      roomTitles,
      resolveName,
    }
    return (
      <>
        <span
          class={
            className === undefined ? 'body-text' : `body-text ${className}`
          }
          onClick={(event) => {
            setRoomLinkError(null)
            if (!routeLocalMentionPillClick(event, accountId, rooms)) {
              routeRoomPillClick(event, accountId, rooms, setRoomLinkError)
            }
          }}
        >
          {linkify(body ?? '', roomLinkContext, emojiNames)}
        </span>
        {roomLinkError !== null && (
          <span class="event-copy-status error" role="alert">
            {roomLinkError}
          </span>
        )}
      </>
    )
  }

  const toggleSpoiler = (target: EventTarget | null) => {
    const spoiler = (target as Element | null)?.closest?.(`.${SPOILER_CLASS}`)
    if (spoiler !== null && spoiler !== undefined) {
      spoiler.classList.toggle('spoiler-revealed')
    }
  }

  return (
    <>
      <span
        class={className === undefined ? 'body-html' : `body-html ${className}`}
        ref={rootRef}
        // Sanitized by renderMatrixHtml (DOMPurify + Matrix allowlist).
        dangerouslySetInnerHTML={{ __html: html }}
        onClick={(event) => {
          setRoomLinkError(null)
          if (
            !routeLocalMentionPillClick(event, accountId, rooms) &&
            !routeRoomPillClick(event, accountId, rooms, setRoomLinkError)
          ) {
            toggleSpoiler(event.target)
          }
        }}
        onKeyDown={(event) => {
          if (event.key === 'Enter' || event.key === ' ') {
            toggleSpoiler(event.target)
          }
        }}
      />
      {roomLinkError !== null && (
        <span class="event-copy-status error" role="alert">
          {roomLinkError}
        </span>
      )}
      {selectedImage !== null && (
        <Lightbox
          label={selectedImage.media.filename}
          caption={null}
          onClose={() => setOpenImage(null)}
          restoreTo={() => {
            if (selectedImage.opener.isConnected) return selectedImage.opener
            const buttons =
              rootRef.current?.querySelectorAll<HTMLButtonElement>(
                '.media-open',
              )
            return (
              Array.from(buttons ?? []).find(
                (button) =>
                  button.firstElementChild?.getAttribute('data-mxc') ===
                  selectedImage.media.url,
              ) ?? null
            )
          }}
        >
          <LightboxImage accountId={accountId} media={selectedImage.media} />
        </Lightbox>
      )}
    </>
  )
}
