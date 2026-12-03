import { afterEach, describe, expect, it } from 'vitest'
import { setAppBaseForTests } from './app-base'
import {
  isMatrixLink,
  linkedEventTarget,
  matrixToRoomReferenceLink,
  parseMatrixRoomReference,
  resolveMatrixToRoomLink,
} from './matrix-to'
import type { RoomDto } from './stores/room-list'
import matrixLinks from './incoming-share/fixtures/matrix-link-urls.json'

describe('matrixToRoomReferenceLink', () => {
  it('adds via hints for room IDs without an embedded server name', () => {
    const href = matrixToRoomReferenceLink(
      '!Oha01wS8odafKACi1LVh_QLxBRJVaMYRCEbISYUJYKk',
      null,
      { via: ['bostoncoop.net'] },
    )

    expect(href).toBe(
      'https://matrix.to/#/!Oha01wS8odafKACi1LVh_QLxBRJVaMYRCEbISYUJYKk?via=bostoncoop.net',
    )
    expect(parseMatrixRoomReference(href)).toEqual({
      roomIdOrAlias: '!Oha01wS8odafKACi1LVh_QLxBRJVaMYRCEbISYUJYKk',
      serverNames: ['bostoncoop.net'],
      eventId: null,
    })
  })

  it('prefers canonical aliases over room-ID via hints', () => {
    expect(
      matrixToRoomReferenceLink(
        '!Oha01wS8odafKACi1LVh_QLxBRJVaMYRCEbISYUJYKk',
        '#ops:bostoncoop.net',
        { via: ['bostoncoop.net'] },
      ),
    ).toBe('https://matrix.to/#/%23ops%3Abostoncoop.net')
  })
})

describe('parseMatrixRoomReference', () => {
  it('parses Matrix.to aliases with via hints', () => {
    expect(
      parseMatrixRoomReference(
        'https://matrix.to/#/%23ops%3Aexample.org?via=example.org&via=backup.example',
      ),
    ).toEqual({
      roomIdOrAlias: '#ops:example.org',
      serverNames: ['example.org', 'backup.example'],
      eventId: null,
    })
  })

  it('parses Matrix.to room event links', () => {
    expect(
      parseMatrixRoomReference(
        'https://matrix.to/#/!room%3Aexample.org/%24event?via=example.org',
      ),
    ).toEqual({
      roomIdOrAlias: '!room:example.org',
      serverNames: ['example.org'],
      eventId: '$event',
    })
  })

  it('parses Matrix.to room IDs that rely on via hints', () => {
    expect(
      parseMatrixRoomReference(
        'https://matrix.to/#/!Oha01wS8odafKACi1LVh_QLxBRJVaMYRCEbISYUJYKk?via=bostoncoop.net',
      ),
    ).toEqual({
      roomIdOrAlias: '!Oha01wS8odafKACi1LVh_QLxBRJVaMYRCEbISYUJYKk',
      serverNames: ['bostoncoop.net'],
      eventId: null,
    })
  })

  it('rejects Matrix.to room IDs without a room server or via hints', () => {
    expect(
      parseMatrixRoomReference(
        'https://matrix.to/#/!Oha01wS8odafKACi1LVh_QLxBRJVaMYRCEbISYUJYKk',
      ),
    ).toBeNull()
  })

  it('parses raw room IDs with the room server as a via hint', () => {
    expect(parseMatrixRoomReference('!room:example.org')).toEqual({
      roomIdOrAlias: '!room:example.org',
      serverNames: ['example.org'],
      eventId: null,
    })
  })

  it('parses raw aliases without inventing via hints', () => {
    expect(parseMatrixRoomReference('#ops:example.org')).toEqual({
      roomIdOrAlias: '#ops:example.org',
      serverNames: [],
      eventId: null,
    })
  })

  it('parses typed alias shorthands when explicitly enabled', () => {
    const options = {
      allowAliasShorthand: true,
      defaultAliasServerName: 'example.org',
    }
    expect(parseMatrixRoomReference('ops:example.org', options)).toEqual({
      roomIdOrAlias: '#ops:example.org',
      serverNames: [],
      eventId: null,
    })
    expect(parseMatrixRoomReference('ops@example.org', options)).toEqual({
      roomIdOrAlias: '#ops:example.org',
      serverNames: [],
      eventId: null,
    })
    expect(parseMatrixRoomReference('#ops', options)).toEqual({
      roomIdOrAlias: '#ops:example.org',
      serverNames: [],
      eventId: null,
    })
    expect(parseMatrixRoomReference('ops', options)).toEqual({
      roomIdOrAlias: '#ops:example.org',
      serverNames: [],
      eventId: null,
    })
  })

  it('keeps shorthand aliases out of strict Matrix link parsing', () => {
    expect(parseMatrixRoomReference('ops:example.org')).toBeNull()
    expect(parseMatrixRoomReference('ops@example.org')).toBeNull()
    expect(parseMatrixRoomReference('ops')).toBeNull()
    expect(parseMatrixRoomReference('#ops')).toBeNull()
    expect(
      parseMatrixRoomReference('#ops', { allowAliasShorthand: true }),
    ).toBeNull()
    expect(
      parseMatrixRoomReference('matrix:u/alice:example.org', {
        allowAliasShorthand: true,
        defaultAliasServerName: 'example.org',
      }),
    ).toBeNull()
  })

  it('parses matrix scheme room aliases', () => {
    expect(
      parseMatrixRoomReference(
        'matrix:r/ops%3Aexample.org/e/%24event?via=example.org',
      ),
    ).toEqual({
      roomIdOrAlias: '#ops:example.org',
      serverNames: ['example.org'],
      eventId: '$event',
    })
  })

  it('parses matrix scheme room aliases using the room sigil spelling', () => {
    expect(parseMatrixRoomReference('matrix:room/a:bostoncoop.net')).toEqual({
      roomIdOrAlias: '#a:bostoncoop.net',
      serverNames: [],
      eventId: null,
    })
  })

  it('parses matrix scheme room IDs', () => {
    expect(
      parseMatrixRoomReference(
        'matrix:roomid/!room%3Aexample.org?via=example.org',
      ),
    ).toEqual({
      roomIdOrAlias: '!room:example.org',
      serverNames: ['example.org'],
      eventId: null,
    })
  })

  it('parses matrix scheme room IDs that rely on via hints', () => {
    expect(
      parseMatrixRoomReference(
        'matrix:roomid/!Oha01wS8odafKACi1LVh_QLxBRJVaMYRCEbISYUJYKk?via=bostoncoop.net',
      ),
    ).toEqual({
      roomIdOrAlias: '!Oha01wS8odafKACi1LVh_QLxBRJVaMYRCEbISYUJYKk',
      serverNames: ['bostoncoop.net'],
      eventId: null,
    })
  })

  it('rejects user links and malformed values', () => {
    expect(
      parseMatrixRoomReference('https://matrix.to/#/%40alice%3Aexample.org'),
    ).toBeNull()
    expect(parseMatrixRoomReference('matrix:u/alice:example.org')).toBeNull()
    expect(parseMatrixRoomReference('not a room')).toBeNull()
  })
})

describe('resolveMatrixToRoomLink', () => {
  const rooms = [
    {
      account_id: 'acct',
      room_id: '!known:example.org',
      canonical_alias: '#known:example.org',
      name: 'Known',
    },
  ] as RoomDto[]
  const context = { accountId: 'acct', rooms, roomTitles: new Map() }
  afterEach(() => setAppBaseForTests(null))

  it('gives an open link a URL to show and an app path to route', () => {
    setAppBaseForTests('/axon')
    const link = resolveMatrixToRoomLink(
      'https://matrix.to/#/%23known:example.org/$event',
      context,
    )
    expect(link).toMatchObject({
      action: 'open',
      href: '/axon/acct/rooms/!known%3Aexample.org?event=%24event',
      path: '/acct/rooms/!known%3Aexample.org?event=%24event',
    })
  })

  it('leaves a join link as it came, with nothing to route', () => {
    setAppBaseForTests('/axon')
    const href = 'https://matrix.to/#/%23unknown:example.org'
    const link = resolveMatrixToRoomLink(href, context)
    expect(link).toEqual({
      action: 'join',
      href,
      label: 'Join #unknown:example.org',
      isEventLink: false,
    })
  })
})

describe('isMatrixLink', () => {
  it.each(matrixLinks)('$url is a Matrix link: $matrix', ({ url, matrix }) => {
    expect(isMatrixLink(url)).toBe(matrix)
  })
})

describe('linkedEventTarget', () => {
  const rooms = [
    {
      account_id: 'acct',
      room_id: '!known:example.org',
      canonical_alias: '#known:example.org',
    },
    {
      account_id: 'other',
      room_id: '!theirs:example.org',
      canonical_alias: '#theirs:example.org',
    },
  ] as RoomDto[]
  const context = { accountId: 'acct', rooms }

  it('names an event by room id, known to the account or not', () => {
    expect(
      linkedEventTarget(
        'https://matrix.to/#/!elsewhere:example.org/$event?via=example.org',
        context,
      ),
    ).toEqual({
      roomId: '!elsewhere:example.org',
      eventId: '$event',
      via: ['example.org'],
    })
    expect(
      linkedEventTarget(
        'matrix:roomid/%21known:example.org/e/%24event',
        context,
      ),
    ).toEqual({ roomId: '!known:example.org', eventId: '$event', via: [] })
  })

  it('resolves an alias only through the account rooms', () => {
    expect(
      linkedEventTarget('https://matrix.to/#/#known:example.org/$e', context),
    ).toEqual({ roomId: '!known:example.org', eventId: '$e', via: [] })
    expect(
      linkedEventTarget('https://matrix.to/#/#theirs:example.org/$e', context),
    ).toBeNull()
  })

  it('has no target for users, rooms without an event, or other links', () => {
    for (const href of [
      'https://matrix.to/#/@alice:example.org',
      'https://matrix.to/#/!known:example.org',
      'https://example.org/#/!known:example.org/$e',
    ]) {
      expect(linkedEventTarget(href, context)).toBeNull()
    }
  })
})
