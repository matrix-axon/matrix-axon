import { useEffect } from 'preact/hooks'
import { useServices } from '../services'
import {
  emptyRoomNotificationMode,
  NOTIFICATION_MODE_UNSUPPORTED_MESSAGE,
  notificationModeLabel,
  ROOM_NOTIFICATION_SETTINGS,
  roomNotificationKey,
  type RoomNotificationModeDto,
  type RoomNotificationSetting,
} from '../stores/room-notification-mode'

const SETTING_DETAIL: Record<RoomNotificationSetting, string> = {
  default: 'Use your account setting for this kind of room.',
  all: 'Notify for every message.',
  mentions_and_keywords:
    'Notify only when someone mentions you or uses one of your keywords.',
  mute: 'Never notify. New messages still mark the room as active.',
}

/**
 * The label for one choice. `default` names the mode it gives, but only when
 * the room is on `default`: the server reports the account default for a
 * room's kind only as that room's mode in force.
 */
function settingLabel(
  setting: RoomNotificationSetting,
  value: RoomNotificationModeDto | null,
): string {
  if (setting !== 'default') return notificationModeLabel(setting)
  if (value?.mode === 'default') {
    return `Default (${notificationModeLabel(value.effective_mode)})`
  }
  return 'Default'
}

/**
 * The room's notification mode in Room Information (ADR 0145 § 5). The room
 * must be joined; the panel leaves the section out for spaces, which carry
 * no messages to notify about.
 */
export function RoomNotificationsSection({
  accountId,
  roomId,
}: {
  accountId: string
  roomId: string
}) {
  const { roomNotificationMode } = useServices()
  useEffect(() => {
    roomNotificationMode.show({ accountId, roomId })
  }, [roomNotificationMode, accountId, roomId])
  // Closing the panel stops showing the room, so opening it again re-reads.
  useEffect(() => () => roomNotificationMode.show(null), [roomNotificationMode])

  // The store is told which room to show in an effect, so the first render
  // after a switch still holds the previous room's answer.
  const key = roomNotificationKey(accountId, roomId)
  const stored = roomNotificationMode.state.value
  const state = stored.key === key ? stored : emptyRoomNotificationMode(key)
  const checked: RoomNotificationSetting | null =
    state.saving ?? state.value?.mode ?? null
  const name = `room-notifications-${key}`

  return (
    <section
      class="room-info-section"
      aria-labelledby="room-info-notifications"
    >
      <h3 id="room-info-notifications">Notifications</h3>
      {state.unsupported && (
        <p class="muted">{NOTIFICATION_MODE_UNSUPPORTED_MESSAGE}</p>
      )}
      {state.value === null && state.error === null && !state.unsupported && (
        <p class="muted">Loading…</p>
      )}
      {state.error !== null && (
        <div class="room-info-details-error" role="alert">
          <p class="error">
            {state.value === null
              ? 'Could not load notifications'
              : 'Could not refresh notifications'}
            : {state.error}
          </p>
          <button
            type="button"
            class="ghost"
            onClick={() => roomNotificationMode.retry()}
          >
            Retry
          </button>
        </div>
      )}
      {state.value !== null && !state.unsupported && (
        <div
          class="settings-radio-list"
          role="radiogroup"
          aria-label="Notifications"
          aria-busy={state.saving !== null}
        >
          {ROOM_NOTIFICATION_SETTINGS.map((setting) => (
            <div key={setting}>
              <label class="setting-row">
                <input
                  type="radio"
                  name={name}
                  value={setting}
                  checked={checked === setting}
                  disabled={state.saving !== null}
                  aria-describedby={`${name}-${setting}`}
                  onChange={() =>
                    void roomNotificationMode.set(accountId, roomId, setting)
                  }
                />
                {settingLabel(setting, state.value)}
              </label>
              <p id={`${name}-${setting}`} class="muted setting-detail">
                {SETTING_DETAIL[setting]}
              </p>
            </div>
          ))}
        </div>
      )}
      {state.saving !== null && (
        <p class="room-info-status" role="status">
          Saving…
        </p>
      )}
      {state.saveError !== null && (
        <p class="error" role="alert">
          {state.saveError}
        </p>
      )}
    </section>
  )
}
