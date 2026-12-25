/**
 * Each account's notification settings (ADR 0145 § 1): the mode a room gets
 * when it has no setting of its own, by kind of room, whether all of the
 * account's notifications are off, and its keywords.
 *
 * The homeserver keeps four, because each kind is split again into encrypted
 * and unencrypted rooms. Settings offers one choice per kind and writes both
 * halves together; another client can leave them different, so a reader of
 * {@link defaultModeOf} must handle `null`.
 *
 * The store holds the accounts `show` names. It reads each when it is first
 * shown, again on that account's `notification_settings.changed` frame (a
 * change made in Element arrives that way too), and again after a reconnect,
 * because the bus drops frames while the socket is down.
 *
 * Requests are ordered per account by when they started, and only the newest
 * is applied: the same rule as `room-notification-mode.ts`. A write that a
 * read overtook is followed by one more read, because that read may have been
 * answered before the write reached the homeserver.
 */
import { effect, signal, type ReadonlySignal } from '@preact/signals'
import {
  apiErrorCode,
  apiErrorMessage,
  isMissingRoute,
  requestFailureMessage,
  type ApiClient,
} from '../api/client'
import { notificationSettingsChanged } from '../api/frames'
import type { components } from '../api/schema'
import type { LiveConnection } from './live-connection'

export type NotificationDefaultsDto =
  components['schemas']['NotificationDefaultsDto']
/** A server from before `all_disabled` or `keywords` leaves it out. */
export type AccountNotificationSettings = Omit<
  components['schemas']['NotificationSettingsDto'],
  'all_disabled' | 'keywords'
> & { all_disabled?: boolean; keywords?: string[] }
/** A default cannot be `mute`: no push rule stores it. */
export type DefaultNotificationMode =
  components['schemas']['DefaultNotificationModeDto']
/** `one_to_one` is any room with exactly two members, marked as a DM or not. */
export type NotificationRoomKind = keyof NotificationDefaultsDto

/**
 * One thing to change: a kind's default, the switch for everything, or
 * keywords. Keywords are removed by name, never by writing the list that is
 * left, which would drop one that another client had just added.
 */
export type NotificationDefaultsChoice =
  | { kind: NotificationRoomKind; mode: DefaultNotificationMode }
  | { allDisabled: boolean }
  | { addKeyword: string }
  /**
   * Spelled as the server lists them. An account is only asked to remove those
   * it lists, one request at a time, stopping at the first that fails, or
   * when the account is no longer shown.
   */
  | { removeKeywords: readonly string[] }

export interface NotificationDefaultsFailure {
  /** The very object given to `set`, so a caller can tell its own failure. */
  choice: NotificationDefaultsChoice
  message: string
}

export interface NotificationDefaultsState {
  /** The last answer for the account; kept across a failed re-read. */
  value: AccountNotificationSettings | null
  /** Why the last read failed, or `null`. */
  error: string | null
  /** The server predates the route (before v0.3.1). A reconnect reads again. */
  unsupported: boolean
  /** The choice a write is sending, or `null`. */
  saving: NotificationDefaultsChoice | null
  /**
   * The last write, if it failed. Cleared by the next write, or by a read that
   * finds what it asked for and so proves it landed after all. Any other read
   * leaves it: a frame may be the echo of the half of the write that landed.
   */
  failure: NotificationDefaultsFailure | null
}

export interface NotificationDefaultsStore {
  /** The shown accounts' states, by account id. */
  state: ReadonlySignal<ReadonlyMap<string, NotificationDefaultsState>>
  /** Keep exactly these accounts, reading any that were not shown already. */
  show(accountIds: readonly string[]): void
  /** Read one shown account again: the panel's Retry. */
  retry(accountId: string): void
  /**
   * Change one setting of a shown account. A kind's default is written for
   * encrypted and unencrypted rooms alike. Ignored while that account is
   * still saving, or when it lists none of the keywords to remove.
   */
  set(accountId: string, choice: NotificationDefaultsChoice): Promise<void>
  /** Stop listening for frames and reconnects. */
  dispose(): void
}

export const EMPTY_NOTIFICATION_DEFAULTS: NotificationDefaultsState = {
  value: null,
  error: null,
  unsupported: false,
  saving: null,
  failure: null,
}

/** One kind's default, or `null` when its encrypted and unencrypted halves differ. */
export function defaultModeOf(
  defaults: NotificationDefaultsDto,
  kind: NotificationRoomKind,
): DefaultNotificationMode | null {
  const { encrypted, unencrypted } = defaults[kind]
  return encrypted === unencrypted ? encrypted : null
}

/** Whether `settings` hold what `choice` asked for. */
export function shows(
  settings: AccountNotificationSettings,
  choice: NotificationDefaultsChoice,
): boolean {
  if ('kind' in choice) {
    return defaultModeOf(settings.defaults, choice.kind) === choice.mode
  }
  if ('allDisabled' in choice) {
    return settings.all_disabled === choice.allDisabled
  }
  const keywords = settings.keywords ?? []
  if ('removeKeywords' in choice) {
    return !choice.removeKeywords.some((keyword) => keywords.includes(keyword))
  }
  // Push rules ignore case, so the server adds nothing for another spelling.
  const added = choice.addKeyword.toLowerCase()
  return keywords.some((keyword) => keyword.toLowerCase() === added)
}

type WriteBody = components['schemas']['SetNotificationSettingsRequest']

/**
 * The requests that make `choice`, in order: one, except for keywords, which
 * the server removes one at a time. `value` is what the account last showed.
 */
function requestBodies(
  choice: NotificationDefaultsChoice,
  value: AccountNotificationSettings | null,
): WriteBody[] {
  if ('allDisabled' in choice) return [{ all_disabled: choice.allDisabled }]
  if ('addKeyword' in choice) return [{ add_keyword: choice.addKeyword }]
  if ('removeKeywords' in choice) {
    return choice.removeKeywords
      .filter((keyword) => value === null || value.keywords?.includes(keyword))
      .map((keyword) => ({ remove_keyword: keyword }))
  }
  const { kind, mode } = choice
  return [{ defaults: { [kind]: { encrypted: mode, unencrypted: mode } } }]
}

/**
 * The message for a failed write. A `409` means the write may have landed but
 * could not be read back, so it does not say that nothing changed.
 */
function writeFailureMessage(error: unknown): string {
  if (apiErrorCode(error) === 'push_rules_changed') {
    return 'Notification settings changed while saving. Check the current settings and try again.'
  }
  return `Could not change notification settings: ${apiErrorMessage(error)}`
}

type Result =
  | { ok: true; value: AccountNotificationSettings }
  | { ok: false; message: string; unsupported: boolean }

/** What one shown account needs besides its rendered state. */
interface Entry {
  accountId: string
  /** The newest request started for the account. */
  latest: number
}

export function createNotificationDefaultsStore(
  api: ApiClient,
  live: LiveConnection,
): NotificationDefaultsStore {
  const state = signal<ReadonlyMap<string, NotificationDefaultsState>>(
    new Map(),
  )
  /** An account hidden and shown again gets a new entry, so late answers miss it. */
  const entries = new Map<string, Entry>()
  let sequence = 0

  function begin(entry: Entry): number {
    sequence += 1
    entry.latest = sequence
    return sequence
  }

  function isShown(entry: Entry): boolean {
    return entries.get(entry.accountId) === entry
  }

  function patch(entry: Entry, change: Partial<NotificationDefaultsState>) {
    if (!isShown(entry)) return
    const current = state.peek()
    const next = new Map(current)
    next.set(entry.accountId, {
      ...(current.get(entry.accountId) ?? EMPTY_NOTIFICATION_DEFAULTS),
      ...change,
    })
    state.value = next
  }

  async function request(
    accountId: string,
    body: WriteBody | null,
  ): Promise<Result> {
    const params = { path: { account_id: accountId } }
    try {
      const { data, error, response } =
        body === null
          ? await api.GET('/v1/accounts/{account_id}/notification-settings', {
              params,
            })
          : await api.PUT('/v1/accounts/{account_id}/notification-settings', {
              params,
              body,
            })
      if (data !== undefined) return { ok: true, value: data.data }
      return {
        ok: false,
        message:
          body === null ? apiErrorMessage(error) : writeFailureMessage(error),
        unsupported: isMissingRoute(response.status, error),
      }
    } catch (cause) {
      return {
        ok: false,
        message: requestFailureMessage(cause),
        unsupported: false,
      }
    }
  }

  async function read(entry: Entry): Promise<void> {
    const ticket = begin(entry)
    const result = await request(entry.accountId, null)
    if (entry.latest !== ticket) return
    if (result.ok) {
      const failure = state.peek().get(entry.accountId)?.failure ?? null
      const landed = failure !== null && shows(result.value, failure.choice)
      patch(entry, {
        value: result.value,
        error: null,
        unsupported: false,
        ...(landed ? { failure: null } : {}),
      })
    } else if (result.unsupported) {
      patch(entry, { error: null, unsupported: true })
    } else {
      patch(entry, { error: result.message })
    }
  }

  function show(accountIds: readonly string[]): void {
    const wanted = new Set(accountIds)
    const added: Entry[] = []
    for (const accountId of entries.keys()) {
      if (!wanted.has(accountId)) entries.delete(accountId)
    }
    for (const accountId of wanted) {
      if (entries.has(accountId)) continue
      const entry: Entry = { accountId, latest: 0 }
      entries.set(accountId, entry)
      added.push(entry)
    }
    const current = state.peek()
    state.value = new Map(
      [...wanted].map((accountId) => [
        accountId,
        current.get(accountId) ?? EMPTY_NOTIFICATION_DEFAULTS,
      ]),
    )
    for (const entry of added) void read(entry)
  }

  async function set(
    accountId: string,
    choice: NotificationDefaultsChoice,
  ): Promise<void> {
    const entry = entries.get(accountId)
    const before = state.peek().get(accountId)
    if (entry === undefined || before?.saving) return
    const [first, ...rest] = requestBodies(choice, before?.value ?? null)
    if (first === undefined) return
    const ticket = begin(entry)
    patch(entry, { saving: choice, failure: null })
    let result = await request(accountId, first)
    for (const body of rest) {
      // Shown again, the account takes new choices, which a removal still
      // going on unseen could undo.
      if (!result.ok || !isShown(entry)) break
      patch(entry, { value: result.value })
      result = await request(accountId, body)
    }
    const latest = entry.latest === ticket
    if (result.ok) {
      // Shown even when a read overtook the write: that read may predate it,
      // and the control would go back to its old value until the next one.
      patch(entry, {
        saving: null,
        value: result.value,
        error: null,
        unsupported: false,
      })
      if (latest) return
    } else if (result.unsupported && latest) {
      patch(entry, { saving: null, error: null, unsupported: true })
      return
    } else {
      // A read that overtook the write may already have found it landed.
      // Otherwise the failure shows even though the read is newer: without it
      // the control would go back to its old value unexplained.
      const value = state.peek().get(accountId)?.value ?? null
      const landed = !latest && value !== null && shows(value, choice)
      patch(entry, {
        saving: null,
        ...(landed ? {} : { failure: { choice, message: result.message } }),
      })
    }
    // Either the write failed, and may have landed all the same (a `409`,
    // `502` or `504`), or a read overtook it and may predate it.
    if (isShown(entry)) void read(entry)
  }

  const unsubscribe = live.subscribe((frame) => {
    if (!notificationSettingsChanged(frame)) return
    const entry = entries.get(frame.accountId)
    if (entry !== undefined) void read(entry)
  })

  let handledReconnects = live.reconnects.peek()
  const disposeReconnects = effect(() => {
    const reconnects = live.reconnects.value
    if (reconnects === handledReconnects) return
    handledReconnects = reconnects
    for (const entry of entries.values()) void read(entry)
  })

  return {
    state,
    show,
    retry(accountId) {
      const entry = entries.get(accountId)
      if (entry !== undefined) void read(entry)
    },
    set,
    dispose() {
      unsubscribe()
      disposeReconnects()
    },
  }
}
