import { useEffect, useRef, useState } from 'preact/hooks'
import {
  loadImagePacks,
  inlineImageShortcode,
  type EmojiPacks,
  type CustomEmoji,
} from '../emoji-packs'
import { useServices } from '../services'
import { ReactionContent } from './ReactionContent'
import { moveGridFocus } from './grid-keyboard'

type Load = { id: string; data?: EmojiPacks; error?: string }

export function ImagePackPicker({
  accountId,
  roomId,
  usage = 'emoticon',
  action = 'react',
  onSelect,
}: {
  accountId: string
  roomId: string
  usage?: 'emoticon' | 'sticker'
  action?: 'insert' | 'react'
  onSelect: (image: CustomEmoji) => void
}) {
  const label = usage === 'sticker' ? 'stickers' : 'custom emoji'
  const searchLabel =
    usage === 'sticker' ? 'Search stickers' : 'Search custom emoji'
  const { api, live, auth, imagePacks } = useServices()
  const reconnects = live.reconnects.value
  const signedIn = auth.signedIn.value
  // Not part of `id`: when the packs change (ADR 0156 § 4) the old ones stay
  // until the new ones are in, so the grid keeps its focus and its place.
  const revision = imagePacks.revision(accountId)
  const [retry, setRetry] = useState(0)
  const [query, setQuery] = useState('')
  const [load, setLoad] = useState<Load | null>(null)
  const searchRef = useRef<HTMLInputElement>(null)
  const id = `${accountId}\0${roomId}\0${reconnects}\0${retry}\0${signedIn}\0${usage}`
  useEffect(() => {
    searchRef.current?.focus({ preventScroll: true })
  }, [])
  useEffect(() => {
    if (!signedIn) {
      setLoad(null)
      return
    }
    const controller = new AbortController()
    let cancelled = false
    // Packs that are shown stay, with the error above them.
    const failed = () =>
      setLoad((shown) =>
        shown?.id === id && shown.data !== undefined
          ? { id, data: shown.data, error: `Could not refresh ${label}.` }
          : { id, error: `Could not load ${label}.` },
      )
    void (async () => {
      try {
        const { data, status } = await loadImagePacks(
          api,
          accountId,
          roomId,
          usage,
          controller.signal,
        )
        if (cancelled) return
        if (!data && status === 404) {
          setLoad({
            id,
            error: `${usage === 'sticker' ? 'Stickers' : 'Custom emoji'} are unavailable for this room or server.`,
          })
          return
        }
        if (!data) {
          failed()
          return
        }
        setLoad({ id, data })
      } catch {
        if (!cancelled) failed()
      }
    })()
    return () => {
      cancelled = true
      controller.abort()
    }
  }, [api, accountId, roomId, signedIn, id, usage, label, revision])

  const current = load?.id === id ? load : null
  const data = signedIn ? current?.data : undefined
  const search = query.trim().toLocaleLowerCase()
  const insertable = (image: CustomEmoji) =>
    action !== 'insert' || inlineImageShortcode(image.shortcode) !== null
  const omitted = data?.packs.some((pack) =>
    pack.images.some((image) => !insertable(image)),
  )
  const packs =
    data?.packs
      .map((pack) => ({
        ...pack,
        images: pack.images.filter(
          (image) =>
            insertable(image) &&
            `${image.shortcode} ${image.body ?? ''} ${pack.display_name ?? ''}`
              .toLocaleLowerCase()
              .includes(search),
        ),
      }))
      .filter((pack) => pack.images.length > 0) ?? []
  return (
    <div
      class="custom-emoji-picker"
      onKeyDown={(event) => {
        if (
          event.isComposing ||
          !['ArrowDown', 'ArrowUp', 'ArrowLeft', 'ArrowRight'].includes(
            event.key,
          )
        )
          return
        const root = event.currentTarget
        const buttons = [
          ...root.querySelectorAll<HTMLButtonElement>(
            '.custom-emoji-grid button',
          ),
        ]
        const target = event.target
        if (target instanceof HTMLInputElement) {
          if (event.key === 'ArrowDown' && buttons[0]) {
            event.preventDefault()
            buttons[0].focus()
          }
          return
        }
        if (!(target instanceof HTMLButtonElement)) return
        const grid = target.closest('.custom-emoji-grid')
        if (grid) moveGridFocus(event, target, buttons, grid, searchRef.current)
      }}
    >
      <div class="custom-emoji-search">
        <input
          ref={searchRef}
          type="search"
          aria-label={searchLabel}
          placeholder={searchLabel}
          maxLength={100}
          value={query}
          onInput={(event) => setQuery(event.currentTarget.value)}
        />
        <button
          type="button"
          class="ghost custom-emoji-refresh"
          aria-label="Refresh"
          title="Refresh"
          onClick={() => setRetry((value) => value + 1)}
          disabled={!signedIn || current === null}
        >
          <svg
            viewBox="0 0 24 24"
            aria-hidden="true"
            fill="none"
            stroke="currentColor"
            strokeWidth="2"
            strokeLinecap="round"
            strokeLinejoin="round"
          >
            <path d="M20 7v5h-5" />
            <path d="M20 12a8 8 0 1 0-2.3 5.7" />
          </svg>
        </button>
      </div>
      <div
        class="custom-emoji-packs"
        aria-label={
          usage === 'sticker' ? 'Sticker packs' : 'Custom emoji packs'
        }
      >
        {!signedIn ? (
          <p role="status">Sign in to browse {label}.</p>
        ) : current === null ? (
          <p role="status">Loading {label}…</p>
        ) : null}
        {current?.error && (
          <p role="status">
            {current.error}{' '}
            <button
              type="button"
              onClick={() => setRetry((value) => value + 1)}
            >
              Retry
            </button>
          </p>
        )}
        {omitted && (
          <p role="status">Some emoji names cannot be inserted inline.</p>
        )}
        {data?.partial && <p role="status">Some {label} could not be shown.</p>}
        {data && packs.length === 0 && (
          <p role="status">
            {search
              ? `No matching ${label}.`
              : `No ${label} are available yet. Packs may still be syncing.`}
          </p>
        )}
        {packs.map((pack) => (
          <section
            key={`${pack.room_id ?? ''}\0${pack.event_type}\0${pack.state_key ?? ''}`}
          >
            <h3>
              {pack.display_name ||
                (pack.room_id === null
                  ? usage === 'sticker'
                    ? 'Personal stickers'
                    : 'Personal emoji'
                  : usage === 'sticker'
                    ? 'Room stickers'
                    : 'Room emoji')}
            </h3>
            <div class="custom-emoji-grid">
              {pack.images.map((image) => (
                <button
                  type="button"
                  key={image.shortcode}
                  title={`:${image.shortcode}:`}
                  aria-label={
                    usage === 'sticker'
                      ? `Send sticker :${image.shortcode}:`
                      : action === 'insert'
                        ? `Insert :${image.shortcode}:`
                        : `React with :${image.shortcode}:`
                  }
                  onClick={() => onSelect(image)}
                >
                  <ReactionContent
                    accountId={accountId}
                    reaction={image.url}
                    shortcode={image.shortcode}
                  />
                  <span>{image.shortcode}</span>
                </button>
              ))}
            </div>
          </section>
        ))}
      </div>
    </div>
  )
}
