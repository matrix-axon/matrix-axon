import type { ComponentChildren } from 'preact'
import { useEffect, useRef, useState } from 'preact/hooks'
import {
  previewFailureMessage,
  type ComposerPreviewCard,
} from '../composer-link-previews'
import type { PreviewThumbnail } from '../link-preview-send'
import { LinkPreviewText, MessagePreviewThumb } from './LinkPreviews'

/** An object url for a card's thumbnail bytes, revoked with the card. */
function useThumbnailUrl(image: PreviewThumbnail | null): string | null {
  const [url, setUrl] = useState<string | null>(null)
  useEffect(() => {
    if (image === null) {
      setUrl(null)
      return
    }
    const next = URL.createObjectURL(
      new Blob([image.bytes], { type: image.mimeType }),
    )
    setUrl(next)
    return () => URL.revokeObjectURL(next)
  }, [image])
  return url
}

function CardBody({
  card,
  accountId,
  children,
}: {
  card: ComposerPreviewCard
  /** Whose media a message's own card reads its image as. */
  accountId?: string
  /** The card's action, below its text. */
  children?: ComponentChildren
}) {
  const { state } = card
  const ready = state.status === 'ready' ? state.result : null
  const thumbnail = useThumbnailUrl(ready?.image ?? null)
  if (state.status === 'kept')
    return (
      <>
        {state.preview.image !== null && accountId !== undefined && (
          <MessagePreviewThumb
            accountId={accountId}
            image={state.preview.image}
          />
        )}
        <span class="composer-link-preview-text">
          <LinkPreviewText preview={state.preview} />
          {children}
        </span>
      </>
    )
  if (ready !== null)
    return (
      <>
        {thumbnail !== null && (
          <img class="composer-link-preview-thumb" src={thumbnail} alt="" />
        )}
        <span class="composer-link-preview-text">
          <LinkPreviewText
            preview={{
              hostname: card.hostname,
              siteName: ready.siteName,
              title: ready.title,
              description: ready.description,
            }}
          />
          {ready.imageLost && (
            <span class="muted">Preview image unavailable</span>
          )}
          {children}
        </span>
      </>
    )
  // Not ready: the send would go out without this card (ADR 0132 § 6), so
  // the card says so in words as well as in its dashed outline.
  const pending = state.status === 'waiting' || state.status === 'loading'
  return (
    <>
      {pending && (
        <span class="composer-link-preview-skeleton" aria-hidden="true" />
      )}
      <span class="composer-link-preview-text">
        <span class="link-preview-host">{card.hostname}</span>
        {pending && (
          <span
            class="composer-link-preview-skeleton-line"
            aria-hidden="true"
          />
        )}
        <span class="composer-link-preview-status">{statusLine(card)}</span>
        <PendingDetail state={state} />
        {children}
      </span>
    </>
  )
}

/**
 * Whether a card that is not ready may still be attached: "yet" only while a
 * lookup is running, and the final wording only when nothing is left to try.
 */
function statusLine(card: ComposerPreviewCard): string {
  switch (card.state.status) {
    case 'waiting':
    case 'loading':
      return 'Not attached yet'
    case 'failed':
      return card.canAskHomeserver ? 'Not attached' : 'Preview won’t be sent'
    default:
      // An offer: nothing happens until the user asks the homeserver.
      return 'Not attached'
  }
}

/** What a card without a preview is waiting for, or why it has none. */
function PendingDetail({ state }: { state: ComposerPreviewCard['state'] }) {
  return state.status === 'waiting' ||
    (state.status === 'loading' && state.source === 'device') ? (
    <span class="muted">Loading preview…</span>
  ) : state.status === 'loading' ? (
    <span class="muted">Asking your homeserver…</span>
  ) : state.status === 'failed' ? (
    <span class="muted">{previewFailureMessage(state.failure)}</span>
  ) : (
    <span class="muted">
      Your homeserver can preview this link. It will see the link, even in an
      encrypted room.
    </span>
  )
}

/**
 * How a card looks, by whether a send now would carry it (ADR 0132 § 6):
 * `ready` and `kept` are what a send takes; `loading`, `offer` and `failed`
 * are not, and are drawn unfinished. (A send can still leave a ready card or
 * its image off a message too large for it, in `planLinkPreviews`.)
 */
function cardLook(
  state: ComposerPreviewCard['state'],
): 'ready' | 'kept' | 'loading' | 'offer' | 'failed' {
  switch (state.status) {
    case 'ready':
    case 'kept':
    case 'offer':
    case 'failed':
      return state.status
    case 'waiting':
    case 'loading':
      return 'loading'
  }
}

const attached = (card: ComposerPreviewCard) =>
  card.state.status === 'ready' || card.state.status === 'kept'

/**
 * The ready cards this strip has watched turn ready, which flash once as
 * they turn solid. A card that was ready when it first appeared here (a
 * draft restored on remount or from another device, a cached link) was never
 * drawn dashed, so it has nothing to announce. A card stays in the set while
 * it is ready, so a re-render does not cut its flash short.
 */
function useTurnedReady(
  cards: readonly ComposerPreviewCard[],
): ReadonlySet<string> {
  const seen = useRef(new Map<string, 'pending' | 'turned-ready'>())
  const present = new Set<string>()
  for (const card of cards) {
    present.add(card.identity)
    const status = card.state.status
    if (status === 'ready') {
      if (seen.current.has(card.identity))
        seen.current.set(card.identity, 'turned-ready')
    } else if (status === 'kept') seen.current.delete(card.identity)
    else seen.current.set(card.identity, 'pending')
  }
  for (const identity of seen.current.keys())
    if (!present.has(identity)) seen.current.delete(identity)
  return new Set(
    [...seen.current].flatMap(([identity, mark]) =>
      mark === 'turned-ready' ? [identity] : [],
    ),
  )
}

/**
 * The composer's preview cards (ADR 0132 § 5): what will be sent with the
 * message, each with an X that discards it. A card that has no preview may
 * offer the homeserver, which is asked from that button, or, under
 * `homeserver-auto`, on its own before the card appears ready.
 */
export function ComposerLinkPreviews({
  cards,
  accountId,
  onDiscard,
  onAskHomeserver,
}: {
  cards: readonly ComposerPreviewCard[]
  /** The account an edited message's cards load their images as. */
  accountId?: string
  onDiscard(identity: string): void
  onAskHomeserver(identity: string): void
}) {
  const turnedReady = useTurnedReady(cards)
  if (cards.length === 0) return null
  return (
    <ul
      class="composer-link-previews"
      aria-label="Link previews to send"
      // The strip's accent bar promises the cards go with the message: it
      // is dashed while any of them would not.
      data-pending={cards.every(attached) ? undefined : ''}
    >
      {cards.map((card) => (
        <li
          key={card.identity}
          class="composer-link-preview"
          data-state={cardLook(card.state)}
          data-turned-ready={turnedReady.has(card.identity) ? '' : undefined}
          aria-busy={
            card.state.status === 'waiting' || card.state.status === 'loading'
          }
        >
          <CardBody card={card} accountId={accountId}>
            {card.canAskHomeserver && (
              <button
                type="button"
                class="composer-link-preview-ask"
                onClick={() => onAskHomeserver(card.identity)}
              >
                {card.state.status === 'failed' &&
                card.state.failure.source === 'homeserver'
                  ? 'Try again'
                  : 'Try homeserver'}
              </button>
            )}
          </CardBody>
          <button
            type="button"
            class="composer-link-preview-remove"
            aria-label={`Remove the preview of ${card.hostname}`}
            title="Send without this preview"
            onClick={() => onDiscard(card.identity)}
          >
            ✕
          </button>
        </li>
      ))}
    </ul>
  )
}
