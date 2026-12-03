import { useLocation } from 'preact-iso'
import {
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'preact/hooks'
import { inBackground } from '../api/client'
import { timelineEvent } from '../api/frames'
import type { components } from '../api/schema'
import {
  localRoomHref,
  matrixToRoomReferenceLink,
  serverNamesFromUserId,
  serverNameFromRoomReference,
} from '../matrix-to'
import { parseUserIdList } from '../matrix-user'
import { joinRoomError } from '../room-entry'
import { maySetRoomState, powerLevelCaution } from '../room-power'
import { useServices } from '../services'
import type { MembersStore } from '../stores/members'
import {
  memberDisplay,
  membershipLabel,
  roomKey,
  roomListAvatarUrl,
  roomTitle,
  type MemberDto,
  type RoomDto,
} from '../stores/room-list'
import type { ParentRoutes } from '../stores/space-graph'
import {
  emptyRoomDetails,
  roomDetailsKey,
  type HierarchySlot,
  type RoomDetailsSlot,
} from '../stores/room-details'
import { LEAVE_PENDING_MESSAGE } from '../stores/rooms'
import { useShortcuts } from '../shortcuts'
import { formatInviteeList, inviteErrorMessage } from '../invite'
import { BodyPortal } from './BodyPortal'
import { useCopyFeedback } from './CopyableText'
import { DetailRow, shownProps } from './DetailRow'
import {
  accessShown,
  advertisedAliasesShown,
  canonicalAliasShown,
  crawlProgressShown,
  createdShown,
  creatorShown,
  directoryVisibilityShown,
  encryptionShown,
  guestAccessShown,
  hierarchyCountShown,
  historyVisibilityShown,
  localAliasesShown,
  memberCountsShown,
  memberListCoverage,
  predecessorShown,
  roomVersionShown,
  serverAclShown,
  shownLabel,
  shownValue,
  spaceChildDisplay,
  UNKNOWN_NOT_CACHED,
  type Shown,
  type SpaceHierarchyChildDto,
} from './room-details-format'
import { Lightbox, LightboxImage } from './Lightbox'
import { RoomAvatar, roomAvatarColor } from './RoomAvatar'
import { RoomPreview, useRoomPreview } from './RoomPreview'
import { RoomSettingsForm } from './RoomSettingsForm'
import { SpaceBrowsePanel, type BrowseEntry } from './SpaceBrowsePanel'
import { ErrorBanner } from './ErrorBanner'
import { useModalFocus } from './use-modal-focus'
import { useStartDm } from './use-start-dm'
import { UserAvatar } from './UserAvatar'

type RoomUpgradeDto = components['schemas']['RoomUpgradeDto']
type SpaceParentDto = components['schemas']['SpaceParentDto']
type SpaceParentLink = Omit<SpaceParentDto, 'via'> & { via: ParentRoutes }
type PowerLevelsDto = components['schemas']['PowerLevelsDto']
type EventDto = components['schemas']['EventDto']

type RoomStateKey = 'pinned' | 'parents' | 'upgrade' | 'powerLevels'

interface RoomStateSlice {
  /** `accountId/roomId` the rest of this slice was loaded for. */
  key: string
  pinned: readonly EventDto[] | null
  parents: readonly SpaceParentDto[] | null
  upgrade: RoomUpgradeDto | null
  powerLevels: PowerLevelsDto | null
  errors: Partial<Record<RoomStateKey, string>>
}

function emptyRoomState(key: string): RoomStateSlice {
  return {
    key,
    pinned: null,
    parents: null,
    upgrade: null,
    powerLevels: null,
    errors: {},
  }
}

const MEMBERSHIP_ORDER = new Map([
  ['join', 0],
  ['invite', 1],
  ['leave', 2],
  ['ban', 3],
])

export function RoomInfoPanel({
  accountId,
  roomId,
  room,
  roomTitles,
  members,
  onClose,
}: {
  accountId: string
  roomId: string
  room: RoomDto | undefined
  roomTitles: ReadonlyMap<string, string>
  members: MembersStore
  onClose: () => void
}) {
  const location = useLocation()
  const { rooms, search, spaces, api, live, roomDetails, invites } =
    useServices()
  const inviteInput = useRef<HTMLInputElement>(null)
  const { status: copyStatus, copy } = useCopyFeedback()
  const [filter, setFilter] = useState('')
  const {
    startDm,
    pendingUserId: dmUserId,
    error: dmError,
    invalidate: invalidateDm,
  } = useStartDm(accountId, (startedRoomId) => {
    location.route(localRoomHref(accountId, startedRoomId, null))
    onClose()
  })
  useEffect(() => {
    invalidateDm()
  }, [roomId, invalidateDm])
  const [inviteOpen, setInviteOpen] = useState(false)
  const [inviteValue, setInviteValue] = useState('')
  const [inviteStatus, setInviteStatus] = useState<string | null>(null)
  const [inviting, setInviting] = useState(false)
  const [cancelInviteMember, setCancelInviteMember] =
    useState<MemberDto | null>(null)
  const [cancelInviteBusy, setCancelInviteBusy] = useState(false)
  const [cancelInviteStatus, setCancelInviteStatus] = useState<string | null>(
    null,
  )
  const [joinLinkRequest, setJoinLink] = useState<JoinLinkTarget | null>(null)
  const [busyLink, setBusyLink] = useState<JoinLinkTarget | null>(null)
  const [entryError, setEntryError] = useState<string | null>(null)
  const [joinLinkStatus, setJoinLinkStatus] = useState<string | null>(null)
  const [knockNotice, setKnockNotice] = useState<{
    key: string
    label: string
  } | null>(null)
  const [leaveStatus, setLeaveStatus] = useState<string | null>(null)
  const [leaveConfirmOpen, setLeaveConfirmOpen] = useState(false)
  const [leaveBusy, setLeaveBusy] = useState(false)
  // `RoomPage` deliberately keeps one panel instance across room navigation, so
  // this state has to be keyed by room itself: without it, switching rooms with
  // the drawer open leaves the previous room's encryption, access and pinned
  // messages on screen until the new fetches land — and indefinitely if they
  // fail. The key is compared during render so no stale frame is ever shown.
  const roomStateKey = `${accountId}/${roomId}`
  const joinLink =
    joinLinkRequest?.key === roomStateKey ? joinLinkRequest : null
  const joinLinkBusy = joinLink !== null && busyLink === joinLink
  const activeLinkScope = useRef<object | null>(null)
  useLayoutEffect(() => {
    activeLinkScope.current = {}
    setJoinLink(null)
    setEntryError(null)
    setJoinLinkStatus(null)
    setKnockNotice(null)
    return () => {
      activeLinkScope.current = null
    }
  }, [roomStateKey])
  const [loadedState, setRoomState] = useState<RoomStateSlice>(() =>
    emptyRoomState(roomStateKey),
  )
  const roomState =
    loadedState.key === roomStateKey
      ? loadedState
      : emptyRoomState(roomStateKey)
  // The typed detail reads (ADR 0133) live in the room-details store, which
  // owns their freshness. The store is told which room to show in an effect,
  // so the first render after a switch still holds the previous room's
  // answers: compare the key during render, as for `RoomStateSlice` above.
  // A room in the room list is one the account has joined.
  const joined = room !== undefined
  // Its children come from the paged hierarchy (decision 6).
  const space = room?.room_type === 'm.space'
  const detailsKey = roomDetailsKey(accountId, roomId)
  const storedDetails = roomDetails.state.value
  const details =
    storedDetails.key === detailsKey
      ? storedDetails
      : emptyRoomDetails(detailsKey)
  /**
   * A detail from a store read, with a failed read reported, not pending.
   * `pick` gets the store's presentation clock, which moves forward at each
   * deadline the answers name, to judge their server timestamps.
   */
  const fromRead = <T,>(
    slot: RoomDetailsSlot<T>,
    pick: (value: T, now: number) => Shown,
    requestable = true,
  ): Shown => {
    if (slot.value !== null) return pick(slot.value, details.now)
    if (slot.error !== null) return shownLabel('Unavailable')
    // Never requested and never will be: the server has nothing for it.
    if (!requestable) return shownLabel(UNKNOWN_NOT_CACHED)
    return shownLabel('Loading…')
  }
  const roomName = (target: string) => {
    const known = rooms.rooms.value.find(
      (candidate) =>
        candidate.account_id === accountId && candidate.room_id === target,
    )
    return known !== undefined ? roomTitle(known, roomTitles) || target : target
  }
  const formatTime = (ts: number) => new Date(ts).toLocaleString()
  // Until `/metadata` answers, and while its aliases snapshot has no answer,
  // the canonical alias comes from the room-list summary, so the row is filled
  // the moment the panel opens (decision 4).
  const summaryAlias = room?.canonical_alias ?? null
  const canonicalAlias =
    details.metadata.value === null && summaryAlias !== null
      ? shownValue(summaryAlias)
      : fromRead(details.metadata, (metadata, now) =>
          canonicalAliasShown(metadata, now, summaryAlias),
        )
  // A failed read whose rows have nothing else to show. One that failed
  // after an answer keeps that answer on screen instead, and the next frame,
  // reconnect or reopen reads it again.
  const detailFailures = (
    [
      ['room settings', details.metadata],
      ['member counts', details.info],
      [
        'homeserver aliases and directory visibility',
        details.homeserverDetails,
      ],
    ] as const
  ).flatMap(([section, slot]) =>
    slot.value === null && slot.error !== null
      ? [{ section, error: slot.error }]
      : [],
  )
  const [roomStateVersion, setRoomStateVersion] = useState(0)
  // Keyed by room for the same reason `RoomStateSlice` is: `RoomPage` keeps
  // one panel instance across room navigation, so an unkeyed `editing` flag
  // would carry a half-typed rename from the room it was opened for onto
  // whichever room the panel moved to — and save it there.
  const [editingKey, setEditingKey] = useState<string | null>(null)
  const [settingsDirty, setSettingsDirty] = useState(false)
  const [settingsSaving, setSettingsSaving] = useState(false)
  // Keyed by room like the rest of this panel's state: `RoomPage` keeps one
  // instance across navigation, so an unkeyed banner would still read
  // "Saved name." in the next room the user opened, attributing a change to
  // a room where nothing happened.
  const [settingsStatus, setSettingsStatus] = useState<{
    key: string
    text: string
  } | null>(null)
  /**
   * A pending exit awaiting "Discard changes?".
   *
   * `edit` just leaves edit mode; `proceed` carries the action the user was
   * trying to take, so confirming resumes it rather than merely closing.
   * Several exits navigate *and then* close (start a DM with a member, open a
   * related room), so the check has to happen before the action runs — by the
   * time `onClose` is reached the navigation has already happened.
   */
  const [discardIntent, setDiscardIntent] = useState<
    { kind: 'edit' } | { kind: 'proceed'; run: () => void } | null
  >(null)
  const editing = editingKey === roomStateKey
  const [avatarViewerOpen, setAvatarViewerOpen] = useState(false)
  /**
   * An image chosen from the avatar viewer, handed to the form to validate
   * and stage. The viewer deliberately does not write it: the form owns the
   * decode/size checks and the Save step, so a replace from either entry
   * point gets the same preview-then-confirm treatment.
   */
  const [handoffAvatar, setHandoffAvatar] = useState<File | null>(null)
  const displayTitle =
    room !== undefined ? roomTitle(room, roomTitles) || roomId : roomId
  const ownUserId = room?.account_user_id ?? null
  const homeServerName = serverNameFromRoomReference(ownUserId ?? roomId ?? '')
  /**
   * Whether the power levels *suggest* editing will be allowed — a hint for
   * wording, never a gate.
   *
   * Editing is deliberately never disabled on it. The hint is known to be
   * wrong in both directions: `PowerLevelsDto` carries no `events` map, and
   * from room version 12 a room's creators hold infinite power yet cannot
   * appear in `users`, so a creator reads here as `users_default` — usually
   * 0. Blocking on that locked a room's own owner out of their settings. The
   * failure is asymmetric: showing a form to someone who cannot save costs
   * them one clear 403, while blocking someone who can costs them the
   * feature entirely.
   */
  const editLikelyAllowed =
    roomState.powerLevels === null ||
    ownUserId === null ||
    maySetRoomState(roomState.powerLevels, ownUserId)
  const editCaution =
    editLikelyAllowed || ownUserId === null || roomState.powerLevels === null
      ? null
      : powerLevelCaution(roomState.powerLevels, ownUserId)
  /**
   * What the identity block shows: the room's avatar, falling back to the DM
   * peer's profile picture (`roomListAvatarUrl`), exactly as the room list
   * does.
   */
  const displayAvatarMxc =
    room !== undefined ? roomListAvatarUrl(room, rooms.dmAvatars.value) : null
  /**
   * What is actually editable. Deliberately *not* the display fallback: a DM
   * peer's profile picture is not this room's `m.room.avatar`, and treating it
   * as one made the form offer "Remove avatar" for a room that has none —
   * where DELETE clears nothing and the peer's picture stays on screen.
   */
  const roomAvatarMxc = room?.avatar_url ?? null
  const roster = useMemo(
    () => filteredMembers([...members.members.value.values()], filter),
    [members.members.value, filter],
  )
  // Counted over every loaded member, not the filtered roster: the note is
  // about what Axon has, not about what the filter shows.
  const loadedJoined = useMemo(
    () =>
      [...members.members.value.values()].filter(
        (member) => member.membership === 'join',
      ).length,
    [members.members.value],
  )
  const memberCoverage = members.loading.value
    ? null
    : memberListCoverage(loadedJoined, details.info.value)
  const onlyJoinedMember =
    ownUserId !== null &&
    isOnlyJoinedMember(members.members.value.values(), ownUserId)
  const advertisedParents = spaces.parents.value.get(
    roomKey({ account_id: accountId, room_id: roomId }),
  )
  const parents = useMemo(
    () =>
      relatedSpaceParents(
        roomState.parents,
        advertisedParents,
        rooms.rooms.value,
        accountId,
        roomTitles,
      ),
    [
      roomState.parents,
      advertisedParents,
      rooms.rooms.value,
      accountId,
      roomTitles,
    ],
  )

  useEffect(() => {
    if (inviteOpen) {
      inviteInput.current?.focus()
    }
  }, [inviteOpen])
  useShortcuts(
    {
      Escape: (event) => {
        if (!editing || discardIntent !== null) {
          return
        }
        event.preventDefault()
        if (settingsSaving) {
          // A save is in flight; leave the form up to report its outcome.
          return
        }
        if (settingsDirty) {
          setDiscardIntent({ kind: 'edit' })
          return
        }
        leaveEditMode(null)
      },
    },
    { whileTyping: true, capture: true },
  )
  useEffect(() => {
    let cancelled = false
    const stateKey = `${accountId}/${roomId}`
    // Writes always land on the slice for the room they were issued for, never
    // on whatever room the panel has since moved to.
    const forRoom = (current: RoomStateSlice) =>
      current.key === stateKey ? current : emptyRoomState(stateKey)
    const load = <T,>(
      key: RoomStateKey,
      request: Promise<{ data?: { data: T } }>,
    ) => {
      const fail = () =>
        !cancelled &&
        setRoomState((current) => ({
          ...forRoom(current),
          errors: {
            ...forRoom(current).errors,
            [key]: 'Could not load this section.',
          },
        }))
      void request.then(({ data }) => {
        if (cancelled) return
        if (data === undefined) {
          fail()
          return
        }
        setRoomState((current) => ({
          ...forRoom(current),
          [key]: data.data,
          errors: { ...forRoom(current).errors, [key]: undefined },
        }))
      }, fail)
    }
    const params = {
      params: { path: { account_id: accountId, room_id: roomId } },
    }
    load(
      'pinned',
      api.GET('/v1/accounts/{account_id}/rooms/{room_id}/pinned', params),
    )
    load(
      'parents',
      api.GET(
        '/v1/accounts/{account_id}/rooms/{room_id}/space/parents',
        params,
      ),
    )
    load(
      'upgrade',
      api.GET('/v1/accounts/{account_id}/rooms/{room_id}/upgrade', params),
    )
    // Read for the edit gate only (M19-W6). The power-levels *editor* is
    // M19-W8; this PR reads the levels and never writes them.
    load(
      'powerLevels',
      api.GET('/v1/accounts/{account_id}/rooms/{room_id}/power_levels', params),
    )
    return () => {
      cancelled = true
    }
  }, [api, accountId, roomId, roomStateVersion])
  useEffect(() => {
    return live.subscribe((frame) => {
      const event = timelineEvent(frame)
      if (
        event !== null &&
        event.account_id === accountId &&
        event.room_id === roomId &&
        // Join rules, history visibility, guest access and encryption are the
        // room-details store's: the server publishes `room_details.changed`
        // naming `metadata` when the stored tuple changes (ADR 0133). So are
        // a space's children, which it re-reads on `m.space.child` itself.
        [
          'm.room.pinned_events',
          'm.space.parent',
          'm.room.tombstone',
          'm.room.create',
          // A promotion or demotion has to re-evaluate the edit gate.
          'm.room.power_levels',
        ].includes(event.type)
      ) {
        setRoomStateVersion((version) => version + 1)
      }
    })
  }, [live, accountId, roomId])
  // Closing the panel stops showing the room, so opening it again re-reads.
  useEffect(() => () => roomDetails.show(null), [roomDetails])
  useEffect(() => {
    roomDetails.show({ accountId, roomId, joined, space })
  }, [roomDetails, accountId, roomId, joined, space])
  useEffect(() => {
    if (live.reconnects.value > 0) {
      setRoomStateVersion((version) => version + 1)
    }
  }, [live.reconnects.value])

  const copyRoomLink = async () => {
    const href = matrixToRoomReferenceLink(
      room?.room_id ?? roomId,
      room?.canonical_alias,
      { via: serverNamesFromUserId(room?.account_user_id) },
    )
    await copy(href)
  }

  const submitInvite = async (event: Event) => {
    event.preventDefault()
    setInviteStatus(null)
    const invite = parseUserIdList(inviteValue, homeServerName)
    if (!invite.ok) {
      setInviteStatus(invite.message)
      return
    }
    if (invite.userIds.length === 0) {
      setInviteStatus('Enter at least one Matrix user ID to invite.')
      return
    }
    if (
      ownUserId !== null &&
      invite.userIds.some((userId) => userId === ownUserId)
    ) {
      setInviteStatus('Invite another user, not yourself.')
      return
    }
    setInviting(true)
    const result = await members.inviteUsers(invite.userIds)
    setInviting(false)
    if (!result.ok) {
      setInviteStatus(inviteErrorMessage(result))
      return
    }
    setInviteValue('')
    search.clear()
    setInviteStatus(`Invited ${formatInviteeList(invite.userIds)}.`)
  }

  const confirmCancelInvite = async () => {
    if (cancelInviteMember === null) {
      return
    }
    const member = cancelInviteMember
    setCancelInviteStatus(null)
    setCancelInviteBusy(true)
    const result = await members.cancelInvite(member.user_id)
    setCancelInviteBusy(false)
    if (!result.ok) {
      setCancelInviteMember(null)
      setCancelInviteStatus(
        `Could not cancel invite for ${memberDisplay(member)}: ${result.message}`,
      )
      return
    }
    setCancelInviteMember(null)
    setCancelInviteStatus(`Canceled invite for ${memberDisplay(member)}.`)
  }

  const confirmLeave = async () => {
    if (ownUserId === null) {
      setLeaveStatus('Room membership is still loading; try again.')
      return
    }
    setLeaveStatus(null)
    setLeaveBusy(true)
    await members.refresh()
    setLeaveBusy(false)
    if (members.error.value !== null) {
      setLeaveStatus(`Could not refresh room members: ${members.error.value}`)
      return
    }
    setLeaveConfirmOpen(true)
  }

  const leaveRoom = async () => {
    setLeaveBusy(true)
    const result = await rooms.leaveRoom(accountId, roomId)
    setLeaveBusy(false)
    if (!result.ok) {
      setLeaveConfirmOpen(false)
      // A leave still running on the homeserver is shown from the store
      // below, for as long as it is pending, not as a failure.
      setLeaveStatus(
        result.pending === true
          ? null
          : `Could not leave room: ${result.message}`,
      )
      return
    }
    location.route('/', true)
  }

  /**
   * Run `action`, confirming first if it would silently drop a half-typed
   * rename. Every exit from this panel goes through here — closing, starting
   * a DM with a member, opening a related room — because the guarantee is
   * only worth anything if it covers all of them.
   *
   * Not while saving: the requests are already out, so the changes are not
   * unsaved and "Discard changes?" would be describing something that has
   * already happened. Neither closing nor navigating cancels them.
   */
  const guardingEdit = (action: () => void) => {
    if (editing && settingsDirty && !settingsSaving) {
      setDiscardIntent({ kind: 'proceed', run: action })
      return
    }
    action()
  }
  const requestClose = () => guardingEdit(onClose)
  const leaveEditMode = (status: string | null) => {
    setEditingKey(null)
    setSettingsDirty(false)
    setSettingsSaving(false)
    setDiscardIntent(null)
    setSettingsStatus(
      status === null ? null : { key: roomStateKey, text: status },
    )
  }

  const openLinkedRoom = (target: string) => {
    location.route(localRoomHref(accountId, target, null))
    onClose()
  }

  const joinLinkedRoom = async (target: JoinLinkTarget) => {
    const owner = activeLinkScope.current
    const action = target.action
    if (
      action?.kind === 'accept' &&
      !invites.invites
        .peek()
        .some(
          (invite) =>
            invite.account_id === accountId && invite.room_id === target.roomId,
        )
    ) {
      setEntryError('This invite is no longer available.')
      return
    }
    if (
      action !== undefined &&
      !roomDetails.browse.state
        .peek()
        ?.links.some((link) => link.child_room_id === target.roomId)
    ) {
      setEntryError('This room is no longer in the browse results.')
      return
    }
    setBusyLink(target)
    setEntryError(null)
    const knownJoined = rooms.rooms
      .peek()
      .some(
        (room) =>
          room.account_id === accountId && room.room_id === target.roomId,
      )
    if (knownJoined && action !== undefined) {
      setBusyLink(null)
      setJoinLink(null)
      openLinkedRoom(target.roomId)
      return
    }
    const result =
      action?.kind === 'accept'
        ? await invites.accept(action.invite)
        : action?.kind === 'knock'
          ? await rooms.knockRoom(accountId, target.roomId, null, action.via)
          : await rooms.joinRoom(
              accountId,
              target.roomId,
              action?.via ?? target.via,
            )
    setBusyLink((busy) => (busy === target ? null : busy))
    if (activeLinkScope.current !== owner) return
    if (!result.ok) {
      if (action === undefined && 'code' in result) {
        setJoinLink(null)
        setJoinLinkStatus(joinRoomError(target.label, result))
      } else {
        setEntryError(result.message)
      }
      return
    }
    setJoinLink(null)
    if (action?.kind === 'knock') {
      setKnockNotice({ key: target.key, label: target.label })
      return
    }
    const enteredRoom =
      'roomId' in result && typeof result.roomId === 'string'
        ? result.roomId
        : target.roomId
    openLinkedRoom(enteredRoom)
  }

  return (
    <aside
      id="room-info-panel"
      class="side-panel room-info-panel"
      aria-label="Room information"
    >
      <div class="overlay-head">
        <h2>Room information</h2>
        <div class="room-info-head-actions">
          {!editing && (
            <button
              type="button"
              class="ghost"
              title="Edit name, topic and avatar"
              onClick={() => {
                setSettingsStatus(null)
                setEditingKey(roomStateKey)
              }}
            >
              Edit
            </button>
          )}
          <button type="button" class="ghost" onClick={requestClose}>
            Close
          </button>
        </div>
      </div>

      {editing ? (
        <RoomSettingsForm
          key={roomStateKey}
          accountId={accountId}
          roomId={roomId}
          room={room}
          displayTitle={displayTitle}
          avatarMxc={roomAvatarMxc}
          peerAvatarShown={roomAvatarMxc === null && displayAvatarMxc !== null}
          avatarColor={roomAvatarColor(roomStateKey)}
          initialAvatar={handoffAvatar}
          onAvatarTaken={() => setHandoffAvatar(null)}
          onDone={leaveEditMode}
          onDirtyChange={setSettingsDirty}
          onSavingChange={setSettingsSaving}
          onRequestCancel={() => setDiscardIntent({ kind: 'edit' })}
        />
      ) : (
        <div class="room-info-identity">
          {displayAvatarMxc === null ? (
            <RoomAvatar
              accountId={accountId}
              mxcUrl={null}
              title={displayTitle}
              color={roomAvatarColor(roomStateKey)}
            />
          ) : (
            // Only a real image is worth opening: the fallback is a coloured
            // letter, and a viewer over that shows nothing.
            <button
              type="button"
              class="room-info-avatar-button"
              aria-label={`View the ${displayTitle} avatar at full size`}
              onClick={() => setAvatarViewerOpen(true)}
            >
              <RoomAvatar
                accountId={accountId}
                mxcUrl={displayAvatarMxc}
                title={displayTitle}
                color={roomAvatarColor(roomStateKey)}
              />
            </button>
          )}
          <div class="room-info-identity-copy">
            <p class="room-info-identity-name">{displayTitle}</p>
            {room?.topic !== undefined &&
              room.topic !== null &&
              room.topic.trim() !== '' && (
                <p class="room-info-identity-topic muted">{room.topic}</p>
              )}
          </div>
        </div>
      )}
      {settingsStatus !== null && settingsStatus.key === roomStateKey && (
        <p class="room-info-status" role="status">
          {settingsStatus.text}
        </p>
      )}
      {!editing && editCaution !== null && (
        <p class="room-info-status muted">{editCaution}</p>
      )}

      <section class="room-info-section" aria-labelledby="room-info-details">
        <h3 id="room-info-details">Details</h3>
        <dl class="detail-list">
          {/* While editing, the form above owns these three fields; leaving
              the read-only rows up would show stale values beside the inputs
              and duplicate their labels. */}
          {!editing && <DetailRow label="Name" value={displayTitle} />}
          <DetailRow label="Room ID" value={room?.room_id ?? roomId} code />
          <DetailRow
            label="Account ID"
            value={room?.account_id ?? accountId}
            code
          />
          <DetailRow
            label="Your Matrix ID"
            value={room?.account_user_id}
            empty="Unavailable from room summary"
            code
          />
          <DetailRow
            label="Canonical alias"
            {...shownProps(canonicalAlias)}
            code
          />
          <DetailRow
            label="Advertised aliases"
            {...shownProps(
              fromRead(details.metadata, (metadata, now) =>
                advertisedAliasesShown(metadata, now),
              ),
            )}
            code
          />
          <DetailRow
            label="Aliases on your homeserver"
            {...shownProps(
              fromRead(
                details.homeserverDetails,
                (homeserver, now) => localAliasesShown(homeserver, now),
                joined,
              ),
            )}
            code
          />
          {!editing && <DetailRow label="Topic" value={room?.topic} />}
          {!editing && (
            <DetailRow label="Avatar" value={room?.avatar_url} code />
          )}
          <DetailRow
            label="Last activity"
            value={
              room !== undefined
                ? new Date(room.last_activity_ts).toLocaleString()
                : null
            }
            empty="Unavailable from room summary"
          />
          <DetailRow label="Last event" value={room?.last_event_id} code />
          <DetailRow
            label="Members"
            {...shownProps(fromRead(details.info, memberCountsShown))}
          />
          <DetailRow
            label="Encryption"
            {...shownProps(
              fromRead(details.metadata, (metadata, now) =>
                encryptionShown(metadata, now),
              ),
            )}
          />
          <DetailRow
            label="Access"
            {...shownProps(
              fromRead(details.metadata, (metadata, now) =>
                accessShown(metadata, now, roomName),
              ),
            )}
          />
          <DetailRow
            label="History visibility"
            {...shownProps(
              fromRead(details.metadata, (metadata, now) =>
                historyVisibilityShown(metadata, now),
              ),
            )}
          />
          <DetailRow
            label="Guest access"
            {...shownProps(
              fromRead(details.metadata, (metadata, now) =>
                guestAccessShown(metadata, now),
              ),
            )}
          />
          <DetailRow label="Room type" value={room?.room_type} />
        </dl>
        <details class="room-info-advanced">
          <summary>Advanced</summary>
          <dl class="detail-list">
            <DetailRow
              label="Room version"
              {...shownProps(
                fromRead(details.metadata, (metadata, now) =>
                  roomVersionShown(metadata, now),
                ),
              )}
            />
            <DetailRow
              label="Creator"
              {...shownProps(
                fromRead(details.metadata, (metadata, now) =>
                  creatorShown(metadata, now),
                ),
              )}
              code
            />
            <DetailRow
              label="Created"
              {...shownProps(
                fromRead(details.metadata, (metadata, now) =>
                  createdShown(metadata, now, formatTime),
                ),
              )}
            />
            <DetailRow
              label="Predecessor room"
              {...shownProps(
                fromRead(details.metadata, (metadata, now) =>
                  predecessorShown(metadata, now),
                ),
              )}
              code
            />
            <DetailRow
              label="Directory visibility"
              {...shownProps(
                fromRead(
                  details.homeserverDetails,
                  (homeserver, now) =>
                    directoryVisibilityShown(homeserver, now),
                  joined,
                ),
              )}
            />
            <DetailRow
              label="Server ACL"
              {...shownProps(
                fromRead(details.metadata, (metadata, now) =>
                  serverAclShown(metadata, now),
                ),
              )}
            />
          </dl>
        </details>
        {detailFailures.length > 0 && (
          <div class="room-info-details-error" role="alert">
            {detailFailures.map(({ section, error }) => (
              <p key={section} class="error">
                Could not load {section}: {error}
              </p>
            ))}
            <button
              type="button"
              class="ghost"
              onClick={() => roomDetails.retry()}
            >
              Retry
            </button>
          </div>
        )}
      </section>

      {space && (
        <SpaceBrowsePanel
          key={detailsKey}
          accountId={accountId}
          roomId={roomId}
          rootTitle={displayTitle}
          hierarchy={details.hierarchy}
          knockNotice={
            knockNotice?.key === roomStateKey
              ? `Knock sent to ${knockNotice.label}.`
              : null
          }
          onOpen={(target) => guardingEdit(() => openLinkedRoom(target))}
          onEntry={(destination, action) =>
            guardingEdit(() => {
              setEntryError(null)
              setJoinLink({ ...destination, key: roomStateKey, action })
            })
          }
        />
      )}
      <RoomStateLinks
        space={space}
        hierarchy={details.hierarchy}
        parents={parents}
        upgrade={roomState.upgrade}
        errors={roomState.errors}
        status={joinLinkStatus}
        formatTime={formatTime}
        onLoadMore={() => roomDetails.loadMore()}
        onRetry={() => roomDetails.retry()}
        onOpen={(target, via, label, child) =>
          // Both branches leave this room behind — one by navigating, one by
          // opening the join dialog that ends in navigation — so the guard
          // wraps the whole handler rather than each exit inside it.
          guardingEdit(() => {
            const known = rooms.rooms.value.find(
              (candidate) =>
                candidate.account_id === accountId &&
                candidate.room_id === target,
            )
            if (known !== undefined) {
              openLinkedRoom(target)
              return
            }
            if (via === null) {
              setJoinLinkStatus('You are no longer joined to this space.')
              return
            }
            // Opening an unjoined relation means joining it — a membership
            // change the button label does not imply, so it is confirmed
            // first.
            setJoinLinkStatus(null)
            setJoinLink({
              key: roomStateKey,
              roomId: target,
              via,
              label,
              child,
            })
          })
        }
      />

      <section class="room-info-section" aria-labelledby="room-info-pinned">
        <h3 id="room-info-pinned">Pinned messages</h3>
        {roomState.errors.pinned !== undefined ? (
          <p class="error" role="alert">
            {roomState.errors.pinned}
          </p>
        ) : roomState.pinned === null ? (
          <p class="muted">Loading pinned messages…</p>
        ) : roomState.pinned.length === 0 ? (
          <p class="muted">No pinned messages.</p>
        ) : (
          <ol class="pinned-message-list">
            {roomState.pinned.map((event) => (
              <li key={event.event_id}>
                <a href={localRoomHref(accountId, roomId, event.event_id)}>
                  {event.sender}: {eventSummary(event)}
                </a>
              </li>
            ))}
          </ol>
        )}
      </section>

      <section class="room-info-section" aria-labelledby="room-info-actions">
        <h3 id="room-info-actions">Actions</h3>
        <div class="room-info-actions">
          <button
            type="button"
            class="ghost"
            onClick={() => void copyRoomLink()}
          >
            Copy link
          </button>
          <button
            type="button"
            onClick={() => {
              setInviteOpen((open) => !open)
              setInviteStatus(null)
            }}
          >
            Invite
          </button>
          <button
            type="button"
            class="danger room-info-leave"
            disabled={leaveBusy}
            onClick={() => void confirmLeave()}
          >
            {leaveBusy ? 'Checking…' : 'Leave'}
          </button>
        </div>
        {copyStatus !== 'idle' && (
          <p
            class={`room-info-status${copyStatus === 'failed' ? ' error' : ''}`}
            role="status"
          >
            {copyStatus === 'copied' ? 'Copied' : 'Could not copy link'}
          </p>
        )}
        {rooms.pendingMembership(accountId, roomId) === 'leave' && (
          <p class="room-info-status" role="status">
            {LEAVE_PENDING_MESSAGE}
          </p>
        )}
        {leaveStatus !== null && (
          <p class="error" role="alert">
            {leaveStatus}
          </p>
        )}
        {inviteOpen && (
          <form class="room-invite-form" onSubmit={submitInvite}>
            <label>
              Invite people
              <input
                ref={inviteInput}
                type="text"
                value={inviteValue}
                placeholder="@alice:example.org, @bob:example.org"
                autocapitalize="none"
                autocorrect="off"
                spellcheck={false}
                inputmode="email"
                onInput={(event) => {
                  setInviteValue(event.currentTarget.value)
                  setInviteStatus(null)
                }}
              />
            </label>
            <button type="submit" disabled={inviting}>
              {inviting ? 'Inviting…' : 'Send invite'}
            </button>
          </form>
        )}
        {inviteStatus !== null && (
          <p
            class={
              inviteStatus.startsWith('Invited ') ? 'room-info-status' : 'error'
            }
            role={inviteStatus.startsWith('Invited ') ? 'status' : 'alert'}
          >
            {inviteStatus}
          </p>
        )}
      </section>

      <section class="room-info-section" aria-labelledby="room-info-members">
        <div class="room-info-section-head">
          <h3 id="room-info-members">Members</h3>
          <button
            type="button"
            class="ghost"
            disabled={members.loading.value}
            onClick={() => inBackground(members.refresh())}
          >
            {members.loading.value ? 'Refreshing…' : 'Refresh'}
          </button>
        </div>
        <ErrorBanner error={members.error} />
        <label class="member-filter">
          Filter members
          <input
            type="search"
            value={filter}
            placeholder="Name, MXID, membership"
            onInput={(event) => setFilter(event.currentTarget.value)}
          />
        </label>
        {dmError !== null && (
          <p class="error" role="alert">
            {dmError}
          </p>
        )}
        {cancelInviteStatus !== null && (
          <p
            class={
              cancelInviteStatus.startsWith('Canceled ')
                ? 'room-info-status'
                : 'error'
            }
            role={
              cancelInviteStatus.startsWith('Canceled ') ? 'status' : 'alert'
            }
          >
            {cancelInviteStatus}
          </p>
        )}
        {memberCoverage !== null && (
          <p class="room-info-member-coverage muted">{memberCoverage}</p>
        )}
        {members.loading.value && members.members.value.size === 0 ? (
          <p class="muted">Loading members…</p>
        ) : roster.length === 0 ? (
          <p class="muted">
            {filter.trim() === ''
              ? 'No members available.'
              : 'No members match.'}
          </p>
        ) : (
          <ol class="member-list">
            {roster.map((member) => {
              const display = memberDisplay(member)
              const dmLabel = `Open DM with ${display} (${member.user_id})`
              return (
                <li class="member-row" key={member.user_id}>
                  {member.user_id === ownUserId ? (
                    <span class="member-person">
                      <UserAvatar
                        accountId={accountId}
                        userId={member.user_id}
                        displayName={display}
                        member={member}
                      />
                      <span class="member-copy">
                        <span class="member-name">{display}</span>
                        <code>{member.user_id}</code>
                      </span>
                    </span>
                  ) : (
                    <button
                      type="button"
                      class="member-person member-identity-action"
                      disabled={dmUserId !== null}
                      aria-label={dmLabel}
                      title={dmLabel}
                      onClick={() =>
                        guardingEdit(() => void startDm(member.user_id))
                      }
                    >
                      <UserAvatar
                        accountId={accountId}
                        userId={member.user_id}
                        displayName={display}
                        member={member}
                      />
                      <span class="member-copy">
                        <span class="member-name">{display}</span>
                        <code>{member.user_id}</code>
                      </span>
                    </button>
                  )}
                  {member.membership === 'invite' ? (
                    <button
                      type="button"
                      class="badge membership-invite membership-action"
                      disabled={cancelInviteBusy}
                      aria-label={`Cancel invite for ${display} (${member.user_id})`}
                      title={`Cancel invite for ${display} (${member.user_id})`}
                      onClick={() => {
                        setCancelInviteStatus(null)
                        setCancelInviteMember(member)
                      }}
                    >
                      Invited
                    </button>
                  ) : (
                    <span class={`badge membership-${member.membership}`}>
                      {membershipLabel(member.membership)}
                    </span>
                  )}
                </li>
              )
            })}
          </ol>
        )}
      </section>
      {leaveConfirmOpen && (
        <LeaveRoomDialog
          roomTitle={displayTitle}
          onlyJoinedMember={onlyJoinedMember}
          busy={leaveBusy}
          onCancel={() => {
            if (!leaveBusy) {
              setLeaveConfirmOpen(false)
            }
          }}
          onConfirm={() => void leaveRoom()}
        />
      )}
      {joinLink !== null && (
        <JoinLinkedRoomDialog
          label={joinLink.label}
          accountId={accountId}
          roomId={joinLink.roomId}
          seed={joinLink.discovered ?? joinLink.child?.discovered ?? null}
          previewed={
            joinLink.child !== undefined || joinLink.discovered != null
          }
          action={joinLink.action?.kind ?? 'join'}
          error={entryError}
          busy={joinLinkBusy}
          onCancel={() => {
            if (!joinLinkBusy) {
              setJoinLink(null)
              setEntryError(null)
            }
          }}
          onConfirm={() => void joinLinkedRoom(joinLink)}
        />
      )}
      {avatarViewerOpen && displayAvatarMxc !== null && (
        <Lightbox
          label={`${displayTitle} avatar`}
          caption={null}
          onClose={() => setAvatarViewerOpen(false)}
          actions={
            // Offered regardless of the power-level hint, for the same
            // reason Edit is: the hint cannot see a room-version-12 creator.
            //
            // A label wrapping the input, not a button calling `.click()`: a
            // synthetic click loses the user gesture browsers require before
            // opening a file dialog.
            <label
              class="lightbox-action room-info-avatar-replace"
              title="Replace this avatar"
            >
              <span class="visually-hidden">Replace this avatar</span>
              <span aria-hidden="true">✎</span>
              <input
                class="visually-hidden"
                type="file"
                accept="image/*"
                onChange={(event) => {
                  const file = event.currentTarget.files?.[0]
                  if (file === undefined) {
                    return
                  }
                  // Straight into the edit form, which validates it and
                  // shows it as a preview awaiting Save.
                  setAvatarViewerOpen(false)
                  setSettingsStatus(null)
                  setHandoffAvatar(file)
                  setEditingKey(roomStateKey)
                }}
              />
            </label>
          }
        >
          <LightboxImage
            accountId={accountId}
            // ADR 0101 widened this to the full descriptor so an undecodable
            // image can be named precisely. An avatar has no event behind it,
            // so the fields are synthesised: `filename` is what becomes the
            // alt text, and the mimetype is genuinely unknown here — `m.room.
            // avatar` carries `info.mimetype` only when whoever set it
            // included one, and this panel reads the room summary, not the
            // state event.
            media={{
              kind: 'image',
              url: displayAvatarMxc,
              thumbnailUrl: null,
              filename: `${displayTitle} avatar`,
              caption: null,
              encrypted: false,
            }}
          />
        </Lightbox>
      )}
      {discardIntent !== null && (
        <DiscardSettingsDialog
          onCancel={() => setDiscardIntent(null)}
          onConfirm={() => {
            // Captured first: `leaveEditMode` clears the intent.
            const intent = discardIntent
            leaveEditMode(null)
            if (intent !== null && intent.kind === 'proceed') {
              intent.run()
            }
          }}
        />
      )}
      {cancelInviteMember !== null && (
        <CancelInviteDialog
          member={cancelInviteMember}
          busy={cancelInviteBusy}
          onCancel={() => {
            if (!cancelInviteBusy) {
              setCancelInviteMember(null)
            }
          }}
          onConfirm={() => void confirmCancelInvite()}
        />
      )}
    </aside>
  )
}

function CancelInviteDialog({
  member,
  busy,
  onCancel,
  onConfirm,
}: {
  member: MemberDto
  busy: boolean
  onCancel: () => void
  onConfirm: () => void
}) {
  const { containerRef } = useModalFocus<HTMLDivElement>()
  const display = memberDisplay(member)
  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        onCancel()
      },
    },
    { whileTyping: true, capture: true },
  )
  return (
    <BodyPortal>
      <div
        ref={containerRef}
        class="overlay"
        role="dialog"
        aria-modal="true"
        aria-label={`Cancel invite for ${display}`}
      >
        <div class="overlay-panel cancel-invite-dialog">
          <h2>Cancel invite?</h2>
          <p>
            Cancel the pending invite for {display} ({member.user_id})?
          </p>
          <div class="dialog-actions">
            <button
              type="button"
              class="ghost"
              disabled={busy}
              onClick={onCancel}
            >
              Keep invite
            </button>
            <button
              type="button"
              class="danger"
              disabled={busy}
              onClick={onConfirm}
            >
              {busy ? 'Canceling…' : 'Cancel invite'}
            </button>
          </div>
        </div>
      </div>
    </BodyPortal>
  )
}

/**
 * Matrix spaces normally establish membership with an `m.space.child` event
 * in the parent space. `m.space.parent` in the child is optional, so augment
 * the endpoint's direct projection with the joined spaces already loaded for
 * the picker.
 */
function relatedSpaceParents(
  directParents: readonly SpaceParentDto[] | null,
  advertisedParents: ReadonlyMap<string, ParentRoutes> | undefined,
  rooms: readonly RoomDto[],
  accountId: string,
  roomTitles: ReadonlyMap<string, string>,
): readonly SpaceParentLink[] | null {
  const parents = new Map<string, SpaceParentLink>(
    (directParents ?? []).map((parent) => [parent.room_id, parent]),
  )
  for (const space of rooms) {
    if (space.account_id !== accountId || space.room_type !== 'm.space')
      continue
    const via = advertisedParents?.get(roomKey(space))
    if (via !== undefined && !parents.has(space.room_id)) {
      parents.set(space.room_id, {
        room_id: space.room_id,
        room_type: space.room_type,
        name: roomTitle(space, roomTitles),
        canonical: false,
        via,
      })
    }
  }
  return directParents === null && parents.size === 0
    ? null
    : [...parents.values()]
}

type JoinLinkTarget = {
  key: string
  roomId: string
  label: string
} & (
  | {
      action?: undefined
      via: readonly string[]
      child?: SpaceHierarchyChildDto
      discovered?: undefined
    }
  | {
      action: BrowseEntry
      discovered: components['schemas']['DiscoveredRoomDto'] | null | undefined
      child?: undefined
      via?: undefined
    }
)

function RoomStateLinks({
  space,
  hierarchy,
  parents,
  upgrade,
  errors,
  status,
  formatTime,
  onLoadMore,
  onRetry,
  onOpen,
}: {
  /** Whether the room is a space, whose children `hierarchy` holds. */
  space: boolean
  hierarchy: HierarchySlot
  parents: readonly SpaceParentLink[] | null
  upgrade: RoomUpgradeDto | null
  errors: Partial<Record<RoomStateKey, string>>
  status: string | null
  formatTime: (ts: number) => string
  onLoadMore: () => void
  onRetry: () => void
  onOpen: (
    roomId: string,
    via: ParentRoutes,
    label: string,
    child?: SpaceHierarchyChildDto,
  ) => void
}) {
  const list = hierarchy.value
  const childLinks = (list?.children ?? []).map((child) => {
    const display = spaceChildDisplay(child, list?.discovery ?? null)
    return {
      label: `Child: ${display.name}`,
      roomId: child.room_id,
      via: child.via,
      child,
      topic: display.topic,
      notes: display.notes,
    }
  })
  const links = [
    ...(parents ?? []).map((parent) => ({
      label: `Parent: ${parent.name ?? parent.room_id}`,
      roomId: parent.room_id,
      via: parent.via,
    })),
    ...(upgrade?.upgraded_from === null || upgrade?.upgraded_from === undefined
      ? []
      : [{ label: 'Upgraded from', roomId: upgrade.upgraded_from, via: [] }]),
    ...(upgrade?.tombstoned_to === null || upgrade?.tombstoned_to === undefined
      ? []
      : [
          {
            label: 'Open replacement room',
            roomId: upgrade.tombstoned_to,
            via: [],
          },
        ]),
  ]
  const failed = (['parents', 'upgrade'] as const).filter(
    (key) => errors[key] !== undefined,
  )
  // A space's first page has neither arrived nor failed yet.
  const childrenPending = space && list === null && hierarchy.error === null
  // Nothing loaded *and* nothing failed is the only genuinely pending case. If
  // every read failed — the offline case — this used to take the same branch
  // and sit at "Loading…" forever with the errors suppressed.
  if (
    links.length === 0 &&
    (!space || childrenPending) &&
    parents === null &&
    upgrade === null &&
    failed.length === 0
  ) {
    return (
      <section class="room-info-section">
        <h3>Spaces and upgrades</h3>
        <p class="muted">Loading room relationships…</p>
      </section>
    )
  }
  const progress =
    list === null ? null : crawlProgressShown(list.discovery, formatTime)
  return (
    <section class="room-info-section" aria-labelledby="room-info-links">
      <h3 id="room-info-links">Spaces and upgrades</h3>
      {failed.map((key) => (
        <p class="error" role="alert" key={key}>
          {errors[key]}
        </p>
      ))}
      {links.length === 0 &&
      childLinks.length === 0 &&
      failed.length === 0 &&
      !childrenPending &&
      hierarchy.error === null ? (
        <p class="muted">No related spaces or upgrade links.</p>
      ) : links.length === 0 && childLinks.length === 0 ? null : (
        <ul class="room-state-links">
          {links.map((link) => (
            <li key={`${link.label}:${link.roomId}`}>
              <button
                type="button"
                class="ghost"
                onClick={() => onOpen(link.roomId, link.via, link.label)}
              >
                {link.label}
              </button>
            </li>
          ))}
          {childLinks.map((link) => (
            <li key={`child:${link.roomId}`} class="room-state-child">
              <button
                type="button"
                class="ghost"
                onClick={() =>
                  onOpen(link.roomId, link.via, link.label, link.child)
                }
              >
                {link.label}
              </button>
              {link.topic !== null && (
                <span class="room-state-child-topic">{link.topic}</span>
              )}
              <span class="room-state-child-note muted">
                {link.notes.join(' · ')}
              </span>
            </li>
          ))}
        </ul>
      )}
      {space && (
        <div class="room-state-children-status">
          {childrenPending && <p class="muted">Loading rooms in this space…</p>}
          {list !== null && (
            <p class="muted room-state-children-count" role="status">
              {hierarchyCountShown(list.children.length, list.totalChildren)}
              {progress !== null && ` · ${progress}`}
            </p>
          )}
          {hierarchy.error !== null && (
            <div role="alert">
              <p class="error">
                Could not load rooms in this space: {hierarchy.error}
              </p>
              <button type="button" class="ghost" onClick={onRetry}>
                Retry
              </button>
            </div>
          )}
          {list !== null && list.nextCursor !== null && (
            <button
              type="button"
              class="ghost room-state-load-more"
              disabled={hierarchy.loadingMore}
              onClick={onLoadMore}
            >
              {hierarchy.loadingMore ? 'Loading…' : 'Load more'}
            </button>
          )}
        </div>
      )}
      {status !== null && (
        <p class="error" role="alert">
          {status}
        </p>
      )}
    </section>
  )
}

function DiscardSettingsDialog({
  onCancel,
  onConfirm,
}: {
  onCancel: () => void
  onConfirm: () => void
}) {
  const { containerRef } = useModalFocus<HTMLDivElement>()
  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        onCancel()
      },
    },
    { whileTyping: true, capture: true },
  )
  return (
    <BodyPortal>
      <div
        ref={containerRef}
        class="overlay"
        role="dialog"
        aria-modal="true"
        aria-label="Discard unsaved room settings"
      >
        <div class="overlay-panel leave-room-dialog">
          <h2>Discard changes?</h2>
          <p>
            This room&rsquo;s name, topic or avatar has unsaved changes. Leaving
            now discards them.
          </p>
          <div class="dialog-actions">
            <button type="button" class="ghost" onClick={onCancel}>
              Keep editing
            </button>
            <button type="button" class="danger" onClick={onConfirm}>
              Discard changes
            </button>
          </div>
        </div>
      </div>
    </BodyPortal>
  )
}

function eventSummary(event: EventDto): string {
  if (typeof event.content === 'object' && event.content !== null) {
    const body = (event.content as { body?: unknown }).body
    if (typeof body === 'string' && body.trim() !== '') return body
  }
  return event.type
}

/**
 * A relationship link to a room this account has not joined can only be opened
 * by joining it, which is a membership change the link's label does not imply.
 *
 * Opened from a space child, it previews the room (decision 8): seeded from
 * the row's `discovered` summary, then from one `/discovery` read, which the
 * store keeps fresh while the dialog is open and aborts when it closes.
 */
const ROOM_ENTRY_COPY = {
  join: {
    verb: 'Join',
    title: 'Join this room?',
    description:
      'Opening it joins the room with this account, which other members can see.',
    confirm: 'Join and open',
    pending: 'Joining…',
  },
  accept: {
    verb: 'Accept invite to',
    title: 'Accept this invite?',
    description: 'Accepting the invite joins the room with this account.',
    confirm: 'Accept and open',
    pending: 'Accepting…',
  },
  knock: {
    verb: 'Knock on',
    title: 'Ask to join this room?',
    description: 'A knock asks the room’s members to invite this account.',
    confirm: 'Send knock',
    pending: 'Sending…',
  },
} as const

function JoinLinkedRoomDialog({
  label,
  accountId,
  roomId,
  seed,
  previewed,
  action,
  error,
  busy,
  onCancel,
  onConfirm,
}: {
  label: string
  accountId: string
  roomId: string
  seed: components['schemas']['DiscoveredRoomDto'] | null
  previewed: boolean
  action: BrowseEntry['kind']
  error: string | null
  busy: boolean
  onCancel: () => void
  onConfirm: () => void
}) {
  const { containerRef } = useModalFocus<HTMLDivElement>()
  useRoomPreview(accountId, roomId, previewed)
  const copy = ROOM_ENTRY_COPY[action]
  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        onCancel()
      },
    },
    { whileTyping: true, capture: true },
  )
  return (
    <BodyPortal>
      <div
        ref={containerRef}
        class="overlay"
        role="dialog"
        aria-modal="true"
        aria-label={`${copy.verb} ${label}`}
      >
        <div class="overlay-panel leave-room-dialog">
          <h2>{copy.title}</h2>
          <p>
            {action === 'join' && 'You have not joined '}
            <strong>{label}</strong> (<code>{roomId}</code>). {copy.description}
          </p>
          {previewed && (
            <RoomPreview accountId={accountId} roomId={roomId} seed={seed} />
          )}
          {error !== null && (
            <p class="error" role="alert">
              {error}
            </p>
          )}
          <div class="dialog-actions">
            <button
              type="button"
              class="ghost"
              disabled={busy}
              onClick={onCancel}
            >
              Cancel
            </button>
            <button type="button" disabled={busy} onClick={onConfirm}>
              {busy ? copy.pending : copy.confirm}
            </button>
          </div>
        </div>
      </div>
    </BodyPortal>
  )
}

function LeaveRoomDialog({
  roomTitle,
  onlyJoinedMember,
  busy,
  onCancel,
  onConfirm,
}: {
  roomTitle: string
  onlyJoinedMember: boolean
  busy: boolean
  onCancel: () => void
  onConfirm: () => void
}) {
  const { containerRef } = useModalFocus<HTMLDivElement>()
  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        onCancel()
      },
    },
    { whileTyping: true, capture: true },
  )
  return (
    <BodyPortal>
      <div
        ref={containerRef}
        class="overlay"
        role="dialog"
        aria-modal="true"
        aria-label={`Leave ${roomTitle}`}
      >
        <div class="overlay-panel leave-room-dialog">
          <h2>Leave {roomTitle}?</h2>
          <p>
            {onlyJoinedMember
              ? 'You are the only joined member in this room. If you leave, there may be no one left to invite you back.'
              : 'You will stop receiving messages from this room. You may need another invite to return.'}
          </p>
          <div class="dialog-actions">
            <button
              type="button"
              class="ghost"
              disabled={busy}
              onClick={onCancel}
            >
              Cancel
            </button>
            <button
              type="button"
              class="danger"
              disabled={busy}
              onClick={onConfirm}
            >
              {busy ? 'Leaving…' : 'Leave room'}
            </button>
          </div>
        </div>
      </div>
    </BodyPortal>
  )
}

function filteredMembers(members: MemberDto[], filter: string): MemberDto[] {
  const query = filter.trim().toLocaleLowerCase()
  return members
    .filter((member) => {
      if (query === '') {
        return true
      }
      return [memberDisplay(member), member.user_id, member.membership].some(
        (field) => field.toLocaleLowerCase().includes(query),
      )
    })
    .sort((left, right) => {
      const leftRank = MEMBERSHIP_ORDER.get(left.membership) ?? 99
      const rightRank = MEMBERSHIP_ORDER.get(right.membership) ?? 99
      if (leftRank !== rightRank) {
        return leftRank - rightRank
      }
      return (
        memberDisplay(left).localeCompare(memberDisplay(right), undefined, {
          sensitivity: 'base',
        }) || left.user_id.localeCompare(right.user_id)
      )
    })
}

function isOnlyJoinedMember(
  members: Iterable<MemberDto>,
  ownUserId: string,
): boolean {
  const joined = [...members].filter((member) => member.membership === 'join')
  return joined.length === 1 && joined[0]?.user_id === ownUserId
}
