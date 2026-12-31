import type { ApiClient } from './api/client'
import type { components } from './api/schema'
import { customReactionMxc, reactionShortcode } from './custom-reactions'

export type EmojiPack = components['schemas']['EmojiPackDto']
export type CustomEmoji = components['schemas']['CustomEmojiDto']
export type EmojiPacks = components['schemas']['RoomEmojiPacksDto']

function object(value: unknown): Record<string, unknown> | null {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : null
}

function text(value: unknown, max: number): string | null {
  return typeof value === 'string' &&
    value.length <= max &&
    !/\p{Cc}/u.test(value)
    ? value
    : null
}

/** Bound rendering even when a server returns malformed or excessive data. */
export function parseEmojiPacks(
  value: unknown,
  usage: 'emoticon' | 'sticker' = 'emoticon',
): EmojiPacks {
  const root = object(value)
  if (!root || !Array.isArray(root.packs))
    throw new Error('Invalid emoji pack response')
  let partial = root.partial === true || root.packs.length > 65
  let remaining = 1000
  const packs: EmojiPack[] = []
  for (const raw of root.packs.slice(0, 65)) {
    if (remaining === 0) {
      partial = true
      break
    }
    const pack = object(raw)
    if (
      !pack ||
      !Array.isArray(pack.images) ||
      ![
        'm.room.image_pack',
        'im.ponies.room_emotes',
        'im.ponies.user_emotes',
      ].includes(String(pack.event_type)) ||
      !(pack.room_id === null || typeof pack.room_id === 'string') ||
      !(pack.state_key === null || typeof pack.state_key === 'string')
    ) {
      partial = true
      continue
    }
    let packPartial = pack.partial === true || pack.images.length > 512
    const images: CustomEmoji[] = []
    const names = new Set<string>()
    for (const rawImage of pack.images.slice(0, 512)) {
      if (remaining === 0) {
        packPartial = true
        break
      }
      const image = object(rawImage)
      const shortcode = reactionShortcode(image?.shortcode)
      const url =
        typeof image?.url === 'string' ? customReactionMxc(image.url) : null
      if (shortcode === null || url === null || names.has(shortcode)) {
        packPartial = true
        continue
      }
      names.add(shortcode)
      const emoticon = image?.emoticon !== false
      const sticker = image?.sticker === true
      if (usage === 'emoticon' ? !emoticon : !sticker) continue
      images.push({
        shortcode,
        url,
        body: text(image?.body, 1024),
        emoticon,
        sticker,
        info: parseStickerInfo(image?.info),
      })
      remaining--
    }
    partial ||= packPartial
    packs.push({
      room_id: pack.room_id as string | null,
      state_key: pack.state_key as string | null,
      event_type: pack.event_type as string,
      event_id: text(pack.event_id, 2048),
      display_name: text(pack.display_name, 256),
      avatar_url: null,
      // Older servers send neither field; nothing reads them yet.
      source:
        (['personal', 'enabled', 'room', 'space'] as const).find(
          (source) => source === pack.source,
        ) ?? (pack.room_id === null ? 'personal' : 'room'),
      enabled: pack.enabled === true,
      images,
      partial: packPartial,
    })
  }
  return { packs, partial }
}

/** Only bounded known ImageInfo fields enter a send. */
function parseStickerInfo(value: unknown): CustomEmoji['info'] {
  const raw = object(value)
  if (!raw) return null
  const info: NonNullable<CustomEmoji['info']> = {}
  for (const key of ['w', 'h', 'size'] as const) {
    const limit = key === 'size' ? 104857600 : 16384
    const n = raw[key]
    if (
      typeof n === 'number' &&
      Number.isSafeInteger(n) &&
      n <= limit &&
      n >= (key === 'size' ? 0 : 1)
    )
      info[key] = n
  }
  if (
    typeof raw.mimetype === 'string' &&
    ['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(
      raw.mimetype,
    )
  )
    info.mimetype = raw.mimetype
  if (typeof raw.is_animated === 'boolean') info.is_animated = raw.is_animated
  return info
}

/** Keep sticker names and metadata consistent across room and thread sends. */
export function stickerFromImage(image: CustomEmoji) {
  return {
    url: image.url,
    body: image.body?.trim() ? image.body : image.shortcode,
    info: image.info,
  }
}

/** Shared discovery for picker browsing and explicit shortcode sends. */
export async function loadImagePacks(
  api: ApiClient,
  accountId: string,
  roomId: string,
  usage: 'emoticon' | 'sticker',
  signal: AbortSignal,
) {
  const controller = new AbortController()
  const abort = () => controller.abort()
  if (signal.aborted) controller.abort()
  else signal.addEventListener('abort', abort, { once: true })
  const deadline = setTimeout(abort, 10_000)
  try {
    const { data, response } = await api.GET(
      '/v1/accounts/{account_id}/rooms/{room_id}/emoji-packs',
      {
        params: {
          path: { account_id: accountId, room_id: roomId },
          query: usage === 'sticker' ? { usage: 'sticker' } : undefined,
        },
        signal: controller.signal,
      },
    )
    return {
      data: data ? parseEmojiPacks(data.data, usage) : undefined,
      status: response.status,
    }
  } finally {
    clearTimeout(deadline)
    signal.removeEventListener('abort', abort)
  }
}

/** Only a complete, standalone token can become a standalone Matrix sticker. */
export function standaloneStickerShortcode(body: string): string | null {
  const value = body.trim()
  if (value.length > 1026) return null
  return /^:([^:\r\n]+):$/u.exec(value)?.[1] ?? null
}

export async function lookupImageShortcode(
  api: ApiClient,
  accountId: string,
  roomId: string,
  shortcode: string,
  signal: AbortSignal,
  usage: 'emoticon' | 'sticker' = 'sticker',
): Promise<CustomEmoji | null> {
  const { data, status } = await loadImagePacks(
    api,
    accountId,
    roomId,
    usage,
    signal,
  )
  // An older server has no discovery route; ordinary shortcode handling stays usable.
  if (!data) {
    if (status === 404) return null
    throw new Error('Image pack discovery failed')
  }
  // Server order is personal first, then deterministic room-pack order.
  for (const pack of data.packs) {
    const image = pack.images.find(
      (image) => image.shortcode.toLowerCase() === shortcode.toLowerCase(),
    )
    if (image) return image
  }
  return null
}

/** Names inserted as tokens must survive trimming and the token grammar. */
export function inlineImageShortcode(value: unknown): string | null {
  const name = reactionShortcode(value)
  return name !== null && standaloneStickerShortcode(`:${name}:`) === name
    ? name
    : null
}

/** Suggest the same winner that a case-insensitive standalone send resolves. */
export function imageShortcodeSuggestions(
  packs: EmojiPacks,
  query: string,
  usage: 'emoticon' | 'sticker' = 'sticker',
) {
  const folded = query.toLowerCase()
  const seen = new Set<string>()
  const matches = []
  for (const pack of packs.packs) {
    for (const image of pack.images) {
      if (usage === 'emoticon' ? !image.emoticon : !image.sticker) continue
      // Legacy packs can contain names that cannot round-trip as one token.
      if (inlineImageShortcode(image.shortcode) !== image.shortcode) continue
      const name = image.shortcode.toLowerCase()
      if (seen.has(name)) continue
      seen.add(name)
      if (!name.startsWith(folded)) continue
      matches.push({
        value: `:${image.shortcode}:`,
        label: `:${image.shortcode}:`,
        description: `${usage === 'emoticon' ? 'Custom emoji' : 'Sticker'} · ${pack.display_name || (pack.room_id === null ? 'Personal' : 'Room')}`,
        image,
      })
      if (matches.length === 20) return matches
    }
  }
  return matches
}
