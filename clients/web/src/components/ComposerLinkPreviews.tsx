import type { ComponentChildren } from 'preact'
import { useEffect, useState } from 'preact/hooks'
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
        <span class="composer-link-preview-status">
          {state.status === 'failed'
            ? 'Preview won’t be sent'
            : 'Not attached yet'}
        </span>
        <PendingDetail state={state} />
        {children}
      </span>
    </>
  )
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
 * `ready` and `kept` go with the message; `loading`, `offer` and `failed` do
 * not, and are drawn unfinished.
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
 * The composer's preview cards (ADR 0132 § 5): what will be sent with the
 * message, each with an X that discards it. A card that has no preview may
 * offer the homeserver, which is asked only from that button.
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
