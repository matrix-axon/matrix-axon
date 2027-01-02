/**
 * Each account's image packs, as Settings lists them, and the choice that
 * offers one in every room (ADR 0156 §§ 6 and 7).
 *
 * The store holds the accounts `show` names. It reads each when it is first
 * shown, again on any frame that can change the account's packs (§ 4), and
 * again after a reconnect, because the bus drops frames while the socket is
 * down.
 *
 * It also counts those changes for every account, shown or not, as
 * `revision`. Whatever else holds an account's packs, such as the composer's
 * completions, drops them when the number changes.
 *
 * One read per account is out at a time, and a change that arrives meanwhile
 * asks for one more. Writes that land while a read is out are applied on top of
 * its answer, which may predate them and would undo them on screen.
 *
 * An account's packs are written one at a time: the server takes a lock for
 * each write, so sent together the last ones would time out waiting for the
 * first. They go on after the page is left, and show as saving when it is opened
 * again.
 */
import { batch, effect, signal, type ReadonlySignal } from '@preact/signals'
import {
  apiErrorMessage,
  requestFailureMessage,
  type ApiClient,
} from '../api/client'
import {
  accountDataChange,
  roomDetailsChange,
  type LiveFrame,
} from '../api/frames'
import type { components } from '../api/schema'
import type { LiveConnection } from './live-connection'

export type ImagePack = components['schemas']['ImagePackDto']
export type ImagePackList = components['schemas']['ImagePacksDto']
export type ImagePackUsage = components['schemas']['ImagePackUsage']

/** The account data that enables packs, and the legacy personal pack. */
const PACK_ACCOUNT_DATA: ReadonlySet<string> = new Set([
  'm.image_pack.rooms',
  'im.ponies.emote_rooms',
  'im.ponies.user_emotes',
])

/** Names a room's pack within an account. An empty state key is a valid one. */
export function packKey(roomId: string, stateKey: string): string {
  return `${roomId}\0${stateKey}`
}

/** One room's pack, as a write names it. */
export interface ImagePackRef {
  roomId: string
  stateKey: string
}

export interface ImagePackFailure {
  /** What the write asked for. */
  enabled: boolean
  message: string
}

export interface AccountImagePacks {
  /** The last answer for the account; kept across a failed re-read. */
  value: ImagePackList | null
  /** Why the last read failed, or `null`. */
  error: string | null
  /** What each write out or waiting its turn asks for, by `packKey`. */
  saving: ReadonlyMap<string, boolean>
  /**
   * The last write of each pack that failed, by `packKey`. Cleared by the
   * pack's next write, or by a read that finds what it asked for, which
   * proves it landed after all.
   */
  failures: ReadonlyMap<string, ImagePackFailure>
}

export interface ImagePacksStore {
  /** The shown accounts' packs, by account id. */
  state: ReadonlySignal<ReadonlyMap<string, AccountImagePacks>>
  /**
   * How many times the packs the account is offered may have changed. Reading
   * it in a render or an effect subscribes to it.
   */
  revision(accountId: string): number
  /** Keep exactly these accounts, reading any that were not shown already. */
  show(accountIds: readonly string[]): void
  /** Read one shown account again. */
  refresh(accountId: string): void
  /**
   * Offer packs in every room, or stop. Leaves out a pack that is still
   * saving, and stops at the first that fails. Answers whether all worked.
   */
  setEnabled(
    accountId: string,
    packs: readonly ImagePackRef[],
    enabled: boolean,
  ): Promise<boolean>
  /** Stop listening for frames and reconnects. */
  dispose(): void
}

export const EMPTY_IMAGE_PACKS: AccountImagePacks = {
  value: null,
  error: null,
  saving: new Map(),
  failures: new Map(),
}

/**
 * Whether `frame` can change which packs its account is offered (§ 4): a pack
 * itself, which rooms and spaces the account is in, the list of enabled packs,
 * or the legacy personal pack.
 */
export function changesImagePacks(frame: LiveFrame): boolean {
  const details = roomDetailsChange(frame)
  if (details !== null) {
    return (
      details.sources.has('image_packs') || details.sources.has('space_graph')
    )
  }
  const data = accountDataChange(frame)
  return data !== null && PACK_ACCOUNT_DATA.has(data.eventType)
}

/** Whether `list` has the pack enabled, offered here or not. */
function isEnabled(list: ImagePackList, key: string): boolean {
  const named = (pack: {
    room_id?: string | null
    state_key?: string | null
  }) =>
    pack.room_id != null &&
    pack.state_key != null &&
    packKey(pack.room_id, pack.state_key) === key
  return (
    list.unavailable.some(named) ||
    list.packs.some((pack) => pack.enabled && named(pack))
  )
}

/** `list` as it is once the pack has been written. */
function withEnabled(
  list: ImagePackList,
  { roomId, stateKey }: ImagePackRef,
  enabled: boolean,
): ImagePackList {
  return {
    ...list,
    packs: list.packs.map((pack) =>
      pack.room_id === roomId && pack.state_key === stateKey
        ? { ...pack, enabled }
        : pack,
    ),
    unavailable: enabled
      ? list.unavailable
      : list.unavailable.filter(
          (pack) => pack.room_id !== roomId || pack.state_key !== stateKey,
        ),
  }
}

/** What one shown account needs besides its rendered state. */
interface Entry {
  accountId: string
  reading: boolean
  /** Something changed while a read was out, so read once more after it. */
  again: boolean
  /** Writes that landed since the read that is out began. */
  landed: Array<{ pack: ImagePackRef; enabled: boolean }>
}

type Read = { ok: true; value: ImagePackList } | { ok: false; message: string }

export function createImagePacksStore(
  api: ApiClient,
  live: LiveConnection,
): ImagePacksStore {
  const state = signal<ReadonlyMap<string, AccountImagePacks>>(new Map())
  /** An account hidden and shown again gets a new entry, so late answers miss it. */
  const entries = new Map<string, Entry>()
  /** Every account's `saving`, which outlives the account being shown. */
  const pending = new Map<string, ReadonlyMap<string, boolean>>()
  /** Each account's last write, which the next one waits for. */
  const writing = new Map<string, Promise<unknown>>()
  /** Changes that concern every account, which a reconnect is. */
  const shared = signal(0)
  const changes = signal<ReadonlyMap<string, number>>(new Map())

  function noteChange(accountId: string): void {
    const next = new Map(changes.peek())
    next.set(accountId, (next.get(accountId) ?? 0) + 1)
    changes.value = next
  }

  function patch(
    accountId: string,
    change: (current: AccountImagePacks) => Partial<AccountImagePacks>,
  ): void {
    const current = state.peek().get(accountId)
    if (current === undefined) return
    const next = new Map(state.peek())
    next.set(accountId, { ...current, ...change(current) })
    state.value = next
  }

  async function request(accountId: string): Promise<Read> {
    try {
      const { data, error } = await api.GET(
        '/v1/accounts/{account_id}/image-packs',
        { params: { path: { account_id: accountId } } },
      )
      return data === undefined
        ? { ok: false, message: apiErrorMessage(error) }
        : { ok: true, value: data.data }
    } catch (cause) {
      return { ok: false, message: requestFailureMessage(cause) }
    }
  }

  /**
   * Whether a re-read waits for the writes to end, when there is one anyway.
   * Each write is announced, so a long run would otherwise read every time.
   */
  function awaitsWrites({ accountId }: Entry): boolean {
    return (
      pending.has(accountId) &&
      (state.peek().get(accountId)?.value ?? null) !== null
    )
  }

  async function read(entry: Entry): Promise<void> {
    if (entry.reading) entry.again = true
    if (entry.reading || awaitsWrites(entry)) return
    entry.reading = true
    do {
      entry.again = false
      entry.landed = []
      const result = await request(entry.accountId)
      if (entries.get(entry.accountId) !== entry) return
      if (result.ok) {
        const value = entry.landed.reduce(
          (list, { pack, enabled }) => withEnabled(list, pack, enabled),
          result.value,
        )
        patch(entry.accountId, ({ failures }) => ({
          value,
          error: null,
          failures: new Map(
            [...failures].filter(
              ([key, failure]) => isEnabled(value, key) !== failure.enabled,
            ),
          ),
        }))
      } else {
        patch(entry.accountId, () => ({ error: result.message }))
      }
    } while (entry.again && !awaitsWrites(entry))
    entry.reading = false
  }

  function refresh(accountId: string): void {
    const entry = entries.get(accountId)
    if (entry !== undefined) void read(entry)
  }

  function show(accountIds: readonly string[]): void {
    const wanted = new Set(accountIds)
    for (const accountId of entries.keys()) {
      if (!wanted.has(accountId)) entries.delete(accountId)
    }
    const added: Entry[] = []
    for (const accountId of wanted) {
      if (entries.has(accountId)) continue
      const entry = { accountId, reading: false, again: false, landed: [] }
      entries.set(accountId, entry)
      added.push(entry)
    }
    const current = state.peek()
    state.value = new Map(
      [...wanted].map((accountId) => [
        accountId,
        current.get(accountId) ?? {
          ...EMPTY_IMAGE_PACKS,
          saving: pending.get(accountId) ?? EMPTY_IMAGE_PACKS.saving,
        },
      ]),
    )
    for (const entry of added) void read(entry)
  }

  /** Write one pack. Returns why it failed, or `null`. */
  async function write(
    accountId: string,
    { roomId, stateKey }: ImagePackRef,
    enabled: boolean,
  ): Promise<string | null> {
    try {
      const { data, error, response } = await api.PUT(
        '/v1/accounts/{account_id}/image-packs/enabled',
        {
          params: { path: { account_id: accountId } },
          body: { room_id: roomId, state_key: stateKey, enabled },
        },
      )
      if (data !== undefined) return null
      // The homeserver has not refused, so it may still take effect.
      return response.status === 504
        ? `The homeserver has not confirmed this yet: ${apiErrorMessage(error)}`
        : `Could not change this pack: ${apiErrorMessage(error)}`
    } catch (cause) {
      return `Could not confirm this change: ${requestFailureMessage(cause)}`
    }
  }

  /** Write one pack once the account's earlier writes are answered. */
  function writeInTurn(
    accountId: string,
    pack: ImagePackRef,
    enabled: boolean,
  ): Promise<string | null> {
    // `write` never rejects, so one that fails does not stop the next.
    const turn = (writing.get(accountId) ?? Promise.resolve()).then(() =>
      write(accountId, pack, enabled),
    )
    writing.set(accountId, turn)
    return turn
  }

  /** Change what is pending for the account, here and where it is shown. */
  function setPending(
    accountId: string,
    change: (saving: Map<string, boolean>) => void,
  ): void {
    const saving = new Map(pending.get(accountId))
    change(saving)
    if (saving.size === 0) pending.delete(accountId)
    else pending.set(accountId, saving)
    patch(accountId, () => ({ saving }))
  }

  async function setEnabled(
    accountId: string,
    packs: readonly ImagePackRef[],
    enabled: boolean,
  ): Promise<boolean> {
    const keyOf = (pack: ImagePackRef) => packKey(pack.roomId, pack.stateKey)
    const wanted = packs.filter(
      (pack) => pending.get(accountId)?.has(keyOf(pack)) !== true,
    )
    if (wanted.length === 0) return true
    batch(() => {
      setPending(accountId, (saving) => {
        for (const pack of wanted) saving.set(keyOf(pack), enabled)
      })
      patch(accountId, ({ failures }) => {
        const others = new Map(failures)
        for (const pack of wanted) others.delete(keyOf(pack))
        return { failures: others }
      })
    })
    let landed = false
    let failed = false
    for (const [index, pack] of wanted.entries()) {
      const message = await writeInTurn(accountId, pack, enabled)
      batch(() => {
        if (message === null) {
          landed = true
          entries.get(accountId)?.landed.push({ pack, enabled })
          patch(accountId, ({ value }) => ({
            value: value && withEnabled(value, pack, enabled),
          }))
          setPending(accountId, (saving) => saving.delete(keyOf(pack)))
          return
        }
        failed = true
        patch(accountId, ({ failures }) => ({
          failures: new Map(failures).set(keyOf(pack), { enabled, message }),
        }))
        setPending(accountId, (saving) => {
          // Not those before it, which may be saving again since.
          for (const each of wanted.slice(index)) saving.delete(keyOf(each))
        })
      })
      if (failed) break
    }
    // The server announces these too, but that frame can be lost.
    if (landed) noteChange(accountId)
    // Read again either way: a write that failed may have landed all the same.
    refresh(accountId)
    return !failed
  }

  const unsubscribe = live.subscribe((frame) => {
    if (!changesImagePacks(frame)) return
    noteChange(frame.accountId)
    refresh(frame.accountId)
  })

  let handledReconnects = live.reconnects.peek()
  const disposeReconnects = effect(() => {
    const reconnects = live.reconnects.value
    if (reconnects === handledReconnects) return
    handledReconnects = reconnects
    shared.value = shared.peek() + 1
    for (const entry of entries.values()) void read(entry)
  })

  return {
    state,
    revision: (accountId) => shared.value + (changes.value.get(accountId) ?? 0),
    show,
    refresh,
    setEnabled,
    dispose() {
      unsubscribe()
      disposeReconnects()
    },
  }
}
