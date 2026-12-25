import { useLocation } from 'preact-iso'
import { useEffect, useRef, useState } from 'preact/hooks'
import { apiErrorMessage } from '../api/client'
import type { components } from '../api/schema'
import { localRoomPath } from '../matrix-to'
import { useServices } from '../services'
import type { MembersStore } from '../stores/members'
import { flowKey, inboxVisible } from '../stores/verification'
import {
  memberDisplay,
  membershipLabel,
  type MemberDto,
} from '../stores/room-list'
import { useShortcuts } from '../shortcuts'
import { BodyPortal } from './BodyPortal'
import { DetailRow } from './DetailRow'
import { Lightbox, LightboxImage } from './Lightbox'
import { useModalFocus } from './use-modal-focus'
import { useStartDm } from './use-start-dm'
import { UserAvatar } from './UserAvatar'
import { useBackDismiss } from '../back-dismiss'

type MatrixProfileDto = components['schemas']['MatrixProfileDto']
type DeviceDto = components['schemas']['DeviceDto']

type Remote<T> =
  | { status: 'loading' }
  | { status: 'error'; message: string }
  | { status: 'ready'; value: T; refreshError: string | null }

/** A failed refresh keeps data that is already on screen. */
function keepShown<T>(current: Remote<T>, message: string): Remote<T> {
  if (current.status === 'ready') {
    return { status: 'ready', value: current.value, refreshError: message }
  }
  return { status: 'error', message }
}

/**
 * How long to wait before each further device read after a verification.
 *
 * `done` arrives before the server can report the new trust: it still has to
 * upload our signature and query the person's keys again, which waits for a
 * sync that can take 30 s. No frame announces the result.
 */
export const TRUST_RELOAD_DELAYS_MS: readonly number[] = [
  2_000, 4_000, 8_000, 15_000, 30_000,
]

/**
 * Whether the device list shows a finished verification. The device that took
 * part is trusted at once, so one verified device does not show it. All those
 * the person cross-signed do.
 */
function trustSettled(devices: readonly DeviceDto[]): boolean {
  return devices.every(
    (device) => !device.is_cross_signed_by_owner || device.is_verified,
  )
}

function blankToNull(value: string | null | undefined): string | null {
  const trimmed = value?.trim() ?? ''
  return trimmed === '' ? null : trimmed
}

/**
 * An action the web client does not offer yet.
 *
 * It stays a real button, drawn quiet, because a `title` tooltip is not shown
 * on touch and a disabled button does not receive the tap. Hover still shows
 * "coming soon". A tap opens the same notice.
 */
function UnavailableAction({ label }: { label: string }) {
  const [open, setOpen] = useState(false)
  return (
    <>
      <button
        type="button"
        class="quiet"
        title="coming soon"
        aria-haspopup="dialog"
        onClick={() => setOpen(true)}
      >
        {label}
      </button>
      {open && <ComingSoonNotice onClose={() => setOpen(false)} />}
    </>
  )
}

function ComingSoonNotice({ onClose }: { onClose: () => void }) {
  const { containerRef } = useModalFocus<HTMLDivElement>()
  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        onClose()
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
        aria-labelledby="user-info-coming-soon"
        onClick={(event) => {
          if (event.target === event.currentTarget) {
            onClose()
          }
        }}
      >
        <div class="overlay-panel coming-soon-dialog">
          <h2 id="user-info-coming-soon">Coming soon</h2>
          <div class="dialog-actions">
            <button type="button" onClick={onClose}>
              Close
            </button>
          </div>
        </div>
      </div>
    </BodyPortal>
  )
}

function localTrustLabel(state: string): string {
  switch (state) {
    case 'verified':
      return 'Verified'
    case 'black_listed':
      return 'Blacklisted'
    case 'ignored':
      return 'Ignored'
    case 'unset':
      return 'Unset'
    default:
      return state
  }
}

/**
 * Avatar source for the header. A room membership row wins, including when it
 * has no picture: that is the profile the timeline already shows. The global
 * profile is only the fallback when this room has no row for the user.
 */
function headerMember(
  userId: string,
  roomMember: MemberDto | undefined,
  profile: MatrixProfileDto | null,
): MemberDto | undefined {
  if (roomMember !== undefined) {
    return roomMember
  }
  if (profile === null) {
    return undefined
  }
  const avatar = blankToNull(profile.avatar_url)
  const name = blankToNull(profile.display_name)
  if (avatar === null && name === null) {
    return undefined
  }
  return {
    user_id: userId,
    membership: 'leave',
    display_name: name,
    avatar_url: avatar,
  }
}

export function UserInfoPanel({
  accountId,
  userId,
  ownUserId,
  members,
  selectedMember,
  onClose,
  onBack,
  focusClose = false,
}: {
  accountId: string
  userId: string
  ownUserId: string | null
  members: MembersStore
  selectedMember?: MemberDto
  onClose: (reason: 'dismiss' | 'dm') => void
  /**
   * Return to Room Information. Absent when the panel was not opened there.
   * `moveFocus` asks Room Information to take the focus this panel loses.
   */
  onBack?: (moveFocus: boolean) => void
  /**
   * Move focus to Close. Set only for the keyboard activation that opened a
   * closed panel. A pointer open, and a switch to another person, leave focus
   * where it was.
   */
  focusClose?: boolean
}) {
  const panel = useRef<HTMLElement>(null)
  // Android's Back does what the Back button does, when there is one. A tap
  // leaves focus outside the panel; a hardware keyboard may not.
  useBackDismiss(true, () =>
    onBack === undefined
      ? onClose('dismiss')
      : onBack(panel.current?.contains(document.activeElement) ?? false),
  )
  const location = useLocation()
  const { api, live, verification } = useServices()
  const reconnects = live.reconnects.value
  const closeButton = useRef<HTMLButtonElement>(null)
  const [profile, setProfile] = useState<Remote<MatrixProfileDto>>({
    status: 'loading',
  })
  const [devices, setDevices] = useState<Remote<readonly DeviceDto[]>>({
    status: 'loading',
  })
  const [avatarOpen, setAvatarOpen] = useState(false)
  const [startingVerify, setStartingVerify] = useState(false)
  const [verifyError, setVerifyError] = useState<string | null>(null)
  // Counts verifications that finished while this person is shown.
  const [trustRound, setTrustRound] = useState(0)
  // Drop the previous person before paint. An effect runs too late: the first
  // paint would label their profile and devices with the new id. A reconnect
  // is not a subject change, so the reads below refresh in place.
  const subjectKey = `${accountId}\0${userId}`
  const [shownSubject, setShownSubject] = useState(subjectKey)
  if (shownSubject !== subjectKey) {
    setShownSubject(subjectKey)
    setProfile({ status: 'loading' })
    setDevices({ status: 'loading' })
    setAvatarOpen(false)
    setStartingVerify(false)
    setVerifyError(null)
    setTrustRound(0)
  }
  const shown = useRef<string | null>(null)
  useEffect(() => {
    shown.current = subjectKey
    return () => {
      shown.current = null
    }
  }, [subjectKey])
  const userFlows = verification.flows.value.filter(
    (flow) => flow.accountId === accountId && flow.userId === userId,
  )
  const liveFlow = userFlows.find(
    (flow) => inboxVisible(flow) && flow.stage !== 'done',
  )
  const verifiedCount = userFlows.filter((flow) => flow.stage === 'done').length
  // Dismissing a finished verification lowers the count, and must not stop the
  // device reads it started.
  useEffect(() => {
    if (verifiedCount > 0) {
      setTrustRound((round) => round + 1)
    }
  }, [subjectKey, verifiedCount])

  const {
    startDm,
    pendingUserId,
    error: dmError,
    invalidate,
  } = useStartDm(accountId, (roomId) => {
    location.route(localRoomPath(accountId, roomId, null))
    onClose('dm')
  })
  // Either request creates the direct message when there is none, and the
  // server does not serialize the two, so running both can create two. The
  // store's row outlives this panel and a cancel, as the request does.
  const startingDm = pendingUserId !== null
  const verifyInFlight =
    startingVerify || userFlows.some((flow) => flow.flowId === null)
  const verifyBlocked =
    startingVerify || (liveFlow === undefined && (startingDm || verifyInFlight))

  const verify = async () => {
    if (verifyBlocked) {
      return
    }
    setVerifyError(null)
    if (liveFlow !== undefined) {
      verification.open(flowKey(liveFlow))
      return
    }
    setStartingVerify(true)
    const result = await verification.startUser(accountId, userId)
    // After a move to another person the flow stays in the verification list,
    // and does not open over what the user is doing now.
    if (shown.current !== subjectKey) {
      return
    }
    setStartingVerify(false)
    if (result.ok) {
      verification.open(result.key)
    } else {
      setVerifyError(result.message)
    }
  }

  // Keyboard opens land on Close. The name button's accessible name is the
  // visible name, so otherwise the keyboard stays on the timeline (and, on a
  // covered thread, on a control that is no longer reachable). A pointer open
  // does not move focus, and this does not run again when the person changes.
  useEffect(() => {
    if (!focusClose) {
      return
    }
    closeButton.current?.focus()
  }, [focusClose])

  // Cancel a direct-message start aimed at the previous person. Profile and
  // device state was reset above; setting it loading again here can land
  // after the new read and blank a result that already arrived.
  useEffect(() => {
    invalidate()
  }, [accountId, userId, invalidate])

  // Membership and the room profile come from the room's members store, which
  // the room page refreshes on open and on reconnect. The global profile is a
  // homeserver read. The device list is the local crypto cache and must not
  // wait on that read. An empty device list means Axon has never tracked that
  // user. Each read retries when the socket reconnects without blanking a
  // value that is already on screen.
  useEffect(() => {
    let cancelled = false
    void (async () => {
      try {
        const result = await api.GET(
          '/v1/accounts/{account_id}/users/{user_id}/profile',
          {
            params: { path: { account_id: accountId, user_id: userId } },
          },
        )
        if (cancelled) {
          return
        }
        if (result.error !== undefined || result.data === undefined) {
          const message = apiErrorMessage(result.error)
          setProfile((current) => keepShown(current, message))
          return
        }
        setProfile({
          status: 'ready',
          value: result.data.data,
          refreshError: null,
        })
      } catch (cause) {
        if (cancelled) {
          return
        }
        const message = cause instanceof Error ? cause.message : String(cause)
        setProfile((current) => keepShown(current, message))
      }
    })()
    return () => {
      cancelled = true
    }
  }, [api, accountId, userId, reconnects])

  useEffect(() => {
    let cancelled = false
    let timer: ReturnType<typeof setTimeout> | undefined
    const delays = trustRound > 0 ? [...TRUST_RELOAD_DELAYS_MS] : []
    const reloadLater = () => {
      const delay = delays.shift()
      if (delay !== undefined) {
        timer = setTimeout(() => void load(), delay)
      }
    }
    const load = async () => {
      try {
        const result = await api.GET('/v1/accounts/{account_id}/devices', {
          params: {
            path: { account_id: accountId },
            query: { user_id: userId },
          },
        })
        if (cancelled) {
          return
        }
        if (result.error !== undefined || result.data === undefined) {
          const message = apiErrorMessage(result.error)
          setDevices((current) => keepShown(current, message))
          reloadLater()
          return
        }
        setDevices({
          status: 'ready',
          value: result.data.data.devices,
          refreshError: null,
        })
        if (!trustSettled(result.data.data.devices)) {
          reloadLater()
        }
      } catch (cause) {
        if (cancelled) {
          return
        }
        const message = cause instanceof Error ? cause.message : String(cause)
        setDevices((current) => keepShown(current, message))
        reloadLater()
      }
    }
    void load()
    return () => {
      cancelled = true
      clearTimeout(timer)
    }
  }, [api, accountId, userId, reconnects, trustRound])

  // The paginated roster can include members outside the sync projection.
  // Keep the selected row for this opening until the live store has a row.
  const roomMember = members.members.value.get(userId) ?? selectedMember
  const readyProfile = profile.status === 'ready' ? profile.value : null
  const shownMember = headerMember(userId, roomMember, readyProfile)
  const headerName =
    roomMember !== undefined
      ? memberDisplay(roomMember)
      : (blankToNull(readyProfile?.display_name) ?? userId)
  const headerMxc = blankToNull(shownMember?.avatar_url)
  const self = ownUserId !== null && ownUserId === userId
  const roomName = blankToNull(roomMember?.display_name)
  const roomAvatar = blankToNull(roomMember?.avatar_url)
  const globalName = blankToNull(readyProfile?.display_name)
  const globalAvatar = blankToNull(readyProfile?.avatar_url)

  return (
    <aside
      ref={panel}
      id="user-info-panel"
      class="side-panel room-info-panel user-info-panel"
      aria-label="User information"
    >
      <div class="overlay-head">
        <h2>User information</h2>
        <div class="room-info-head-actions">
          {onBack !== undefined && (
            <button
              type="button"
              class="ghost"
              onClick={(event) => onBack(event.detail === 0)}
            >
              Back
            </button>
          )}
          <button
            ref={closeButton}
            type="button"
            class="ghost"
            onClick={() => onClose('dismiss')}
          >
            Close
          </button>
        </div>
      </div>

      <div class="user-info-intro">
        <div class="room-info-identity">
          {headerMxc === null ? (
            <UserAvatar
              accountId={accountId}
              userId={userId}
              displayName={headerName}
              member={shownMember}
            />
          ) : (
            <button
              type="button"
              class="room-info-avatar-button"
              aria-label={`View the ${headerName} avatar at full size`}
              onClick={() => setAvatarOpen(true)}
            >
              <UserAvatar
                accountId={accountId}
                userId={userId}
                displayName={headerName}
                member={shownMember}
              />
            </button>
          )}
          <div class="room-info-identity-copy">
            <p class="room-info-identity-name">{headerName}</p>
          </div>
        </div>

        {ownUserId !== null && (
          <div class="room-info-actions">
            {self ? (
              <UnavailableAction label="Edit display name" />
            ) : (
              <>
                <button
                  type="button"
                  disabled={startingDm || verifyInFlight}
                  onClick={() => void startDm(userId)}
                >
                  {startingDm ? 'Starting…' : 'Direct message'}
                </button>
                <UnavailableAction label="Ignore" />
                <button
                  type="button"
                  // Not `disabled`, which would drop keyboard focus to the
                  // page before the window can remember where to return it.
                  aria-disabled={verifyBlocked}
                  onClick={() => void verify()}
                >
                  {startingVerify
                    ? 'Starting verification…'
                    : liveFlow !== undefined
                      ? 'Continue verification'
                      : 'Verify'}
                </button>
              </>
            )}
          </div>
        )}
        {dmError !== null && (
          <p class="error" role="alert">
            {dmError}
          </p>
        )}
        {verifyError !== null && (
          <p class="error" role="alert">
            {verifyError}
          </p>
        )}
      </div>

      <section class="room-info-section" aria-labelledby="user-info-details">
        <h3 id="user-info-details">Details</h3>
        <dl class="detail-list">
          <DetailRow label="Matrix ID" value={userId} code />
          <DetailRow
            label="Membership"
            copyable={false}
            value={
              members.loading.value && roomMember === undefined
                ? 'Loading…'
                : roomMember === undefined
                  ? 'Not in this room'
                  : membershipLabel(roomMember.membership)
            }
          />
          {roomMember !== undefined && (
            <DetailRow label="Room display name" value={roomName} />
          )}
          {roomMember !== undefined && (
            <DetailRow label="Room avatar" value={roomAvatar} code />
          )}
          {profile.status === 'loading' && (
            <DetailRow label="Global profile" value={null} empty="Loading…" />
          )}
          {roomMember === undefined && profile.status === 'ready' && (
            <DetailRow label="Display name" value={globalName} />
          )}
          {roomMember === undefined && profile.status === 'ready' && (
            <DetailRow label="Avatar" value={globalAvatar} code />
          )}
          {roomMember !== undefined &&
            profile.status === 'ready' &&
            globalName !== roomName && (
              <DetailRow label="Global display name" value={globalName} />
            )}
          {roomMember !== undefined &&
            profile.status === 'ready' &&
            globalAvatar !== roomAvatar && (
              <DetailRow label="Global avatar" value={globalAvatar} code />
            )}
        </dl>
        {profile.status === 'error' && (
          <p class="error" role="alert">
            {profile.message}
          </p>
        )}
        {profile.status === 'ready' && profile.refreshError !== null && (
          <p class="error" role="alert">
            {profile.refreshError}
          </p>
        )}
      </section>

      <section class="room-info-section" aria-labelledby="user-info-devices">
        <h3 id="user-info-devices">Devices</h3>
        {devices.status === 'error' ? (
          <p class="error" role="alert">
            {devices.message}
          </p>
        ) : devices.status === 'loading' ? (
          <p class="muted">Loading devices…</p>
        ) : devices.value.length === 0 ? (
          <p class="muted">Axon has not tracked any devices for this user.</p>
        ) : (
          <ul class="user-device-list">
            {devices.value.map((device) => {
              const name = blankToNull(device.display_name) ?? 'Unnamed device'
              const algorithms =
                device.algorithms.length === 0
                  ? 'None'
                  : device.algorithms.join(', ')
              return (
                <li class="user-device" key={device.device_id}>
                  <span class="user-device-name">{name}</span>
                  <code>{device.device_id}</code>
                  <span class="muted">
                    {device.is_verified ? 'Verified' : 'Not verified'};{' '}
                    {device.is_cross_signed_by_owner
                      ? 'Cross-signed by owner'
                      : 'Not cross-signed by owner'}
                  </span>
                  <span class="muted">
                    Local trust: {localTrustLabel(device.local_trust_state)}
                  </span>
                  <span class="muted">Algorithms: {algorithms}</span>
                </li>
              )
            })}
          </ul>
        )}
        {devices.status === 'ready' && devices.refreshError !== null && (
          <p class="error" role="alert">
            {devices.refreshError}
          </p>
        )}
      </section>

      {avatarOpen && headerMxc !== null && (
        <Lightbox
          label={`${headerName} avatar`}
          caption={null}
          onClose={() => setAvatarOpen(false)}
        >
          <LightboxImage
            accountId={accountId}
            media={{
              kind: 'image',
              url: headerMxc,
              thumbnailUrl: null,
              filename: `${headerName} avatar`,
              caption: null,
              encrypted: false,
            }}
          />
        </Lightbox>
      )}
    </aside>
  )
}
