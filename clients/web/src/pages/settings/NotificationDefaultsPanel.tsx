import type { ComponentChildren } from 'preact'
import { useEffect, useId, useState } from 'preact/hooks'
import { InfoPopover } from '../../components/InfoPopover'
import { useServices } from '../../services'
import {
  defaultModeOf,
  EMPTY_NOTIFICATION_DEFAULTS,
  type DefaultNotificationMode,
  type NotificationDefaultsChoice,
  type NotificationDefaultsState,
  type NotificationRoomKind,
} from '../../stores/notification-defaults'
import {
  NOTIFICATION_MODE_UNSUPPORTED_MESSAGE,
  notificationModeLabel,
} from '../../stores/room-notification-mode'
import { NotificationKeywords } from './NotificationKeywords'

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
 * What a room on "Default" does, and the keywords that notify, for each
 * signed-in Matrix account (ADR 0145 § 5). Unlike the panel above it, which is
 * about this device, these are push rules on the homeserver.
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
      <h2>Matrix account notifications</h2>
      <p class="muted">
        These defaults apply when you don't set room-specific preferences. Each
        room's notifications are configured under its Room Information pane.
        These settings are saved to your Matrix account, so they apply on all
        devices and in all Matrix apps.
      </p>
      {unsupported ? (
        <p class="muted">{NOTIFICATION_MODE_UNSUPPORTED_MESSAGE}</p>
      ) : (
        <>
          {active.length > 1 && (
            <AllAccounts
              accountIds={active.map((account) => account.account_id)}
            />
          )}
          {active.map((account) => (
            <AccountDefaults
              key={account.account_id}
              accountId={account.account_id}
              userId={account.user_id}
              named={active.length > 1}
            />
          ))}
        </>
      )}
    </section>
  )
}

/** The value every entry shares, or `null` when they differ or one is unknown. */
function shared<T>(values: ReadonlyArray<T | null>): T | null {
  const [first = null] = values
  return values.every((value) => value === first) ? first : null
}

/**
 * One choice for every account. It is not a setting of its own: choosing here
 * writes that one setting to each account, which can then be changed below.
 */
function AllAccounts({ accountIds }: { accountIds: readonly string[] }) {
  const { notificationDefaults } = useServices()
  // The last choice made here, to tell its writes from a single account's.
  const [chosen, setChosen] = useState<NotificationDefaultsChoice | null>(null)
  const states = accountIds.map(
    (accountId) =>
      notificationDefaults.state.value.get(accountId) ??
      EMPTY_NOTIFICATION_DEFAULTS,
  )
  const loading = states.some(
    (state) => state.value === null && state.error === null,
  )
  // Any write holds the controls, but only this group's own choice shows in
  // them before it lands: one account's does not apply to the others.
  const saving = states.some((state) => state.saving !== null)
  const pending = states.some((state) => state.saving === chosen)
    ? chosen
    : null
  // An account that could not be loaded says so below. What it holds is
  // unknown, which is not the same as different, so it is left out here.
  const loaded = states.flatMap((state) =>
    state.value === null ? [] : [state.value],
  )
  const switches = loaded.map((value) => value.all_disabled ?? null)
  const hasKeywords = loaded.some((value) => value.keywords !== undefined)
  // Those of every account, because one whose notifications are off hides its
  // own list: a keyword it holds would otherwise be out of sight here too.
  const keywords = [
    ...new Set(loaded.flatMap((value) => value.keywords ?? [])),
  ].sort((a, b) => a.localeCompare(b))
  const choose = (choice: NotificationDefaultsChoice) => {
    setChosen(choice)
    for (const accountId of accountIds) {
      void notificationDefaults.set(accountId, choice)
    }
  }

  return (
    <div class="notification-defaults" role="group" aria-label="All accounts">
      <h3>All accounts</h3>
      {loading ? (
        <p class="muted">Loading…</p>
      ) : loaded.length === 0 ? (
        <p class="muted">None of the accounts below could be loaded.</p>
      ) : (
        <>
          <p class="muted">
            A choice here replaces that setting on every account below. You can
            then change any account on its own.
            {hasKeywords &&
              ' A keyword added or removed here is added to or removed from every account, even one with its notifications disabled.'}
          </p>
          <Controls
            // A server without the switch reports it for no account.
            allDisabled={
              switches.every((value) => value === null)
                ? undefined
                : shared(switches)
            }
            modeOf={(kind) =>
              shared(loaded.map((value) => defaultModeOf(value.defaults, kind)))
            }
            pending={pending}
            saving={saving}
            onChoose={choose}
            mixedSwitch="On for some accounts and off for others."
            mixedMode={() => 'The accounts below differ.'}
          >
            {hasKeywords && (
              <NotificationKeywords
                all
                keywords={keywords}
                states={states}
                onChoose={choose}
              />
            )}
          </Controls>
        </>
      )}
      <p class="notification-defaults-status muted" role="status">
        {saving && 'Saving…'}
      </p>
      {chosen !== null &&
        states.some((state) => state.failure?.choice === chosen) && (
          <p class="error" role="alert">
            Not every account could be changed. See each account below.
          </p>
        )}
    </div>
  )
}

/**
 * The switch, the two dropdowns and, as `children`, the keywords, for one
 * account or for all of them. Only the switch changes anything while
 * everything is off, so the rest is hidden then.
 */
function Controls({
  allDisabled,
  modeOf,
  pending,
  saving,
  onChoose,
  mixedSwitch,
  mixedMode,
  children,
}: {
  /** `null` when mixed, `undefined` on a server without the switch. */
  allDisabled: boolean | null | undefined
  /** `null` when mixed. */
  modeOf: (kind: NotificationRoomKind) => DefaultNotificationMode | null
  /** The choice to show until its write is answered. */
  pending: NotificationDefaultsState['saving']
  /** Whether a write is out, so no other choice can be made. */
  saving: boolean
  onChoose: (choice: NotificationDefaultsChoice) => void
  mixedSwitch?: string
  mixedMode: (kind: NotificationRoomKind) => string
  children?: ComponentChildren
}) {
  const id = useId()
  const pendingSwitch =
    pending !== null && 'allDisabled' in pending ? pending.allDisabled : null
  const checked = pendingSwitch ?? allDisabled
  const kinds = checked === true ? [] : KINDS

  return (
    <>
      {allDisabled !== undefined && (
        <>
          <div class="info-heading">
            <label class="setting-row">
              <input
                type="checkbox"
                ref={(input) => {
                  if (input !== null) input.indeterminate = checked === null
                }}
                checked={checked === true}
                disabled={saving}
                aria-describedby={checked === null ? `${id}-all` : undefined}
                onChange={(event) =>
                  onChoose({ allDisabled: event.currentTarget.checked })
                }
              />
              Disable all notifications
            </label>
            <InfoPopover
              label="About turning off notifications"
              noteLabel="Turning off notifications"
            >
              Nothing notifies, mentions included, and new messages add no
              unread count. Other settings are kept and apply again when you
              turn this off.
            </InfoPopover>
          </div>
          {checked === null && (
            <p id={`${id}-all`} class="muted setting-detail">
              {mixedSwitch}
            </p>
          )}
        </>
      )}
      {kinds.map(({ kind, label }) => {
        const pendingMode =
          pending !== null && 'kind' in pending && pending.kind === kind
            ? pending.mode
            : null
        const selected = pendingMode ?? modeOf(kind)
        const name = `${id}-${kind}`
        return (
          <div key={kind} class="notification-default">
            <label class="notification-default-row">
              {label}
              <select
                value={selected ?? ''}
                disabled={saving}
                aria-busy={pendingMode !== null}
                aria-describedby={
                  selected === null ? `${name}-mixed` : undefined
                }
                onChange={(event) => {
                  const mode = MODES.find(
                    (option) => option === event.currentTarget.value,
                  )
                  if (mode !== undefined) onChoose({ kind, mode })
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
                {mixedMode(kind)}
              </p>
            )}
          </div>
        )
      })}
      {checked !== true && children}
    </>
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
  const state =
    notificationDefaults.state.value.get(accountId) ??
    EMPTY_NOTIFICATION_DEFAULTS
  const { value, saving } = state

  return (
    <div
      class="notification-defaults"
      role="group"
      aria-label={`Notifications for ${userId}`}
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
      {value !== null && (
        <Controls
          allDisabled={value.all_disabled}
          modeOf={(kind) => defaultModeOf(value.defaults, kind)}
          pending={saving}
          saving={saving !== null}
          onChoose={(choice) =>
            void notificationDefaults.set(accountId, choice)
          }
          mixedMode={(kind) =>
            `Encrypted and unencrypted rooms differ. Encrypted rooms: ${notificationModeLabel(value.defaults[kind].encrypted)}. Unencrypted rooms: ${notificationModeLabel(value.defaults[kind].unencrypted)}. Choosing one here sets both.`
          }
        >
          {value.keywords !== undefined && (
            <NotificationKeywords
              keywords={value.keywords}
              states={[state]}
              onChoose={(choice) =>
                void notificationDefaults.set(accountId, choice)
              }
            />
          )}
        </Controls>
      )}
      <p class="notification-defaults-status muted" role="status">
        {saving !== null && 'Saving…'}
      </p>
      {state.failure !== null && (
        <p class="error" role="alert">
          {state.failure.message}
        </p>
      )}
    </div>
  )
}
