import { useState } from 'preact/hooks'
import { humanDuration, humanSize } from '../media/human-size'
import type { ParsedMedia } from '../media/parse-media'
import type { PreviewKind } from '../media/preview-kind'
import { useMediaBlob } from '../media/use-media-blob'
import { MediaCaption } from './MediaCaption'
import { openMediaCard } from './media-card-click'

/** The widest a tile gets, in CSS px — matches `MediaImage`'s thumbnail cap so
 *  a video and a photo in the same room line up. */
const TILE_MAX = 320

/**
 * The card for media that opens in the lightbox (ADR 0072): a video or a PDF,
 * shown as a tile you click into rather than a row of text with a button.
 *
 * The tile is a *placeholder*, not a rendered frame, and deliberately so. A
 * real poster would mean downloading the whole object just to scroll past it —
 * the cost ADR 0064 refused — and for encrypted media (the common case here)
 * the homeserver cannot generate one either, since it cannot decrypt the bytes.
 * When the sender did attach a thumbnail, that *is* shown. Element sends them
 * for video, and Axon's web client sends them for video and for a PDF's first
 * page (ADR 0142 § 7).
 */
export function MediaTile({
  accountId,
  media,
  kind,
  content,
  onOpen,
  children,
}: {
  accountId: string
  media: ParsedMedia
  /** Video and PDF use a visual tile; audio/text use the compact file card. */
  kind: PreviewKind
  /** Event `content`, so a caption with `formatted_body` can use it. */
  content?: unknown
  onOpen: () => void
  /** The download control, overlaid at the top right of the tile. */
  children?: preact.ComponentChildren
}) {
  // Lazy, not eager: this is decoration on a card that may never be looked at,
  // so it waits for the tile to near the viewport like any other thumbnail.
  // An encrypted poster is fetched whole: the server cannot thumbnail
  // encrypted media and answers 400 (`resolve_thumbnail_spec`), as
  // `useThumbnailFallback` already allows for images. A sender poster is at
  // most 800 × 600 anyway.
  const { ref, state } = useMediaBlob<HTMLDivElement>(
    accountId,
    media.thumbnailUrl,
    media.encrypted
      ? undefined
      : { thumbnail: { width: TILE_MAX, height: TILE_MAX, method: 'scale' } },
  )
  // A thumbnail that arrives but will not paint (corrupt, or a format this
  // browser lacks, from another client) counts as none, so the tile keeps its
  // glyph rather than going blank. Keyed to the URL, as a new one may decode.
  const [failedPoster, setFailedPoster] = useState<string | null>(null)
  const loaded =
    state.status === 'ready' && state.url !== undefined ? state.url : null
  const poster = loaded !== null && loaded !== failedPoster ? loaded : null

  const isVideo = kind === 'video'
  const duration = humanDuration(media.duration)
  const size = humanSize(media.size)
  const verb = isVideo ? 'Play' : 'Open'
  // A video reserves its own shape so the timeline does not jump when a poster
  // resolves; a PDF gets page-ish proportions.
  const aspect = !isVideo
    ? '4 / 3'
    : media.w !== undefined && media.h !== undefined
      ? `${media.w} / ${media.h}`
      : '16 / 9'

  return (
    <div
      class={`media-tile media-tile-${kind}`}
      data-media-preview-card=""
      onClick={(event) => openMediaCard(event, onOpen)}
    >
      <button
        type="button"
        class="media-tile-surface"
        style={{ aspectRatio: aspect, width: `${TILE_MAX}px` }}
        aria-label={`${verb} ${media.filename}`}
        aria-haspopup="dialog"
      >
        <div ref={ref} class="media-tile-poster">
          {poster !== null && (
            <img
              src={poster}
              alt=""
              decoding="async"
              onError={() => setFailedPoster(poster)}
            />
          )}
        </div>
        {/* The play glyph says what a click does; the paper glyph only stands
            in for a page, so a real first page replaces it. */}
        {(isVideo || poster === null) && (
          <span class="media-tile-glyph" aria-hidden="true">
            {isVideo ? '▶' : '📄'}
          </span>
        )}
        {!isVideo && (
          <span class="media-tile-kind" aria-hidden="true">
            PDF
          </span>
        )}
        {duration !== null && (
          <span class="media-tile-duration" aria-hidden="true">
            {duration}
          </span>
        )}
      </button>
      <div class="media-tile-footer">
        <span class="media-tile-meta">
          <span class="media-attachment-name">{media.filename}</span>
          {media.caption !== null && (
            <span class="media-attachment-caption">
              <MediaCaption
                accountId={accountId}
                caption={media.caption}
                content={content}
              />
            </span>
          )}
          {size !== null && <span class="muted">{size}</span>}
        </span>
      </div>
      {children}
    </div>
  )
}
