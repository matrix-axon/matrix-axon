import type { components } from './schema'

export const ENCRYPTION_RECOVERY_PATH =
  '/v1/accounts/{account_id}/encryption/recovery'

// Allow for account acquisition (15s), identity and backup rechecks (30s
// each), authorization (210s), recovery preparation (90s), and Secret Storage
// preparation, publication and read-back (30s each), plus time to receive the
// response.
export const ENCRYPTION_RECOVERY_TIMEOUT_MS = 480_000

export const BACKUP_COVERAGE_PATH = '/v1/accounts/{account_id}/backup/coverage'
export const BACKUP_IMPORT_PATH = '/v1/accounts/{account_id}/backup/import'

// Account acquisition (15s) and the inspection (120s), plus a margin.
export const BACKUP_COVERAGE_TIMEOUT_MS = 140_000
// The same, plus the import (180s) and the second comparison (60s).
export const BACKUP_IMPORT_TIMEOUT_MS = 380_000

export type EncryptionRecoveryRequest =
  components['schemas']['EncryptionRecoveryRequest']
export type EncryptionRecoveryResponse =
  components['schemas']['EncryptionRecoveryResponse']
export type BackupCoverage = components['schemas']['BackupCoverageDto']
export type BackupVersionCoverage =
  components['schemas']['BackupVersionCoverageDto']
export type BackupImport = components['schemas']['BackupImportDto']
