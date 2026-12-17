/**
 * A room's notification mode (ADR 0145 § 1): the room's own setting, which
 * is `default` when it has none, and the mode in force.
 *
 * Room Information shows one room at a time, so the store holds the mode of
 * the room `show` names and nothing else. It reads that mode when the room is
 * shown, again on every `notification_settings.changed` frame for the room's
 * account (a change made in Element arrives that way too), and again after a
 * reconnect, because the bus drops frames while the socket is down.
 *
 * `set` writes any room's mode, shown or not, so slash commands share the
 * write path with the panel. A write's answer is the mode as it stands after
 * the write, and it replaces the shown value when it is for the shown room.
 *
 * Reads and writes for one room are ordered by when they started: an answer
 * is applied only if nothing for the same room started after it. A frame
 * that arrives while a write is in flight therefore starts a read whose
 * answer wins over the write's, and the frame was sent because the rules
 * changed, so that read sees the write or something newer.
 */
import { effect, signal, type ReadonlySignal } from '@preact/signals'
import {
  apiErrorCode,
  apiErrorMessage,
  requestFailureMessage,
  type ApiClient,
} from '../api/client'
import { notificationSettingsChanged } from '../api/frames'
import type { components } from '../api/schema'
import type { LiveConnection } from './live-connection'

export type RoomNotificationModeDto =
  components['schemas']['RoomNotificationModeDto']
/** A room's own setting: a mode, or `default` to follow the account. */
export type RoomNotificationSetting = RoomNotificationModeDto['mode']
/** The mode in force. Never `default`. */
export type NotificationMode = RoomNotificationModeDto['effective_mode']

export interface RoomNotificationTarget {
  accountId: string
  roomId: string
}

export interface RoomNotificationModeState {
  /** The room the state is for, from {@link roomNotificationKey}, or `null`. */
  key: string | null
  /** The last answer for the room; kept across a failed re-read. */
  value: RoomNotificationModeDto | null
  /** Why the last read failed, or `null`. */
  error: string | null
  /**
   * The server predates the route (before v0.3.1), so no read or write can
   * succeed until it is upgraded. A reconnect, which is how an upgrade
   * shows, reads again.
   */
  unsupported: boolean
  /** The setting a write for this room is sending, or `null`. */
  saving: RoomNotificationSetting | null
  /** Why the last write for this room failed, or `null`. */
  saveError: string | null
}

export type RoomNotificationResult =
  | { ok: true; value: RoomNotificationModeDto }
  | { ok: false; message: string; unsupported?: true }

/** What the panel and the commands say on a server without the route. */
export const NOTIFICATION_MODE_UNSUPPORTED_MESSAGE =
  'This Axon server cannot change notification settings. Update the server to change them here.'

/**
 * Whether a failed request is the server's answer for a route it does not
 * have: Axon's `/v1` fallback, which is the only `404` that says "route not
 * found". A room or account that is not found answers differently.
 */
function isMissingRoute(status: number, error: unknown): boolean {
  return status === 404 && apiErrorMessage(error) === 'route not found'
}

export interface RoomNotificationModeStore {
  state: ReadonlySignal<RoomNotificationModeState>
  /** Read and keep the mode of `target`, or stop showing any room. */
  show(target: RoomNotificationTarget | null): void
  /** Read the shown room's mode again: the panel's Retry. */
  retry(): void
  /** Read any room's mode without showing it. */
  read(accountId: string, roomId: string): Promise<RoomNotificationResult>
  /** Write any room's setting; the shown room's state follows the answer. */
  set(
    accountId: string,
    roomId: string,
    setting: RoomNotificationSetting,
  ): Promise<RoomNotificationResult>
  /** Stop listening for frames and reconnects. */
  dispose(): void
}

export function roomNotificationKey(accountId: string, roomId: string): string {
  return `${accountId}/${roomId}`
}

export function emptyRoomNotificationMode(
  key: string | null,
): RoomNotificationModeState {
  return {
    key,
    value: null,
    error: null,
    unsupported: false,
    saving: null,
    saveError: null,
  }
}

/** The settings in the order the panel offers them. */
export const ROOM_NOTIFICATION_SETTINGS: readonly RoomNotificationSetting[] = [
  'default',
  'all',
  'mentions_and_keywords',
  'mute',
]

/** A short label for a mode, as the panel and the command errors name it. */
export function notificationModeLabel(mode: NotificationMode): string {
  switch (mode) {
    case 'all':
      return 'All messages'
    case 'mentions_and_keywords':
      return 'Mentions and keywords'
    case 'mute':
      return 'Mute'
  }
}

/**
 * The message for a failed write. A `409` means the write may have landed but
 * could not be read back, so the user is told to look again rather than that
 * nothing changed.
 */
function writeFailureMessage(error: unknown): string {
  if (apiErrorCode(error) === 'push_rules_changed') {
    return 'Notification settings changed while saving. Check the current mode and try again.'
  }
  return `Could not change notifications: ${apiErrorMessage(error)}`
}

export function createRoomNotificationModeStore(
  api: ApiClient,
  live: LiveConnection,
): RoomNotificationModeStore {
  const state = signal<RoomNotificationModeState>(
    emptyRoomNotificationMode(null),
  )
  let shown: RoomNotificationTarget | null = null
  /** The newest request started for each room key. */
  const latest = new Map<string, number>()
  /** The write that owns each room's saving marker. */
  const savingWrite = new Map<string, number>()
  /**
   * The setting a failed write asked for, per room, while its error shows.
   * A read that finds that setting proves the write landed after all.
   */
  const failedTarget = new Map<string, RoomNotificationSetting>()
  let sequence = 0

  function begin(key: string): number {
    sequence += 1
    latest.set(key, sequence)
    return sequence
  }

  function isLatest(key: string, ticket: number): boolean {
    return latest.get(key) === ticket
  }

  function shownKey(): string | null {
    return shown === null
      ? null
      : roomNotificationKey(shown.accountId, shown.roomId)
  }

  function patchShown(key: string, patch: Partial<RoomNotificationModeState>) {
    if (state.peek().key !== key) return
    state.value = { ...state.peek(), ...patch }
  }

  async function request(
    accountId: string,
    roomId: string,
    setting: RoomNotificationSetting | null,
  ): Promise<RoomNotificationResult> {
    const params = { path: { account_id: accountId, room_id: roomId } }
    try {
      const { data, error, response } =
        setting === null
          ? await api.GET(
              '/v1/accounts/{account_id}/rooms/{room_id}/notification-mode',
              { params },
            )
          : await api.PUT(
              '/v1/accounts/{account_id}/rooms/{room_id}/notification-mode',
              { params, body: { mode: setting } },
            )
      if (data === undefined) {
        if (isMissingRoute(response.status, error)) {
          return {
            ok: false,
            message: NOTIFICATION_MODE_UNSUPPORTED_MESSAGE,
            unsupported: true,
          }
        }
        return {
          ok: false,
          message:
            setting === null
              ? apiErrorMessage(error)
              : writeFailureMessage(error),
        }
      }
      return { ok: true, value: data.data }
    } catch (cause) {
      return { ok: false, message: requestFailureMessage(cause) }
    }
  }

  /**
   * `external` marks a read started by a change made elsewhere (a frame or a
   * reconnect): its answer is newer than any failed write, so it clears that
   * write's error. Otherwise the error clears only if the write landed.
   */
  async function readRoom(
    accountId: string,
    roomId: string,
    external: boolean,
  ): Promise<RoomNotificationResult> {
    const key = roomNotificationKey(accountId, roomId)
    const ticket = begin(key)
    const result = await request(accountId, roomId, null)
    if (isLatest(key, ticket)) {
      if (result.ok) {
        const settled = external || failedTarget.get(key) === result.value.mode
        if (settled) failedTarget.delete(key)
        patchShown(key, {
          value: result.value,
          error: null,
          unsupported: false,
          ...(settled ? { saveError: null } : {}),
        })
      } else if (result.unsupported === true) {
        patchShown(key, { error: null, unsupported: true })
      } else {
        patchShown(key, { error: result.message })
      }
    }
    return result
  }

  function read(
    accountId: string,
    roomId: string,
  ): Promise<RoomNotificationResult> {
    return readRoom(accountId, roomId, false)
  }

  function readShown(external = false): void {
    if (shown === null) return
    void readRoom(shown.accountId, shown.roomId, external)
  }

  function show(target: RoomNotificationTarget | null): void {
    const key =
      target === null
        ? null
        : roomNotificationKey(target.accountId, target.roomId)
    if (key === shownKey()) return
    shown = target
    state.value = emptyRoomNotificationMode(key)
    readShown()
  }

  async function set(
    accountId: string,
    roomId: string,
    setting: RoomNotificationSetting,
  ): Promise<RoomNotificationResult> {
    const key = roomNotificationKey(accountId, roomId)
    const ticket = begin(key)
    savingWrite.set(key, ticket)
    failedTarget.delete(key)
    patchShown(key, { saving: setting, saveError: null })
    const result = await request(accountId, roomId, setting)
    // The marker belongs to the newest write for the room. A read started
    // after this write does not take it over.
    if (savingWrite.get(key) === ticket) {
      savingWrite.delete(key)
      patchShown(key, { saving: null })
    }
    if (!result.ok) {
      // A request started after this write answers for the room now, so the
      // failure is not shown over it.
      if (!isLatest(key, ticket)) return result
      failedTarget.set(key, setting)
      patchShown(key, { saveError: result.message })
      // A failed write may still have landed (a `409`, `502` or `504`), so
      // the shown mode is read again rather than trusted.
      if (key === shownKey()) readShown()
      return result
    }
    if (isLatest(key, ticket)) {
      // A write that worked proves the route exists, even before the
      // reconnect that usually marks a server upgrade.
      patchShown(key, { value: result.value, error: null, unsupported: false })
    }
    return result
  }

  const unsubscribe = live.subscribe((frame) => {
    if (!notificationSettingsChanged(frame)) return
    if (shown === null || frame.accountId !== shown.accountId) return
    readShown(true)
  })

  let handledReconnects = live.reconnects.peek()
  const disposeReconnects = effect(() => {
    const reconnects = live.reconnects.value
    if (reconnects === handledReconnects) return
    handledReconnects = reconnects
    readShown(true)
  })

  return {
    state,
    show,
    retry: () => readShown(),
    read,
    set,
    dispose() {
      unsubscribe()
      disposeReconnects()
    },
  }
}
