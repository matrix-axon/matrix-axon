import { useEffect, useId } from 'preact/hooks'
import { useServices } from '../../services'
import {
  defaultModeOf,
  EMPTY_NOTIFICATION_DEFAULTS,
  type DefaultNotificationMode,
  type NotificationRoomKind,
} from '../../stores/notification-defaults'
import {
  NOTIFICATION_MODE_UNSUPPORTED_MESSAGE,
  notificationModeLabel,
} from '../../stores/room-notification-mode'

/**
 * The push rules split rooms by member count, not by whether a room is marked
 * as a direct message, so the labels say what is counted.
 */
const KINDS: ReadonlyArray<{ kind: NotificationRoomKind; label: string }> = [
  { kind: 'one_to_one', label: 'Rooms with two people' },
  { kind: 'group', label: 'All other rooms' },
]

const MODES: readonly DefaultNotificationMode[] = [
  'all',
  'mentions_and_keywords',
]

/**
 * What a room on "Default" does, for each signed-in Matrix account (ADR 0145
 * § 5). Unlike the panel above it, which is about this device, these are push
 * rules on the homeserver.
 */
export function NotificationDefaultsPanel() {
  const { accounts, notificationDefaults } = useServices()
  const active = accounts.accounts.value.filter(
    (account) => account.state === 'active',
  )
  const ids = active.map((account) => account.account_id).join(' ')
  useEffect(() => {
    notificationDefaults.show(ids === '' ? [] : ids.split(' '))
  }, [notificationDefaults, ids])
  // Leaving the page stops showing the accounts, so returning reads again.
  useEffect(() => () => notificationDefaults.show([]), [notificationDefaults])

  if (active.length === 0) return null
  // One server answers for every account, so say this once.
  const unsupported = active.some(
    (account) =>
      notificationDefaults.state.value.get(account.account_id)?.unsupported,
  )
  return (
    <section class="panel">
      <h2>Room defaults</h2>
      <p class="muted">
        What notifies you in a room that has no notification setting of its own.
        To change one room, open its Room Information. These defaults are saved
        to your Matrix account, so they apply on all your devices and in other
        Matrix apps.
      </p>
      {unsupported ? (
        <p class="muted">{NOTIFICATION_MODE_UNSUPPORTED_MESSAGE}</p>
      ) : (
        active.map((account) => (
          <AccountDefaults
            key={account.account_id}
            accountId={account.account_id}
            userId={account.user_id}
            named={active.length > 1}
          />
        ))
      )}
    </section>
  )
}

function AccountDefaults({
  accountId,
  userId,
  named,
}: {
  accountId: string
  userId: string
  /** Whether to head the group with its account: only when there are several. */
  named: boolean
}) {
  const { notificationDefaults } = useServices()
  const id = useId()
  const state =
    notificationDefaults.state.value.get(accountId) ??
    EMPTY_NOTIFICATION_DEFAULTS
  const { value, saving } = state

  return (
    <div
      class="notification-defaults"
      role="group"
      aria-label={`Room defaults for ${userId}`}
    >
      {named && <h3>{userId}</h3>}
      {value === null && state.error === null && <p class="muted">Loading…</p>}
      {state.error !== null && (
        <div role="alert">
          <p class="error">
            {value === null
              ? 'Could not load the defaults'
              : 'Could not refresh the defaults'}
            : {state.error}
          </p>
          <button
            type="button"
            class="ghost"
            onClick={() => notificationDefaults.retry(accountId)}
          >
            Retry
          </button>
        </div>
      )}
      {value !== null &&
        KINDS.map(({ kind, label }) => {
          const stored = defaultModeOf(value, kind)
          const selected = saving?.kind === kind ? saving.mode : stored
          const name = `${id}-${kind}`
          return (
            <div key={kind} class="notification-default">
              <label class="notification-default-row">
                {label}
                <select
                  value={selected ?? ''}
                  disabled={saving !== null}
                  aria-busy={saving?.kind === kind}
                  aria-describedby={
                    selected === null ? `${name}-mixed` : undefined
                  }
                  onChange={(event) => {
                    const mode = MODES.find(
                      (option) => option === event.currentTarget.value,
                    )
                    if (mode !== undefined) {
                      void notificationDefaults.set(accountId, { kind, mode })
                    }
                  }}
                >
                  {selected === null && (
                    <option value="" disabled>
                      Mixed
                    </option>
                  )}
                  {MODES.map((mode) => (
                    <option key={mode} value={mode}>
                      {notificationModeLabel(mode)}
                    </option>
                  ))}
                </select>
              </label>
              {selected === null && (
                <p id={`${name}-mixed`} class="muted">
                  Set differently in another app. Encrypted rooms:{' '}
                  {notificationModeLabel(value[kind].encrypted)}. Unencrypted
                  rooms: {notificationModeLabel(value[kind].unencrypted)}.
                  Choosing one here sets both.
                </p>
              )}
            </div>
          )
        })}
      <p class="notification-defaults-status muted" role="status">
        {saving !== null && 'Saving…'}
      </p>
      {state.saveError !== null && (
        <p class="error" role="alert">
          {state.saveError}
        </p>
      )}
    </div>
  )
}
