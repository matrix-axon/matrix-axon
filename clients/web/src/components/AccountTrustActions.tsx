import { useServices } from '../services'
import type { Account } from '../stores/accounts'
import { appUrl } from '../app-base'
import { SETTINGS_ACCOUNTS_PATH } from '../settings-paths'

export function AccountTrustActions({
  account,
  onVerify,
  onRecover,
}: {
  account: Account
  onVerify?: () => void
  onRecover?: () => void
}) {
  const { verification } = useServices()
  const query = new URLSearchParams({ recover: account.account_id })
  return (
    <span class="account-trust-actions">
      <button
        type="button"
        class="ghost"
        onClick={() => {
          onVerify?.()
          verification.openPicker({
            accountId: account.account_id,
            ownDeviceId: account.device_id || null,
          })
        }}
      >
        Verify device
      </button>
      {onRecover === undefined ? (
        <a href={appUrl(`${SETTINGS_ACCOUNTS_PATH}?${query}`)}>Recover keys</a>
      ) : (
        <button type="button" class="ghost" onClick={onRecover}>
          Recover keys
        </button>
      )}
    </span>
  )
}

export const OWN_IDENTITY_WARNING =
  'Your Matrix identity changed. Verify this Axon device again or use your recovery key.'
