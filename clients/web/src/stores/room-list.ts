import type { components } from '../api/schema'
import type { RoomFilter, RoomSort } from './settings'

export type RoomDto = components['schemas']['RoomDto']
export type MemberDto = components['schemas']['MemberDto']

/**
 * Pure room-list semantics (ADR 0046, M-W4), ported from the TUI
 * (`clients/tui/src/app/rooms.rs`) so the two clients slice the list the same
 * way: the `is_direct` flag, room titles, favourite-aware sorting
 * (ADR 0038 / ADR 0103), and the filter modes (ADR 0042).
 * Web makes favorite promotion optional and independent of the category.
 */

/**
 * Room identity across accounts: `(account_id, room_id)` — a room joined by
 * two accounts appears twice in the list. The account id is a UUID (no `/`),
 * so `/` is an unambiguous separator; room ids contain `:` so that is not.
 */
export function roomKey(room: Pick<RoomDto, 'account_id' | 'room_id'>): string {
  return `${room.account_id}/${room.room_id}`
}

function blank(value: string | null | undefined): boolean {
  return value === null || value === undefined || value.trim() === ''
}

/** Matrix `m.favourite` — the durable meaning of a pin (ADR 0103). */
export const FAVOURITE_TAG = 'm.favourite'

/** Whether the room carries `m.favourite`. */
export function isFavourite(room: Pick<RoomDto, 'tags'>): boolean {
  return room.tags?.some((tag) => tag.name === FAVOURITE_TAG) ?? false
}

/** The Matrix tag that sinks a room below the rest of the list. */
export const LOW_PRIORITY_TAG = 'm.lowpriority'

/**
 * Whether the room carries `m.lowpriority`. Axon never writes it beside
 * `m.favourite`, but another client may, and the spec does not say which
 * wins. Axon treats such a room as a favourite everywhere: see
 * {@link roomPlacement}.
 */
export function isLowPriority(room: Pick<RoomDto, 'tags'>): boolean {
  return room.tags?.some((tag) => tag.name === LOW_PRIORITY_TAG) ?? false
}

/**
 * Where the user has put a room: a favourite (`m.favourite`, or a local pin
 * not yet migrated), low priority, or neither. A room tagged both ways by
 * another client counts as a favourite, as Room Information shows it.
 */
export function roomPlacement(
  room: Pick<RoomDto, 'tags' | 'account_id' | 'room_id'>,
  pinnedRooms: readonly string[],
): 'favourite' | 'low_priority' | 'normal' {
  if (isFavourite(room) || pinnedRooms.includes(roomKey(room))) {
    return 'favourite'
  }
  return isLowPriority(room) ? 'low_priority' : 'normal'
}

/** `null` when the room is not a favourite or the tag carries no finite order. */
export function favouriteOrder(room: Pick<RoomDto, 'tags'>): number | null {
  const order = room.tags?.find((tag) => tag.name === FAVOURITE_TAG)?.order
  return typeof order === 'number' && Number.isFinite(order) ? order : null
}

/**
 * The notification glyph a room-list row carries (ADR 0145 § 5): `mute` for a
 * muted room, `mentions` for one set to mentions and keywords, `null` for any
 * other.
 *
 * Only the room's own setting counts. A room on `default` that the account
 * default makes mentions-only gets no glyph: with that default, every group
 * room in the list would carry one. The default cannot be `mute`, so every
 * muted room has a setting of its own. A server older than v0.3.12 sends no
 * setting, and its rows carry no glyph.
 */
export function roomNotificationGlyph(
  room: Pick<RoomDto, 'notification_mode'>,
): 'mute' | 'mentions' | null {
  switch (room.notification_mode) {
    case 'mute':
      return 'mute'
    case 'mentions_and_keywords':
      return 'mentions'
    default:
      return null
  }
}

/**
 * The types of a room that exists only to hold image packs (ADR 0156 § 2):
 * MSC4476's unstable and proposed names, and the one gomuks uses.
 */
const PACK_ROOM_TYPES: ReadonlySet<string> = new Set([
  'com.beeper.image_pack',
  'm.image_pack',
  'fi.mau.msc2545.image_pack',
])

/**
 * Whether the room only holds image packs. Axon leaves such a room out of
 * every list of conversations and every unread total, and it still opens from
 * a link. `RoomsStore.listedRooms` is the joined rooms without them. The iOS
 * share extension has its own copy of the types, in `TextShare.swift`.
 */
export function isPackRoom(room: Pick<RoomDto, 'room_type'>): boolean {
  return (
    typeof room.room_type === 'string' && PACK_ROOM_TYPES.has(room.room_type)
  )
}

/**
 * Whether a room is a direct message (ADR 0103). This is the server-derived
 * `is_direct` flag from the global `m.direct` account data, the same check as
 * the TUI's `is_likely_dm`.
 */
export function isLikelyDm(room: RoomDto): boolean {
  return room.is_direct === true
}

/**
 * Whether the room has no title of its own: blank name and blank canonical
 * alias, direct or not. Such a room is titled by the server's calculated
 * `display_name` (ADR 0118).
 */
export function needsDerivedTitle(room: RoomDto): boolean {
  return blank(room.name) && blank(room.canonical_alias)
}

/**
 * A user id rendered without a known display name: `@localpart`, falling back
 * to the full id when it doesn't parse. The last resort of every name
 * resolution in the app, so it lives in one place.
 */
export function userIdDisplay(userId: string): string {
  const local = /^@([^:]+):/.exec(userId)?.[1]
  return local !== undefined ? `@${local}` : userId
}

/** A room-membership value as a short status. Unknown values pass through. */
export function membershipLabel(membership: string): string {
  switch (membership) {
    case 'join':
      return 'Joined'
    case 'invite':
      return 'Invited'
    case 'knock':
      return 'Knocking'
    case 'leave':
      return 'Left'
    case 'ban':
      return 'Banned'
    default:
      return membership || 'Unknown'
  }
}

/** A member's display name, falling back to `@localpart`, then the user id. */
export function memberDisplay(member: MemberDto): string {
  const name = member.display_name?.trim()
  if (name !== undefined && name !== '') {
    return name
  }
  return userIdDisplay(member.user_id)
}

/**
 * The other person's avatar in a 1:1 DM: their avatar, `null` when the one
 * other joined/invited member has none, or `undefined` when the roster does
 * not hold exactly one other member.
 *
 * `undefined` is no answer rather than "no avatar": `/members` can be partial
 * under lazy loading, and a room of three is not a 1:1 either way. A caller
 * that keeps answers must not keep this one.
 */
export function dmPeerAvatarFromMembers(
  selfUserId: string | null,
  members: readonly MemberDto[],
): string | null | undefined {
  const others = members.filter(
    (member) =>
      member.user_id !== selfUserId &&
      (member.membership === 'join' || member.membership === 'invite'),
  )
  if (others.length !== 1) {
    return undefined
  }
  const avatar = others[0].avatar_url
  return blank(avatar) ? null : avatar!
}

/**
 * Whether a row shows the DM peer's avatar: a direct room, named or not, with
 * no avatar of its own. Only these rooms are worth a `/members` read for it.
 */
export function wantsDmPeerAvatar(room: RoomDto): boolean {
  return isLikelyDm(room) && blank(room.avatar_url)
}

/**
 * Avatar shown on a room-list row: the room's own `avatar_url` when set,
 * else, for a direct room, the peer avatar the rooms store resolved
 * (`dmAvatar`), else none (the colored letter).
 */
export function roomListAvatarUrl(
  room: RoomDto,
  dmAvatar: string | null,
): string | null {
  if (!blank(room.avatar_url)) {
    return room.avatar_url!
  }
  return isLikelyDm(room) ? dmAvatar : null
}

/**
 * The rendered room title (ADR 0118): name, else canonical alias, else the
 * server's calculated `display_name`, else the room id.
 *
 * The state fields come first so a rename or a new alias shows the moment its
 * event arrives, rather than when the server's reconciler rewrites
 * `display_name`. `titleCache` is consulted only when the row has none of the
 * three: it holds the last title this browser saw for the room, which covers a
 * server that has not filled `display_name` yet and a cached row written before
 * the field existed.
 */
export function roomTitle(
  room: RoomDto,
  titleCache: ReadonlyMap<string, string>,
): string {
  return ownRoomTitle(room) ?? titleCache.get(roomKey(room)) ?? room.room_id
}

/**
 * The title the row itself carries — name, canonical alias, or calculated
 * display name — or `null` when it has none of them.
 */
export function ownRoomTitle(room: RoomDto): string | null {
  for (const value of [room.name, room.canonical_alias, room.display_name]) {
    if (!blank(value)) {
      return value!
    }
  }
  return null
}

/** `@adam:bostoncoop.net` → `@adam`. A user id with no server part is itself. */
export function localpart(userId: string): string {
  const colon = userId.indexOf(':')
  return colon === -1 ? userId : userId.slice(0, colon)
}

/**
 * Per-account labels for the room rows, keyed by account id: the localpart
 * alone when that is unambiguous, else the full user id. Two accounts on
 * different homeservers can share a localpart (`@adam:a.net`, `@adam:b.net`),
 * and a row that cannot tell them apart is worse than a long one. The account
 * dropdown always shows full ids, so the mapping is recoverable either way.
 */
export function accountLabels(
  accounts: readonly (readonly [string, string])[],
): Map<string, string> {
  const shortened = accounts.map(([, userId]) => localpart(userId))
  const ambiguous = new Set(shortened).size !== shortened.length
  return new Map(
    accounts.map(([id, userId], index) => [
      id,
      ambiguous ? userId : shortened[index],
    ]),
  )
}

/**
 * Optionally promote favorites, then sort the remaining rooms by the active
 * sort (ADR 0042 / ADR 0103). With promotion off, the sort applies to every room.
 *
 * The prefix is every `m.favourite` plus any not-yet-migrated local pin.
 * Among that prefix a lower order sorts higher. A favourite with no order
 * sorts after every finite order (the TUI uses `Infinity`). A local pin that
 * is not already a favourite takes `index / n`, which stays in `[0, 1)`.
 * With `favoritesByActivity`, the prefix is newest activity first instead,
 * whatever the active sort; tag orders and pin positions are ignored.
 * A low-priority room ({@link roomPlacement}) sinks below the rest, whether
 * or not favourites are kept at the top: low priority is a request made for
 * that one room. A room that is also a favourite, or a local pin, never
 * sinks, so the list agrees with Room Information whichever way favourites
 * are shown. Both the middle and the low-priority tail keep the active sort,
 * with no order of their own. Alphabetical modes compare the lowercased
 * rendered title, so unnamed rooms sort by their member-derived names once
 * known instead of by opaque room ids.
 */
export function sortRooms(
  rooms: RoomDto[],
  pinned: readonly string[],
  sort: RoomSort,
  title: (room: RoomDto) => string,
  favoritesFirst = true,
  favoritesByActivity = false,
): RoomDto[] {
  // Decorate–sort–undecorate (WCR-13): the comparator used to recompute
  // `roomKey` + a linear `pinned.indexOf` + `title().toLowerCase()` per
  // *comparison* — O(n log n) string builds and pin scans on a
  // thousand-room list, re-run on every render of the list. Each room's
  // rank and sort key are computed exactly once here.
  const pinRank = favoritesFirst
    ? new Map(pinned.map((key, index) => [key, index]))
    : null
  const localCount = pinned.length
  const alphabetical = sort === 'az' || sort === 'za'
  const decorated = rooms.map((room) => {
    let group = 1
    let order = 0
    if (pinRank !== null) {
      if (isFavourite(room)) {
        group = 0
        order = favouriteOrder(room) ?? Number.POSITIVE_INFINITY
      } else {
        const localIndex = pinRank.get(roomKey(room))
        if (localIndex !== undefined) {
          group = 0
          order = localIndex / localCount
        }
      }
    }
    if (group === 0 && favoritesByActivity) {
      order = -room.last_activity_ts
    }
    if (group !== 0 && roomPlacement(room, pinned) === 'low_priority') {
      group = 2
    }
    return {
      room,
      group,
      order,
      title: alphabetical ? title(room).toLowerCase() : '',
    }
  })
  type Decorated = (typeof decorated)[number]
  const tiebreak = (a: Decorated, b: Decorated): number => {
    switch (sort) {
      case 'recent':
        return b.room.last_activity_ts - a.room.last_activity_ts
      case 'oldest':
        return a.room.last_activity_ts - b.room.last_activity_ts
      case 'az':
        return a.title.localeCompare(b.title)
      case 'za':
        return b.title.localeCompare(a.title)
    }
  }
  const byOrder = (left: number, right: number): number =>
    left === right ? 0 : left < right ? -1 : 1
  return decorated
    .sort(
      (a, b) =>
        a.group - b.group || byOrder(a.order, b.order) || tiebreak(a, b),
    )
    .map((entry) => entry.room)
}

/** The active filter: a category, or a name query overriding that category. */
export type ActiveFilter =
  { kind: RoomFilter } | { kind: 'name'; query: string }

/**
 * Apply the active filter (ADR 0042). `name` matches a case-insensitive
 * substring of the room name, canonical alias, topic, room id, or the same
 * rendered title the list shows, so member-derived DM titles match too.
 */
export function filterRooms(
  rooms: RoomDto[],
  filter: ActiveFilter,
  context: {
    hasUnread: (key: string, room: RoomDto) => boolean
    title: (room: RoomDto) => string
  },
): RoomDto[] {
  switch (filter.kind) {
    case 'all':
      return rooms
    case 'unread':
      return rooms.filter((room) => context.hasUnread(roomKey(room), room))
    case 'dms':
      return rooms.filter(isLikelyDm)
    case 'groups':
      return rooms.filter((room) => !isLikelyDm(room))
    case 'name': {
      const query = filter.query.trim().toLowerCase()
      if (query === '') {
        return rooms
      }
      return rooms.filter((room) =>
        [
          room.name,
          room.canonical_alias,
          room.topic,
          room.room_id,
          context.title(room),
        ].some((field) => field?.toLowerCase().includes(query) ?? false),
      )
    }
  }
}
