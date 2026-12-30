import type {
  BackupCoverage,
  BackupVersionCoverage,
} from '../../../api/encryption-recovery'
import { useServices } from '../../../services'
import { roomTitle } from '../../../stores/room-list'

const MAX_ROOMS = 10

const UNREADABLE: Record<
  NonNullable<BackupVersionCoverage['unreadable_reason']>,
  string
> = {
  unsupported_algorithm: 'it uses a format Axon does not support',
  too_large: 'there is too much backup data to check at once',
  changed: 'it kept changing during the check',
  timed_out: 'the check ran out of time',
  read_failed: 'the homeserver did not return it',
}

/** The report's answer in one or two sentences. */
export function coverageSummary(coverage: BackupCoverage): string {
  switch (coverage.outcome) {
    case 'no_backup':
      return 'Your homeserver has no room-key backup for this account, so a reset deletes no backed-up keys.'
    case 'covered':
      return 'Axon has every room key in the backups this reset would delete.'
    case 'keys_at_risk':
      return coverage.complete
        ? 'These backups hold room keys that Axon does not fully have. A reset would delete those copies.'
        : 'These backups hold room keys that Axon does not fully have. A reset would delete those copies. Axon could not check everything, so there may be more.'
    case 'uncertain':
      return 'Axon could not fully check these backups. They may hold room keys that Axon does not have, and a reset would delete them.'
  }
}

function versionDetail(version: BackupVersionCoverage): string {
  const { comparison, covered, missing, narrower, total, unverified } = version
  if (comparison === 'none') {
    const reason = UNREADABLE[version.unreadable_reason ?? 'read_failed']
    return `not checked, because ${reason}. It holds ${total} ${total === 1 ? 'key' : 'keys'}.`
  }
  const parts = [`Axon has ${covered} of ${total} keys`]
  if (missing > 0) parts.push(`${missing} missing`)
  if (narrower > 0)
    parts.push(`${narrower} that Axon can only use for later messages`)
  if (unverified > 0) parts.push(`${unverified} that could not be read`)
  const counts = `${parts.join(', ')}.`
  return comparison === 'metadata'
    ? `${counts} Axon does not have the key to this backup, so these counts are unconfirmed.`
    : counts
}

export function BackupCoverageReport({
  accountId,
  coverage,
}: {
  accountId: string
  coverage: BackupCoverage
}) {
  const { rooms } = useServices()
  const affected = [
    ...new Set(
      coverage.versions.flatMap((version) =>
        version.rooms.map((room) => room.room_id),
      ),
    ),
  ]
  const name = (roomId: string) => {
    // Another account can be in the same room and title it differently.
    const room = rooms.rooms.value.find(
      (entry) => entry.account_id === accountId && entry.room_id === roomId,
    )
    return room === undefined ? roomId : roomTitle(room, rooms.titles.value)
  }
  return (
    <>
      <p>
        <strong>{coverageSummary(coverage)}</strong>
      </p>
      {coverage.versions.length > 0 && (
        <ul class="backup-coverage-list">
          {coverage.versions.map((version) => (
            <li key={version.version}>
              Backup {version.version}: {versionDetail(version)}
            </li>
          ))}
        </ul>
      )}
      {!coverage.versions_complete && (
        <p>There may be other backup versions that Axon could not find.</p>
      )}
      {affected.length > 0 && (
        <details>
          <summary>Rooms with keys at risk</summary>
          <ul class="backup-coverage-list">
            {affected.slice(0, MAX_ROOMS).map((roomId) => (
              <li key={roomId}>{name(roomId)}</li>
            ))}
            {affected.length > MAX_ROOMS && <li>And more</li>}
          </ul>
        </details>
      )}
      {coverage.versions.length > 0 && (
        <p class="muted">
          This check covers only the backups on your homeserver. Your other
          devices and exported key files may hold more copies.
        </p>
      )}
    </>
  )
}
