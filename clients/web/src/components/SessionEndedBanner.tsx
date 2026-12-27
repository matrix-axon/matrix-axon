import { useState } from 'preact/hooks'
import { useLocation } from 'preact-iso'
import { appLocalStorage, appUrl } from '../app-base'
import { useServices } from '../services'
import { SETTINGS_ACCOUNTS_PATH, signInAgainPath } from '../settings-paths'
import { sessionEnded, type Account } from '../stores/accounts'

const DISMISSED_KEY = 'axon.session-ended-dismissed'

/** Which sign-out each account's notice was dismissed for, by its time. */
function readDismissed(): Record<string, string> {
  try {
    const stored: unknown = JSON.parse(
      appLocalStorage().getItem(DISMISSED_KEY) ?? '{}',
    )
    return typeof stored === 'object' && stored !== null
      ? (stored as Record<string, string>)
      : {}
  } catch {
    return {}
  }
}

function writeDismissed(dismissed: Record<string, string>): void {
  try {
    appLocalStorage().setItem(DISMISSED_KEY, JSON.stringify(dismissed))
  } catch {
    // Full or blocked storage: the dismissal lasts for this visit.
  }
}

/**
 * Says that a homeserver ended an account's session (ADR 0154). The account's
 * rooms leave the room list at the same moment, so without this they would
 * just disappear.
 *
 * A dismissal is kept, because signing the device out may have been the
 * user's own doing, and it holds for that one sign-out only. The Accounts page
 * says the same on the account's card, so the notice is not shown there.
 */
export function SessionEndedBanner() {
  const { accounts } = useServices()
  const { path } = useLocation()
  const [dismissed, setDismissed] = useState(readDismissed)

  const ended = accounts.accounts.value.filter(
    (account) =>
      sessionEnded(account) &&
      dismissed[account.account_id] !== account.session_rejected_at,
  )
  if (ended.length === 0 || path === SETTINGS_ACCOUNTS_PATH) {
    return null
  }

  const dismiss = (): void => {
    // Rebuilt from the accounts there are, so old entries do not pile up.
    const next = Object.fromEntries(
      accounts.accounts.value
        .filter(sessionEnded)
        .map((account) => [account.account_id, account.session_rejected_at]),
    ) as Record<string, string>
    writeDismissed(next)
    setDismissed(next)
  }

  return (
    <div
      class="banner notice info shell-banner session-ended-banner"
      role="status"
    >
      <span>{sessionEndedMessage(ended)}</span>
      <span class="session-ended-banner-actions">
        <a
          class="button-like"
          href={appUrl(
            ended.length === 1
              ? signInAgainPath(ended[0].account_id)
              : SETTINGS_ACCOUNTS_PATH,
          )}
        >
          Sign in again
        </a>
        <button
          type="button"
          class="ghost"
          aria-label="Dismiss signed-out notice"
          onClick={dismiss}
        >
          ×
        </button>
      </span>
    </div>
  )
}

function sessionEndedMessage(ended: readonly Account[]): string {
  const names = new Intl.ListFormat('en').format(
    ended.map((account) => account.user_id),
  )
  return ended.length === 1
    ? `The homeserver signed ${names} out. Its rooms are hidden until you sign in again.`
    : `The homeserver signed out ${names}. Their rooms are hidden until you sign in again.`
}
