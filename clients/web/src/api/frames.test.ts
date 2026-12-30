import { describe, expect, it } from 'vitest'
import {
  decodeFrame,
  deviceStateChange,
  ephemeralPassthrough,
  EPHEMERAL_PASSTHROUGH,
  inviteAdded,
  INVITE_ADDED,
  inviteRemoved,
  INVITE_REMOVED,
  notificationSettingsChanged,
  NOTIFICATION_SETTINGS_CHANGED,
  accountDataChange,
  ACCOUNT_DATA_CHANGED,
  preferenceChange,
  PREFERENCES_CHANGED,
  roomDetailsChange,
  ROOM_DETAILS_CHANGED,
  POLL_CHANGED,
  pollChange,
  roomDisplayNameChange,
  ROOM_DISPLAY_NAME_CHANGED,
  timelineEvent,
  timelineEventDecrypted,
  TIMELINE_EVENT,
  TIMELINE_EVENT_DECRYPTED,
  unreadCountsChange,
  UNREAD_COUNTS_CHANGED,
  verificationFrame,
  VERIFICATION_CANCELLED,
  VERIFICATION_DONE,
  VERIFICATION_REQUESTED,
  VERIFICATION_SAS,
} from './frames'

const envelope = (type: string, accountId: string, payload: unknown) =>
  JSON.stringify({ type, account_id: accountId, payload })

describe('decodeFrame', () => {
  it('decodes a well-formed envelope, surfacing account_id as accountId', () => {
    const frame = decodeFrame(
      envelope(TIMELINE_EVENT, 'acct-1', { event_id: '$e' }),
    )
    expect(frame).toEqual({
      type: TIMELINE_EVENT,
      accountId: 'acct-1',
      payload: { event_id: '$e' },
    })
  })

  it('keeps an unknown tag as an opaque string (router ignores it later)', () => {
    const frame = decodeFrame(envelope('ephemeral.passthrough', 'acct-1', {}))
    expect(frame?.type).toBe('ephemeral.passthrough')
  })

  it('drops non-JSON', () => {
    expect(decodeFrame('not json')).toBeNull()
  })

  it('drops JSON that is not an object', () => {
    expect(decodeFrame('42')).toBeNull()
    expect(decodeFrame('[]')).toBeNull()
    expect(decodeFrame('null')).toBeNull()
  })

  it('drops an envelope missing a string type or account_id', () => {
    expect(
      decodeFrame(JSON.stringify({ account_id: 'a', payload: {} })),
    ).toBeNull()
    expect(decodeFrame(JSON.stringify({ type: 't', payload: {} }))).toBeNull()
    expect(
      decodeFrame(JSON.stringify({ type: 1, account_id: 'a', payload: {} })),
    ).toBeNull()
  })
})

describe('timelineEvent', () => {
  it('returns the payload for a timeline.event frame', () => {
    const frame = decodeFrame(
      envelope(TIMELINE_EVENT, 'acct-1', { event_id: '$e', room_id: '!r' }),
    )!
    expect(timelineEvent(frame)).toEqual({ event_id: '$e', room_id: '!r' })
  })

  it('returns null for any other tag', () => {
    const frame = decodeFrame(envelope('device_state.changed', 'acct-1', {}))!
    expect(timelineEvent(frame)).toBeNull()
  })

  it('returns null when the payload is not an object', () => {
    expect(
      timelineEvent({ type: TIMELINE_EVENT, accountId: 'a', payload: null }),
    ).toBeNull()
  })
})

describe('timelineEventDecrypted', () => {
  it('extracts the room and event IDs from the decryption notification', () => {
    const frame = decodeFrame(
      envelope(TIMELINE_EVENT_DECRYPTED, 'acct-1', {
        room_id: '!r:hs',
        event_id: '$e',
        arrival_order: 7,
      }),
    )!
    expect(timelineEventDecrypted(frame)).toEqual({
      roomId: '!r:hs',
      eventId: '$e',
    })
    expect(
      timelineEventDecrypted({ ...frame, type: TIMELINE_EVENT }),
    ).toBeNull()
    expect(
      timelineEventDecrypted({ ...frame, payload: { room_id: '!r:hs' } }),
    ).toBeNull()
  })
})

describe('pollChange', () => {
  it('extracts the room and the poll, and refuses anything else', () => {
    const payload = { room_id: '!r:hs', event_id: '$poll' }
    const frame = decodeFrame(envelope(POLL_CHANGED, 'acct-1', payload))!
    expect(pollChange(frame)).toEqual({ roomId: '!r:hs', eventId: '$poll' })
    expect(pollChange({ ...frame, type: TIMELINE_EVENT })).toBeNull()
    expect(pollChange({ ...frame, payload: { room_id: '!r:hs' } })).toBeNull()
  })
})

describe('deviceStateChange', () => {
  const changeFrame = (payload: unknown) =>
    decodeFrame(envelope('device_state.changed', 'acct-1', payload))!

  it('extracts device_id, namespace, and entries', () => {
    const frame = changeFrame({
      device_id: 'dev-1',
      namespace: 'drafts',
      entries: { '!r:hs': { text: 'hi' } },
      updated_at: '2026-01-01T00:00:00Z',
    })
    expect(deviceStateChange(frame)).toEqual({
      deviceId: 'dev-1',
      namespace: 'drafts',
      entries: { '!r:hs': { text: 'hi' } },
    })
  })

  it('returns null for a non-device_state tag', () => {
    const frame = decodeFrame(envelope(TIMELINE_EVENT, 'acct-1', {}))!
    expect(deviceStateChange(frame)).toBeNull()
  })

  it('returns null when required fields are missing or mistyped', () => {
    expect(
      deviceStateChange(changeFrame({ namespace: 'drafts', entries: {} })),
    ).toBeNull()
    expect(
      deviceStateChange(
        changeFrame({ device_id: 1, namespace: 'drafts', entries: {} }),
      ),
    ).toBeNull()
    expect(
      deviceStateChange(
        changeFrame({ device_id: 'd', namespace: 'drafts', entries: null }),
      ),
    ).toBeNull()
  })
})

describe('preferenceChange', () => {
  const preferenceFrame = (payload: unknown) =>
    decodeFrame(
      envelope(
        PREFERENCES_CHANGED,
        '00000000-0000-0000-0000-000000000000',
        payload,
      ),
    )!

  it('extracts an instance-scoped preference payload', () => {
    expect(
      preferenceChange(
        preferenceFrame({
          key: 'message_gestures',
          value: { schema_version: 1 },
          device_id: 'device-2',
        }),
      ),
    ).toEqual({
      key: 'message_gestures',
      value: { schema_version: 1 },
      deviceId: 'device-2',
    })
  })

  it('rejects another tag or malformed required fields', () => {
    expect(
      preferenceChange(decodeFrame(envelope(TIMELINE_EVENT, 'a', {}))!),
    ).toBeNull()
    expect(
      preferenceChange(
        preferenceFrame({ key: 'message_gestures', value: {}, device_id: 2 }),
      ),
    ).toBeNull()
  })
})

describe('accountDataChange', () => {
  const accountFrame = (payload: unknown) =>
    decodeFrame(envelope(ACCOUNT_DATA_CHANGED, 'acct-1', payload))!

  it('extracts a room tag write and a global direct map', () => {
    expect(
      accountDataChange(
        accountFrame({
          room_id: '!r:hs',
          event_type: 'm.tag',
          content: { tags: { 'm.favourite': { order: 0.5 } } },
        }),
      ),
    ).toEqual({
      roomId: '!r:hs',
      eventType: 'm.tag',
      content: { tags: { 'm.favourite': { order: 0.5 } } },
    })
    expect(
      accountDataChange(
        accountFrame({
          event_type: 'm.direct',
          content: { '@bob:hs': ['!dm:hs'] },
        }),
      ),
    ).toEqual({
      roomId: null,
      eventType: 'm.direct',
      content: { '@bob:hs': ['!dm:hs'] },
    })
  })

  it('rejects another tag or a missing event type', () => {
    expect(
      accountDataChange(decodeFrame(envelope(TIMELINE_EVENT, 'a', {}))!),
    ).toBeNull()
    expect(accountDataChange(accountFrame({ room_id: '!r:hs' }))).toBeNull()
    expect(
      accountDataChange(
        accountFrame({ room_id: 1, event_type: 'm.tag', content: {} }),
      ),
    ).toBeNull()
  })
})

describe('ephemeralPassthrough', () => {
  const ephemeralFrame = (payload: unknown) =>
    decodeFrame(envelope(EPHEMERAL_PASSTHROUGH, 'acct-1', payload))!

  it('extracts a room-scoped passthrough payload', () => {
    const frame = ephemeralFrame({
      room_id: '!r:hs',
      event_type: 'm.typing',
      content: { user_ids: ['@alice:hs'] },
    })
    expect(ephemeralPassthrough(frame)).toEqual({
      roomId: '!r:hs',
      eventType: 'm.typing',
      content: { user_ids: ['@alice:hs'] },
    })
  })

  it('allows an omitted room_id for future account-scoped events', () => {
    const frame = ephemeralFrame({
      event_type: 'm.presence',
      content: { presence: 'online' },
    })
    expect(ephemeralPassthrough(frame)).toEqual({
      roomId: null,
      eventType: 'm.presence',
      content: { presence: 'online' },
    })
  })

  it('returns null for other tags and malformed payloads', () => {
    expect(
      ephemeralPassthrough(decodeFrame(envelope(TIMELINE_EVENT, 'a', {}))!),
    ).toBeNull()
    expect(ephemeralPassthrough(ephemeralFrame(null))).toBeNull()
    expect(
      ephemeralPassthrough(
        ephemeralFrame({ room_id: 1, event_type: 'm.typing', content: {} }),
      ),
    ).toBeNull()
    expect(
      ephemeralPassthrough(ephemeralFrame({ room_id: '!r:hs', content: {} })),
    ).toBeNull()
  })
})

describe('unreadCountsChange', () => {
  const unreadFrame = (payload: unknown) =>
    decodeFrame(envelope(UNREAD_COUNTS_CHANGED, 'acct-1', payload))!

  it('extracts server-derived room unread counts', () => {
    const frame = unreadFrame({
      room_id: '!r:hs',
      notification_count: 3,
      highlight_count: 1,
    })
    expect(unreadCountsChange(frame)).toEqual({
      roomId: '!r:hs',
      notificationCount: 3,
      highlightCount: 1,
      messageCount: 0,
    })
  })

  it('reads the unread message count, and a missing or bad one as zero (issue #1310)', () => {
    const counts = (extra: Record<string, unknown>) =>
      unreadCountsChange(
        unreadFrame({
          room_id: '!r:hs',
          notification_count: 0,
          highlight_count: 0,
          ...extra,
        }),
      )
    expect(counts({ unread_message_count: 7 })?.messageCount).toBe(7)
    expect(counts({})?.messageCount).toBe(0)
    // A bad message count costs only itself, not the frame's badge counts.
    expect(counts({ unread_message_count: -2 })).toEqual({
      roomId: '!r:hs',
      notificationCount: 0,
      highlightCount: 0,
      messageCount: 0,
    })
    expect(counts({ unread_message_count: '3' })?.messageCount).toBe(0)
  })

  it('returns null for other tags and malformed payloads', () => {
    expect(
      unreadCountsChange(decodeFrame(envelope(TIMELINE_EVENT, 'a', {}))!),
    ).toBeNull()
    expect(unreadCountsChange(unreadFrame(null))).toBeNull()
    expect(
      unreadCountsChange(
        unreadFrame({
          room_id: '!r:hs',
          notification_count: -1,
          highlight_count: 0,
        }),
      ),
    ).toBeNull()
    expect(
      unreadCountsChange(
        unreadFrame({
          room_id: '!r:hs',
          notification_count: 1.5,
          highlight_count: 0,
        }),
      ),
    ).toBeNull()
    expect(
      unreadCountsChange(
        unreadFrame({ room_id: 1, notification_count: 1, highlight_count: 0 }),
      ),
    ).toBeNull()
  })
})

describe('roomDisplayNameChange', () => {
  const nameFrame = (payload: unknown) =>
    decodeFrame(envelope(ROOM_DISPLAY_NAME_CHANGED, 'acct-1', payload))!

  it('extracts the room and its calculated name (ADR 0118)', () => {
    // The wire shape pinned by `room_display_name_changed_frame_wire_shape`
    // in `crates/axon-api/src/ws.rs`.
    const frame = nameFrame({ room_id: '!r:hs', display_name: 'Alice, Bob' })
    expect(frame.accountId).toBe('acct-1')
    expect(roomDisplayNameChange(frame)).toEqual({
      roomId: '!r:hs',
      displayName: 'Alice, Bob',
    })
  })

  it('returns null for other tags and malformed payloads', () => {
    expect(
      roomDisplayNameChange(decodeFrame(envelope(TIMELINE_EVENT, 'a', {}))!),
    ).toBeNull()
    expect(roomDisplayNameChange(nameFrame(null))).toBeNull()
    expect(roomDisplayNameChange(nameFrame({ room_id: '!r:hs' }))).toBeNull()
    expect(
      roomDisplayNameChange(
        nameFrame({ room_id: '!r:hs', display_name: null }),
      ),
    ).toBeNull()
    expect(
      roomDisplayNameChange(nameFrame({ room_id: 1, display_name: 'x' })),
    ).toBeNull()
  })
})

describe('notificationSettingsChanged', () => {
  it('names the account whose push rules changed (ADR 0145 § 1)', () => {
    // The wire shape pinned by `notification_settings_changed_frame_wire_shape`
    // in `crates/axon-api/src/ws.rs`: the payload is an empty object.
    const frame = decodeFrame(
      envelope(NOTIFICATION_SETTINGS_CHANGED, 'acct-1', {}),
    )!
    expect(frame.accountId).toBe('acct-1')
    expect(notificationSettingsChanged(frame)).toBe(true)
  })

  it('ignores every other tag', () => {
    const frame = decodeFrame(
      envelope(ACCOUNT_DATA_CHANGED, 'acct-1', {
        event_type: 'm.push_rules',
        content: {},
      }),
    )!
    expect(notificationSettingsChanged(frame)).toBe(false)
  })
})

describe('roomDetailsChange', () => {
  const detailsFrame = (payload: unknown) =>
    decodeFrame(envelope(ROOM_DETAILS_CHANGED, 'acct-1', payload))!

  it('extracts the room and the sources to re-read (ADR 0126)', () => {
    // The wire shape pinned by `room_details_changed_frame_wire_shape` in
    // `crates/axon-api/src/ws.rs`.
    const frame = detailsFrame({
      room_id: '!r:hs',
      sources: ['metadata', 'member_counts', 'homeserver_details', 'pinned'],
    })
    expect(frame.accountId).toBe('acct-1')
    const change = roomDetailsChange(frame)
    expect(change?.roomId).toBe('!r:hs')
    expect([...(change?.sources ?? [])]).toEqual([
      'metadata',
      'member_counts',
      'homeserver_details',
      'pinned',
    ])
  })

  it('drops sources this client does not know', () => {
    const change = roomDetailsChange(
      detailsFrame({
        room_id: '!r:hs',
        sources: ['future_source', 'space_hierarchy', 7, 'discovery'],
      }),
    )
    expect([...(change?.sources ?? [])]).toEqual([
      'space_hierarchy',
      'discovery',
    ])
    expect(
      roomDetailsChange(
        detailsFrame({ room_id: '!r:hs', sources: ['future_source'] }),
      ),
    ).toBeNull()
  })

  it('returns null for other tags and malformed payloads', () => {
    expect(
      roomDetailsChange(decodeFrame(envelope(TIMELINE_EVENT, 'a', {}))!),
    ).toBeNull()
    expect(roomDetailsChange(detailsFrame(null))).toBeNull()
    expect(roomDetailsChange(detailsFrame({ room_id: '!r:hs' }))).toBeNull()
    expect(
      roomDetailsChange(detailsFrame({ room_id: 1, sources: ['metadata'] })),
    ).toBeNull()
    expect(
      roomDetailsChange(
        detailsFrame({ room_id: '!r:hs', sources: 'metadata' }),
      ),
    ).toBeNull()
  })
})

describe('invite frames', () => {
  it('extracts invite.added and invite.removed', () => {
    const added = decodeFrame(
      envelope(INVITE_ADDED, 'acct-1', {
        account_id: 'acct-1',
        account_user_id: '@me:hs',
        room_id: '!r:hs',
        name: 'Room',
        avatar_url: null,
        topic: null,
        canonical_alias: null,
        room_type: null,
        inviter_user_id: '@a:hs',
        inviter_display_name: 'A',
        is_direct: true,
        encrypted: false,
        invited_at: '2026-08-14T12:00:00+00:00',
      }),
    )!
    expect(inviteAdded(added)?.room_id).toBe('!r:hs')
    expect(inviteAdded(added)?.is_direct).toBe(true)
    const removed = decodeFrame(
      envelope(INVITE_REMOVED, 'acct-1', { room_id: '!r:hs' }),
    )!
    expect(inviteRemoved(removed)).toEqual({ roomId: '!r:hs' })
  })

  it('returns null for the other invite tag', () => {
    expect(
      inviteAdded(
        decodeFrame(envelope(INVITE_REMOVED, 'a', { room_id: '!r' }))!,
      ),
    ).toBeNull()
    expect(
      inviteRemoved(decodeFrame(envelope(INVITE_ADDED, 'a', {}))!),
    ).toBeNull()
  })
})

describe('verificationFrame', () => {
  const requested = (payload: unknown) =>
    decodeFrame(envelope(VERIFICATION_REQUESTED, 'acct-1', payload))!

  it('extracts a requested frame, including a null device_id', () => {
    expect(
      verificationFrame(
        requested({
          flow_id: '$flow',
          user_id: '@me:hs',
          device_id: 'DEV',
        }),
      ),
    ).toEqual({
      kind: 'requested',
      payload: {
        flowId: '$flow',
        userId: '@me:hs',
        deviceId: 'DEV',
        emoji: null,
        decimals: null,
        reason: null,
      },
    })
    expect(
      verificationFrame(requested({ flow_id: '$flow', user_id: '@other:hs' }))
        ?.payload.deviceId,
    ).toBeNull()
  })

  it('says whether a request waits for the user', () => {
    const needsAccept = (value: unknown) =>
      verificationFrame(
        requested({ flow_id: '$flow', user_id: '@me:hs', needs_accept: value }),
      )?.payload.needsAccept
    expect(needsAccept(true)).toBe(true)
    expect(needsAccept(false)).toBe(false)
    // An older server accepts by itself and does not send the field.
    expect(needsAccept(undefined)).toBeUndefined()
  })

  it('extracts sas emoji and the decimal triple', () => {
    const frame = decodeFrame(
      envelope(VERIFICATION_SAS, 'acct-1', {
        flow_id: '$flow',
        user_id: '@me:hs',
        device_id: 'DEV',
        emoji: [{ symbol: '🐶', description: 'Dog' }],
        decimals: [1, 2, 3],
      }),
    )!
    expect(verificationFrame(frame)).toEqual({
      kind: 'sas',
      payload: {
        flowId: '$flow',
        userId: '@me:hs',
        deviceId: 'DEV',
        emoji: [{ symbol: '🐶', description: 'Dog' }],
        decimals: [1, 2, 3],
        reason: null,
      },
    })
  })

  it('extracts cancelled reason and done', () => {
    expect(
      verificationFrame(
        decodeFrame(
          envelope(VERIFICATION_CANCELLED, 'acct-1', {
            flow_id: '$flow',
            user_id: '@me:hs',
            reason: 'user cancelled',
          }),
        )!,
      ),
    ).toEqual({
      kind: 'cancelled',
      payload: {
        flowId: '$flow',
        userId: '@me:hs',
        deviceId: null,
        emoji: null,
        decimals: null,
        reason: 'user cancelled',
      },
    })
    expect(
      verificationFrame(
        decodeFrame(
          envelope(VERIFICATION_DONE, 'acct-1', {
            flow_id: '$flow',
            user_id: '@me:hs',
            device_id: 'DEV',
          }),
        )!,
      )?.kind,
    ).toBe('done')
  })

  it('returns null for other tags and malformed payloads', () => {
    expect(
      verificationFrame(decodeFrame(envelope(TIMELINE_EVENT, 'a', {}))!),
    ).toBeNull()
    expect(verificationFrame(requested(null))).toBeNull()
    expect(verificationFrame(requested({ user_id: '@me:hs' }))).toBeNull()
    expect(
      verificationFrame(
        requested({ flow_id: '$f', user_id: '@me:hs', device_id: 1 }),
      ),
    ).toBeNull()
    expect(
      verificationFrame(
        requested({
          flow_id: '$f',
          user_id: '@me:hs',
          emoji: [{ symbol: '🐶' }],
        }),
      ),
    ).toBeNull()
    expect(
      verificationFrame(
        requested({ flow_id: '$f', user_id: '@me:hs', decimals: [1, 2] }),
      ),
    ).toBeNull()
  })
})
