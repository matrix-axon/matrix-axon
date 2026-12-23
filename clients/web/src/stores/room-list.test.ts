import { describe, expect, it } from 'vitest'
import {
  accountLabels,
  dmPeerAvatarFromMembers,
  filterRooms,
  isFavourite,
  isLikelyDm,
  localpart,
  needsDerivedTitle,
  roomKey,
  roomListAvatarUrl,
  wantsDmPeerAvatar,
  roomTitle,
  sortRooms,
  roomPlacement,
  isLowPriority,
  type MemberDto,
  type RoomDto,
} from './room-list'

const ACCOUNT = '6b53f7f0-0000-4000-8000-000000000001'

function room(overrides: Partial<RoomDto> & { room_id: string }): RoomDto {
  return {
    account_id: ACCOUNT,
    account_user_id: '@me:example.org',
    last_activity_ts: 0,
    highlight_count: 0,
    notification_count: 0,
    is_direct: false,
    ...overrides,
  }
}

function member(
  user_id: string,
  display_name?: string,
  avatar_url?: string | null,
): MemberDto {
  return {
    user_id,
    membership: 'join',
    display_name: display_name ?? null,
    avatar_url: avatar_url ?? null,
  }
}

describe('roomKey', () => {
  it('separates account and room unambiguously', () => {
    expect(roomKey(room({ room_id: '!a:hs.example' }))).toBe(
      `${ACCOUNT}/!a:hs.example`,
    )
  })
})

describe('isLikelyDm', () => {
  it('follows the server is_direct flag', () => {
    expect(
      isLikelyDm(room({ room_id: '!r:hs', is_direct: true, name: 'Bob' })),
    ).toBe(true)
    expect(isLikelyDm(room({ room_id: '!r:hs' }))).toBe(false)
    expect(isLikelyDm(room({ room_id: '!r:hs', name: '  ' }))).toBe(false)
  })
})

describe('needsDerivedTitle', () => {
  it('is true only when both name and alias are blank', () => {
    expect(needsDerivedTitle(room({ room_id: '!r:hs' }))).toBe(true)
    expect(needsDerivedTitle(room({ room_id: '!r:hs', name: '  ' }))).toBe(true)
    expect(needsDerivedTitle(room({ room_id: '!r:hs', name: 'Ops' }))).toBe(
      false,
    )
    expect(
      needsDerivedTitle(room({ room_id: '!r:hs', canonical_alias: '#ops:hs' })),
    ).toBe(false)
    expect(
      needsDerivedTitle(
        room({ room_id: '!r:hs', is_direct: true, name: 'Bob' }),
      ),
    ).toBe(false)
  })
})

describe('dmPeerAvatarFromMembers', () => {
  it('returns the other member’s avatar in a 1:1 DM', () => {
    expect(
      dmPeerAvatarFromMembers('@me:hs', [
        member('@me:hs', 'Me'),
        member('@bob:hs', 'Bob', 'mxc://hs/bob'),
      ]),
    ).toBe('mxc://hs/bob')
  })

  it('returns null when the one peer has no avatar', () => {
    expect(
      dmPeerAvatarFromMembers('@me:hs', [
        member('@me:hs'),
        member('@bob:hs', 'Bob'),
      ]),
    ).toBeNull()
  })

  it('gives no answer when the roster does not hold exactly one other member', () => {
    // A room of three is not a 1:1, and a lazily loaded list can be missing
    // the peer: neither says the peer has no avatar.
    expect(
      dmPeerAvatarFromMembers('@me:hs', [
        member('@me:hs'),
        member('@bob:hs', 'Bob', 'mxc://hs/bob'),
        member('@carol:hs', 'Carol', 'mxc://hs/carol'),
      ]),
    ).toBeUndefined()
    expect(
      dmPeerAvatarFromMembers('@me:hs', [member('@me:hs')]),
    ).toBeUndefined()
  })
})

describe('roomListAvatarUrl', () => {
  const peer = 'mxc://hs/bob'

  it('prefers the room avatar over a DM peer avatar', () => {
    expect(
      roomListAvatarUrl(
        room({
          room_id: '!dm:hs',
          is_direct: true,
          avatar_url: 'mxc://hs/room',
        }),
        peer,
      ),
    ).toBe('mxc://hs/room')
  })

  it('uses the peer avatar for a direct room without a room avatar', () => {
    expect(
      roomListAvatarUrl(room({ room_id: '!dm:hs', is_direct: true }), peer),
    ).toBe(peer)
    // Named or not: a bridge or another client often names a DM.
    expect(
      roomListAvatarUrl(
        room({ room_id: '!dm:hs', is_direct: true, name: 'Bob' }),
        peer,
      ),
    ).toBe(peer)
    expect(
      roomListAvatarUrl(room({ room_id: '!dm:hs', is_direct: true }), null),
    ).toBeNull()
    expect(roomListAvatarUrl(room({ room_id: '!dm:hs' }), peer)).toBeNull()
    expect(
      roomListAvatarUrl(room({ room_id: '!ops:hs', name: 'Ops' }), peer),
    ).toBeNull()
  })
})

describe('wantsDmPeerAvatar', () => {
  it('wants one for a direct room with no avatar of its own, named or not', () => {
    expect(
      wantsDmPeerAvatar(room({ room_id: '!dm:hs', is_direct: true })),
    ).toBe(true)
    expect(
      wantsDmPeerAvatar(
        room({ room_id: '!dm:hs', is_direct: true, name: 'Bob' }),
      ),
    ).toBe(true)
    expect(
      wantsDmPeerAvatar(
        room({ room_id: '!dm:hs', is_direct: true, avatar_url: ' ' }),
      ),
    ).toBe(true)
  })

  it('wants none for a room with an avatar, or one that is not direct', () => {
    expect(
      wantsDmPeerAvatar(
        room({ room_id: '!dm:hs', is_direct: true, avatar_url: 'mxc://hs/r' }),
      ),
    ).toBe(false)
    expect(wantsDmPeerAvatar(room({ room_id: '!ops:hs' }))).toBe(false)
  })
})

describe('roomTitle', () => {
  const cache = new Map([[`${ACCOUNT}/!dm:hs`, 'Bob']])

  it('prefers name, then alias, then display name, then room id (ADR 0118)', () => {
    const all = {
      name: 'Ops',
      canonical_alias: '#o:hs',
      display_name: 'Alice, Bob',
    }
    expect(roomTitle(room({ room_id: '!r:hs', ...all }), cache)).toBe('Ops')
    expect(
      roomTitle(room({ room_id: '!r:hs', ...all, name: null }), cache),
    ).toBe('#o:hs')
    expect(
      roomTitle(
        room({ room_id: '!r:hs', ...all, name: ' ', canonical_alias: null }),
        cache,
      ),
    ).toBe('Alice, Bob')
    expect(roomTitle(room({ room_id: '!new:hs' }), cache)).toBe('!new:hs')
  })

  it('titles any unnamed room by display name, not only a direct one', () => {
    expect(
      roomTitle(
        room({ room_id: '!grp:hs', is_direct: false, display_name: 'A, B' }),
        new Map(),
      ),
    ).toBe('A, B')
  })

  it('prefers the row’s display name to a cached title', () => {
    expect(
      roomTitle(room({ room_id: '!dm:hs', display_name: 'Robert' }), cache),
    ).toBe('Robert')
  })

  it('falls back to a cached title while display name is not filled', () => {
    expect(
      roomTitle(room({ room_id: '!dm:hs', display_name: null }), cache),
    ).toBe('Bob')
    expect(
      roomTitle(room({ room_id: '!dm:hs', display_name: '' }), cache),
    ).toBe('Bob')
  })
})

describe('sortRooms (ADRs 0038/0042)', () => {
  const alpha = room({ room_id: '!a:hs', name: 'alpha', last_activity_ts: 10 })
  const beta = room({ room_id: '!b:hs', name: 'Beta', last_activity_ts: 30 })
  const gamma = room({ room_id: '!c:hs', name: 'gamma', last_activity_ts: 20 })
  const title = (r: RoomDto) => r.name ?? r.room_id

  it('recent puts newest first; oldest inverts', () => {
    expect(
      sortRooms([alpha, beta, gamma], [], 'recent', title).map(title),
    ).toEqual(['Beta', 'gamma', 'alpha'])
    expect(
      sortRooms([alpha, beta, gamma], [], 'oldest', title).map(title),
    ).toEqual(['alpha', 'gamma', 'Beta'])
  })

  it('az/za compare the rendered title case-insensitively', () => {
    expect(sortRooms([gamma, beta, alpha], [], 'az', title).map(title)).toEqual(
      ['alpha', 'Beta', 'gamma'],
    )
    expect(sortRooms([alpha, beta, gamma], [], 'za', title).map(title)).toEqual(
      ['gamma', 'Beta', 'alpha'],
    )
  })

  it('pinned rooms stay on top in pin order under every sort mode', () => {
    const pinned = [roomKey(gamma), roomKey(alpha)] // gamma pinned most recently
    for (const sort of ['recent', 'oldest', 'az', 'za'] as const) {
      const sorted = sortRooms([alpha, beta, gamma], pinned, sort, title)
      expect(sorted.slice(0, 2).map(title)).toEqual(['gamma', 'alpha'])
      expect(sorted[2]).toBe(beta)
    }
  })

  it('sinks low-priority rooms below the rest under every sort mode', () => {
    const low = room({
      room_id: '!low:hs',
      name: 'Low',
      last_activity_ts: 999,
      tags: [{ name: 'm.lowpriority' }],
    })
    const quiet = room({
      room_id: '!quiet:hs',
      name: 'Aardvark',
      last_activity_ts: 0,
      tags: [{ name: 'm.lowpriority' }],
    })
    for (const sort of ['recent', 'oldest', 'az', 'za'] as const) {
      const sorted = sortRooms(
        [low, alpha, quiet, beta, gamma],
        [],
        sort,
        title,
      )
      expect(sorted.slice(0, 3)).toEqual(
        sortRooms([alpha, beta, gamma], [], sort, title),
      )
      // The tail keeps the active sort among itself.
      expect(sorted.slice(3)).toEqual(sortRooms([low, quiet], [], sort, title))
    }
    // Low priority applies even with favourites not kept at the top.
    expect(
      sortRooms([low, alpha], [], 'recent', title, false).map(title),
    ).toEqual(['alpha', 'Low'])
  })

  it('never sinks a room that is also a favourite or a local pin', () => {
    // Tagged both ways by another client; the oldest room in the list.
    const both = room({
      room_id: '!both:hs',
      name: 'Both',
      last_activity_ts: 0,
      tags: [{ name: 'm.favourite', order: 0.5 }, { name: 'm.lowpriority' }],
    })
    // A not-yet-migrated local pin that another client marked low priority.
    const pinnedLow = room({
      room_id: '!pinned-low:hs',
      name: 'PinnedLow',
      last_activity_ts: 5,
      tags: [{ name: 'm.lowpriority' }],
    })
    const low = room({
      room_id: '!low:hs',
      name: 'Low',
      last_activity_ts: 999,
      tags: [{ name: 'm.lowpriority' }],
    })
    const pins = [roomKey(pinnedLow)]
    const rooms = [low, alpha, both, pinnedLow]
    // Favourites lead: both lead, and only the plain low-priority room sinks.
    expect(sortRooms(rooms, pins, 'recent', title).map(title)).toEqual([
      'PinnedLow',
      'Both',
      'alpha',
      'Low',
    ])
    // Favourites not kept at the top: the active sort, and still only the
    // plain low-priority room sinks.
    expect(sortRooms(rooms, pins, 'recent', title, false).map(title)).toEqual([
      'alpha',
      'PinnedLow',
      'Both',
      'Low',
    ])
    expect(roomPlacement(both, [])).toBe('favourite')
    expect(roomPlacement(pinnedLow, pins)).toBe('favourite')
    expect(roomPlacement(low, [])).toBe('low_priority')
    expect(roomPlacement(alpha, [])).toBe('normal')
    expect(isLowPriority(both)).toBe(true)
  })

  it('orders favourites by tag order and keeps a local pin in the prefix', () => {
    const favourite = room({
      room_id: '!fav:hs',
      name: 'Fav',
      last_activity_ts: 1,
      tags: [{ name: 'm.favourite', order: 0.2 }],
    })
    const later = room({
      room_id: '!later:hs',
      name: 'Later',
      last_activity_ts: 50,
      tags: [{ name: 'm.favourite', order: 0.8 }],
    })
    const local = room({
      room_id: '!local:hs',
      name: 'Local',
      last_activity_ts: 40,
    })
    const plain = room({
      room_id: '!plain:hs',
      name: 'Plain',
      last_activity_ts: 90,
    })
    const sorted = sortRooms(
      [plain, later, local, favourite],
      [roomKey(local)],
      'recent',
      title,
    )
    expect(sorted.map(title)).toEqual(['Local', 'Fav', 'Later', 'Plain'])
    expect(isFavourite(favourite)).toBe(true)
  })

  it('orders the favourite prefix by recent activity under every sort when asked', () => {
    const favourite = (id: string, ts: number, order?: number) =>
      room({
        room_id: `!${id}:hs`,
        name: id,
        last_activity_ts: ts,
        tags: [{ name: 'm.favourite', order }],
      })
    const old = favourite('old', 1, 0.1)
    const newest = favourite('newest', 80, 0.9)
    const unordered = favourite('unordered', 25)
    const local = room({
      room_id: '!local:hs',
      name: 'local',
      last_activity_ts: 40,
    })
    // Newer than every favourite, and still below them.
    const plain = room({
      room_id: '!plain:hs',
      name: 'plain',
      last_activity_ts: 90,
    })
    const rooms = [alpha, old, plain, local, unordered, newest]
    for (const sort of ['recent', 'oldest', 'az', 'za'] as const) {
      const sorted = sortRooms(rooms, [roomKey(local)], sort, title, true, true)
      expect(sorted.slice(0, 4).map(title)).toEqual([
        'newest',
        'local',
        'unordered',
        'old',
      ])
      // The rest keep the active sort.
      expect(sorted.slice(4)).toEqual(
        sortRooms([alpha, plain], [], sort, title),
      )
      // No effect while favourites are not kept at the top.
      expect(
        sortRooms(rooms, [roomKey(local)], sort, title, false, true),
      ).toEqual(sortRooms(rooms, [roomKey(local)], sort, title, false, false))
    }
  })

  it('breaks an activity tie between favourites by the active sort', () => {
    // Tag orders run against the titles, so neither can stand in for the other.
    const favourite = (name: string, order: number) =>
      room({
        room_id: `!${name}:hs`,
        name,
        last_activity_ts: 50,
        tags: [{ name: 'm.favourite', order }],
      })
    const apple = favourite('apple', 0.9)
    const mango = favourite('mango', 0.1)
    for (const rooms of [
      [apple, mango],
      [mango, apple],
    ]) {
      expect(sortRooms(rooms, [], 'az', title, true, true).map(title)).toEqual([
        'apple',
        'mango',
      ])
      expect(sortRooms(rooms, [], 'za', title, true, true).map(title)).toEqual([
        'mango',
        'apple',
      ])
    }
  })

  it('does not mutate its input', () => {
    const input = [beta, alpha]
    sortRooms(input, [], 'az', title)
    expect(input).toEqual([beta, alpha])
  })

  it.each(['recent', 'oldest', 'az', 'za'] as const)(
    'ignores favorite tags and local pins when promotion is off: %s',
    (sort) => {
      const favoriteAlpha = {
        ...alpha,
        tags: [{ name: 'm.favourite', order: 0.1 }],
      }
      const favoriteGamma = {
        ...gamma,
        tags: [{ name: 'm.favourite', order: 0.9 }],
      }
      const plain = [alpha, beta, gamma]
      expect(
        sortRooms(
          [favoriteAlpha, beta, favoriteGamma],
          [roomKey(beta)],
          sort,
          title,
          false,
        ).map(title),
      ).toEqual(sortRooms(plain, [], sort, title).map(title))
    },
  )
})

describe('filterRooms (ADR 0042)', () => {
  const dm = room({ room_id: '!dm:hs', last_activity_ts: 1, is_direct: true })
  const ops = room({
    room_id: '!ops:hs',
    name: 'Ops',
    topic: 'incident channel',
    last_activity_ts: 2,
  })
  const lounge = room({
    room_id: '!lounge:hs',
    canonical_alias: '#lounge:hs',
    last_activity_ts: 3,
  })
  const rooms = [dm, ops, lounge]
  const titles = new Map([[roomKey(dm), 'Bob']])
  const context = {
    hasUnread: (key: string) => key === roomKey(ops),
    title: (r: RoomDto) => roomTitle(r, titles),
  }

  it('applies each category', () => {
    expect(filterRooms(rooms, { kind: 'all' }, context)).toEqual(rooms)
    expect(filterRooms(rooms, { kind: 'dms' }, context)).toEqual([dm])
    expect(filterRooms(rooms, { kind: 'groups' }, context)).toEqual([
      ops,
      lounge,
    ])
    expect(filterRooms(rooms, { kind: 'unread' }, context)).toEqual([ops])
  })

  it('name filter matches name, alias, topic, room id, and rendered title', () => {
    const byName = (query: string) =>
      filterRooms(rooms, { kind: 'name', query }, context)
    expect(byName('ops')).toEqual([ops])
    expect(byName('#LOUNGE')).toEqual([lounge])
    expect(byName('incident')).toEqual([ops])
    expect(byName('!dm')).toEqual([dm])
    expect(byName('bob')).toEqual([dm]) // member-derived title
    expect(byName('  ')).toEqual(rooms) // blank query filters nothing
  })
})

describe('localpart', () => {
  it('drops the homeserver part', () => {
    expect(localpart('@adam:bostoncoop.net')).toBe('@adam')
    expect(localpart('@a:hs')).toBe('@a')
  })

  it('returns a user id with no server part unchanged', () => {
    expect(localpart('@adam')).toBe('@adam')
    expect(localpart('')).toBe('')
  })
})

describe('accountLabels', () => {
  it('shortens to localparts when they are unambiguous', () => {
    const labels = accountLabels([
      ['a1', '@adam:bostoncoop.net'],
      ['a2', '@a:bostoncoop.net'],
    ])
    expect(labels.get('a1')).toBe('@adam')
    expect(labels.get('a2')).toBe('@a')
  })

  it('keeps full ids when two accounts share a localpart', () => {
    // Same localpart on different homeservers: a shortened row could not tell
    // them apart, which is worse than a long one.
    const labels = accountLabels([
      ['a1', '@adam:a.net'],
      ['a2', '@adam:b.net'],
    ])
    expect(labels.get('a1')).toBe('@adam:a.net')
    expect(labels.get('a2')).toBe('@adam:b.net')
  })

  it('handles a single account', () => {
    expect(accountLabels([['a1', '@adam:a.net']]).get('a1')).toBe('@adam')
    expect(accountLabels([]).size).toBe(0)
  })
})
