import { signal } from '@preact/signals'
import { inBackground, type ApiClient } from '../api/client'
import { timelineEvent } from '../api/frames'
import type { components } from '../api/schema'
import type { LiveConnection } from './live-connection'

type PowerLevelsDto = components['schemas']['PowerLevelsDto']

/**
 * Whether the account may redact other people's messages in a room, which is
 * also what lets it end other people's polls (ADR 0155 section 2).
 *
 * Read when something first asks about a room. Read again when that room's
 * power levels change on the live socket, and after a reconnect, which may
 * have missed the change. The answer only decides what is offered: the server
 * checks again.
 */
export interface RedactPowerStore {
  /** `null`: not known, because the read is not back or it failed. */
  mayRedactOthers(accountId: string, roomId: string): boolean | null
  /** Read it, unless it is being read or the last read worked. */
  ensure(accountId: string, roomId: string): void
  /** Forget everything, as at sign-out. */
  reset(): void
}

export function createRedactPowerStore(
  api: ApiClient,
  live: Pick<LiveConnection, 'subscribe' | 'onRecovery'>,
): RedactPowerStore {
  const known = signal<ReadonlyMap<string, boolean>>(new Map())
  /** The newest read of each room asked about. */
  const reads = new Map<
    string,
    { ref: [string, string]; ticket: number; failed?: true }
  >()
  let tickets = 0

  const keyOf = (accountId: string, roomId: string) => `${accountId}\0${roomId}`

  function read(accountId: string, roomId: string): void {
    const key = keyOf(accountId, roomId)
    const ticket = (tickets += 1)
    reads.set(key, { ref: [accountId, roomId], ticket })
    const isNewest = () => reads.get(key)?.ticket === ticket
    // What an earlier read said stands. The next `ensure` asks again.
    const fail = () => {
      if (isNewest()) reads.get(key)!.failed = true
    }
    inBackground(
      api
        .GET('/v1/accounts/{account_id}/rooms/{room_id}/power_levels', {
          params: { path: { account_id: accountId, room_id: roomId } },
        })
        .then(({ data }) => {
          if (data === undefined) fail()
          else if (isNewest())
            known.value = new Map(known.peek()).set(key, mayRedact(data.data))
        }, fail),
    )
  }

  live.subscribe((frame) => {
    const event = timelineEvent(frame)
    if (
      event !== null &&
      (event.type === 'm.room.power_levels' ||
        event.type === 'm.room.create') &&
      reads.has(keyOf(event.account_id, event.room_id))
    ) {
      read(event.account_id, event.room_id)
    }
  })
  live.onRecovery(() => {
    for (const { ref } of [...reads.values()]) read(...ref)
  })

  return {
    mayRedactOthers: (accountId, roomId) =>
      known.value.get(keyOf(accountId, roomId)) ?? null,
    ensure(accountId, roomId) {
      const last = reads.get(keyOf(accountId, roomId))
      if (last === undefined || last.failed === true) read(accountId, roomId)
    },
    reset() {
      reads.clear()
      // Guarded, because this runs in an effect (`connectPolls`).
      if (known.peek().size > 0) known.value = new Map()
    },
  }
}

function mayRedact({ own_level, redact }: PowerLevelsDto): boolean {
  return own_level === 'infinite' || own_level >= redact
}
