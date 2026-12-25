import type { components } from './schema'

export const ENCRYPTION_RECOVERY_PATH =
  '/v1/accounts/{account_id}/encryption/recovery'

// Allow for account acquisition (15s), identity recheck (30s), authorization
// (210s), recovery preparation (90s), and Secret Storage preparation,
// publication and read-back (30s each), plus time to receive the response.
export const ENCRYPTION_RECOVERY_TIMEOUT_MS = 450_000

export type EncryptionRecoveryRequest =
  components['schemas']['EncryptionRecoveryRequest']
export type EncryptionRecoveryResponse =
  components['schemas']['EncryptionRecoveryResponse']
