import { useLayoutEffect, useRef, useState } from 'preact/hooks'
import {
  loadImagePacks,
  imageShortcodeSuggestions,
  type EmojiPacks,
} from '../emoji-packs'
import type { StickerPickerOptions } from './StickerPicker'

const SNAPSHOT_TTL_MS = 30_000

/** Reuse at most two usage snapshots within this mounted account/room scope,
 * until the account's packs change (`packRevision`, ADR 0156 § 4).
 * No global cache: unmount/sign-out drops the snapshot, and browsing/explicit
 * sends retain fresh discovery. Query prefixes always filter locally.
 */
export function useImagePackCompletions(
  options:
    | Pick<
        StickerPickerOptions,
        'api' | 'accountId' | 'roomId' | 'packRevision'
      >
    | undefined,
  query: string | null,
  usage: 'emoticon' | 'sticker',
) {
  const api = options?.api
  const accountId = options?.accountId
  const roomId = options?.roomId
  const revision = options?.packRevision?.() ?? 0
  const active = api !== undefined && query !== null
  const id = `${accountId ?? ''}\0${roomId ?? ''}`
  const [snapshot, setSnapshot] = useState<{
    id: string
    api: StickerPickerOptions['api']
    usage: 'emoticon' | 'sticker'
    data: EmojiPacks
  } | null>(null)
  const cache = useRef<{
    id: string
    api: StickerPickerOptions['api']
    revision: number
    data: Map<'emoticon' | 'sticker', { loadedAt: number; data: EmojiPacks }>
  } | null>(null)
  // Before painting, or suggestions from the cache would show a frame late.
  useLayoutEffect(() => {
    if (!api || !accountId || !roomId) {
      cache.current = null
      setSnapshot(null)
      return
    }
    if (cache.current?.id !== id || cache.current.api !== api) {
      cache.current = { id, api, revision, data: new Map() }
      setSnapshot(null)
    }
    const changed = cache.current.revision !== revision
    if (changed) {
      cache.current.revision = revision
      cache.current.data.clear()
    }
    if (!active) {
      // The next query must not start with packs that may be out of date by
      // then: the composer would choose one of them.
      setSnapshot(null)
      return
    }
    const current = cache.current
    const cached = current.data.get(usage)
    if (cached && Date.now() - cached.loadedAt < SNAPSHOT_TTL_MS) {
      setSnapshot({ id, api, usage, data: cached.data })
      return
    }
    // A change while the suggestions are open keeps them until the new ones
    // are in: if they went and came back, Enter could pick another one.
    if (!changed) setSnapshot(null)
    const controller = new AbortController()
    let cancelled = false
    void loadImagePacks(api, accountId, roomId, usage, controller.signal)
      .then(({ data }) => {
        if (cancelled) return
        if (data) current.data.set(usage, { loadedAt: Date.now(), data })
        setSnapshot(data ? { id, api, usage, data } : null)
      })
      .catch(() => {
        // Unicode suggestions stay usable; Send reports discovery failures.
        if (!cancelled) setSnapshot(null)
      })
    return () => {
      cancelled = true
      controller.abort()
    }
  }, [api, accountId, roomId, active, id, usage, revision])
  const loaded =
    active &&
    snapshot?.id === id &&
    snapshot.api === api &&
    snapshot.usage === usage
  return {
    /** Whether the packs are in, with or without a match among them. */
    loaded,
    matches: loaded
      ? imageShortcodeSuggestions(snapshot.data, query, usage)
      : [],
  }
}
