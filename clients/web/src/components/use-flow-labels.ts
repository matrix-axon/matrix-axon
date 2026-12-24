import { useEffect } from 'preact/hooks'
import { useServices } from '../services'
import { flowTitle, type VerificationFlow } from '../stores/verification'

/**
 * How the verification surfaces name a flow: the title, with the other
 * device's name once it is known, and which of the user's accounts the flow
 * belongs to. The account is null while only one is active.
 */
export function useFlowLabels(flows: readonly VerificationFlow[]): {
  title: (flow: VerificationFlow) => string
  account: (flow: VerificationFlow) => string | null
} {
  const { verification, accounts } = useServices()
  const devices = verification.devicesByAccount.value
  const active = accounts.accounts.value.filter(
    (account) => account.state === 'active',
  )

  useEffect(() => {
    flows.forEach((flow) => verification.ensureDeviceName(flow))
  }, [flows, verification])

  return {
    title: (flow) => flowTitle(flow, devices[flow.accountId]),
    account: (flow) => {
      if (active.length < 2) {
        return null
      }
      const own = active.find((entry) => entry.account_id === flow.accountId)
      return `as ${own?.user_id ?? flow.accountId}`
    },
  }
}
