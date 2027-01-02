import { useEffect, useRef, useState } from 'preact/hooks'
import { appUrl } from '../../app-base'
import { InfoPopover } from '../../components/InfoPopover'
import { MarkRoomsReadDialog } from '../../components/MarkRoomsReadDialog'
import { ReactionPicker } from '../../components/MessageEventRow'
import {
  installOutcome,
  installPromptAvailable,
  promptInstallApp,
} from '../../install-prompt'
import {
  matrixProtocolHandlerAvailable,
  registerMatrixProtocolHandler,
} from '../../matrix-protocol'
import { isInstalledDisplay } from '../../platform'
import { useServices } from '../../services'
import { currentPlatform, isApplePlatform } from '../../shortcuts'
import {
  assignMessageGestureAction,
  cloneMessageGesturePreferences,
  defaultMessageGestures,
  isSingleEmoji,
  MESSAGE_GESTURE_ACTIONS,
  type MessageGesture,
  type MessageGestureAction,
  type MessageGesturePreferences,
} from '../../stores/message-gestures'
import { markReadMessage } from '../../stores/mark-read'
import type { RoomDto } from '../../stores/room-list'
import type {
  LinkPreviewSetting,
  StateEventVisibility,
  Theme,
  TimeFormat,
} from '../../stores/settings'
import { AppIconBadgeFields } from './NotificationsPage'
import { SettingsStorageNote } from './shared'

const THEMES: { value: Theme; label: string }[] = [
  { value: 'system', label: 'System' },
  { value: 'light', label: 'Light' },
  { value: 'dark', label: 'Dark' },
]

const TIME_FORMATS: { value: TimeFormat; label: string }[] = [
  { value: '12h', label: '12-hour (3:05pm)' },
  { value: '24h', label: '24-hour (15:05)' },
]

const STATE_EVENTS: { value: StateEventVisibility; label: string }[] = [
  { value: 'hidden', label: 'Hidden' },
  { value: 'important', label: 'Membership and profile changes' },
  { value: 'all', label: 'All state events' },
]

const MESSAGE_GESTURES: {
  value: MessageGesture
  label: string
}[] = [
  { value: 'double_tap', label: 'Double tap' },
  { value: 'touch_and_hold', label: 'Touch and hold' },
  { value: 'swipe_left', label: 'Swipe left' },
]

const MESSAGE_GESTURE_ACTION_LABELS: Record<MessageGestureAction, string> = {
  reply: 'Reply',
  thread: 'Open thread',
  react: 'React',
  edit: 'Edit',
  delete: 'Delete',
}

/**
 * Composer link previews (ADR 0132 § 4). Per device. The shell offers Off,
 * this device, and this device or the homeserver on request. A browser cannot
 * read another site, so it shows "this device" as unavailable, and offers Off
 * and the homeserver, on request or automatically. A stored `device` behaves
 * as `off` there, and is shown as Off.
 */
export function LinkPreviewSettings() {
  const { settings, platform } = useServices()
  const device = platform.linkPreview !== undefined
  const stored = settings.linkPreviews.value
  const current: LinkPreviewSetting =
    !device && stored === 'device' ? 'off' : stored
  const options: {
    value: LinkPreviewSetting
    label: string
    detail: string
    unavailable?: boolean
  }[] = [
    {
      value: 'off',
      label: 'Off',
      detail: 'Links are sent without previews, and nothing is looked up.',
    },
    {
      value: 'device',
      label: 'On this device',
      detail: device
        ? 'When you add a link, this device reads the page to build its preview, before you send. The site sees your address.'
        : 'Unavailable in a browser, which cannot read other sites. The Axon app can.',
      unavailable: !device,
    },
    {
      value: 'device+homeserver',
      label: device
        ? 'On this device, or your homeserver when you ask'
        : 'Your homeserver, when you ask',
      detail:
        'A card can offer Try homeserver. Choosing it shows the link to your homeserver, even in an encrypted room.',
    },
    // Only a browser offers it, where the homeserver is the only source; the
    // shell keeps its device lookup first (ADR 0132 § 4, as amended). Each
    // has its own storage, so the shell lists it only if somehow stored.
    ...(device && stored !== 'homeserver-auto'
      ? []
      : [
          {
            value: 'homeserver-auto' as const,
            label: 'Your homeserver, automatically',
            detail:
              'Every link you add is sent to your homeserver as you write, before you send, even in an encrypted room, and even if you then remove it.',
          },
        ]),
  ]
  return (
    <section class="panel">
      <h2>Link previews</h2>
      <div
        class="settings-radio-list"
        role="radiogroup"
        aria-label="Link previews"
      >
        {options.map(({ value, label, detail, unavailable }) => (
          <div key={value}>
            <label class="setting-row">
              <input
                type="radio"
                name="link-previews"
                value={value}
                checked={current === value}
                disabled={unavailable}
                aria-describedby={`link-previews-${value}`}
                onChange={() => (settings.linkPreviews.value = value)}
              />
              {label}
            </label>
            <p id={`link-previews-${value}`} class="muted setting-detail">
              {detail}
            </p>
          </div>
        ))}
      </div>
      <p class="muted">
        A preview is sent with your message, so recipients see the preview you
        saw and do not look the link up themselves. With previews on, a link
        sent without one carries a marker asking other apps not to preview it.
        Where your homeserver is asked only when you tap Try homeserver, the
        marker is added only once you tap it or remove a card. This setting
        applies to this device only.
      </p>
      <label class="setting-row">
        <input
          type="checkbox"
          checked={settings.matrixLinkCards.value}
          onChange={(event) =>
            (settings.matrixLinkCards.value = event.currentTarget.checked)
          }
        />
        Show messages that Matrix links point to
      </label>
      <p class="muted setting-detail">
        A link to a Matrix message gets a card showing that message, when your
        account can read it. This device asks your homeserver for it, so anyone
        who posts such a link in a room you share can make this device ask. Off,
        the links stay as links. This device only.
      </p>
    </section>
  )
}

/**
 * Settings → General (ADR 0148 § 2): how Axon looks and behaves on this
 * device. The page Settings opens on in the two-pane layout.
 */
export function GeneralPage() {
  const { platform } = useServices()
  return (
    <>
      <ThemeSettings />
      <MessageSettings />
      <SendRecoverySettings />
      <LinkPreviewSettings />
      <RoomSettings />
      <MatrixLinkSettings />
      {platform.browserCanAdoptApp && <InstallAppSettings />}
      <SharingSettings />
      <SettingsStorageNote />
    </>
  )
}

function SendRecoverySettings() {
  const { outbox } = useServices()
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState(false)
  if (outbox === undefined) return null
  const available = outbox.available.value !== null

  return (
    <section class="panel">
      <h2>Unsent messages</h2>
      <label class="setting-row">
        <input
          type="checkbox"
          checked={outbox.enabled.value}
          disabled={!available || saving}
          onChange={(event) => {
            const enabled = event.currentTarget.checked
            setSaving(true)
            setError(false)
            void outbox
              .setEnabled(enabled)
              .catch(() => setError(true))
              .finally(() => setSaving(false))
          }}
        />
        Recover unsent messages on this device
      </label>
      <p class="muted">
        Saves unsent text, captions, and file names unencrypted on this device.
        You’ll need to pick interrupted files again. Signing out or turning this
        off erases saved sends.
      </p>
      {!available && (
        <p class="muted">Recovery requires a remembered sign-in.</p>
      )}
      {error && (
        <p class="error" role="alert">
          Could not update send recovery on this device.
        </p>
      )}
    </section>
  )
}

export function ThemeSettings() {
  const { settings } = useServices()
  return (
    <section class="panel">
      <h2>Theme</h2>
      <div class="theme-picker" role="radiogroup" aria-label="Theme">
        {THEMES.map(({ value, label }) => (
          <label key={value}>
            <input
              type="radio"
              name="theme"
              value={value}
              checked={settings.theme.value === value}
              onChange={() => (settings.theme.value = value)}
            />
            {label}
          </label>
        ))}
      </div>
    </section>
  )
}

/** Shown only when the server offers incoming shares. */
export function SharingSettings() {
  const { incomingShares } = useServices()
  if (incomingShares == null) {
    return null
  }
  return (
    <section class="panel">
      <h2>Sharing</h2>
      <a href={appUrl('/pending-shares')}>Pending shares</a>
    </section>
  )
}

export function MessageSettings() {
  const { settings } = useServices()
  return (
    <section class="panel">
      <h2>Messages</h2>
      <MessageGestureSettings />
      <h3 class="settings-group-label" id="settings-state-events">
        State events
      </h3>
      <div
        class="theme-picker"
        role="radiogroup"
        aria-labelledby="settings-state-events"
      >
        {STATE_EVENTS.map(({ value, label }) => (
          <label key={value}>
            <input
              type="radio"
              name="state-events"
              value={value}
              checked={settings.stateEvents.value === value}
              onChange={() => (settings.stateEvents.value = value)}
            />
            {label}
          </label>
        ))}
      </div>
      <p class="muted">
        Membership and profile changes are joins, leaves, invites, kicks and
        display-name changes. All state events adds topic, name, power-level and
        other room-configuration changes.
      </p>
      <label class="setting-row">
        <input
          type="checkbox"
          checked={settings.hideRedactedEvents.value}
          onChange={(event) =>
            (settings.hideRedactedEvents.value = event.currentTarget.checked)
          }
        />
        Hide deleted messages
      </label>
      <p class="muted">Remove redacted (deleted) placeholders from messages.</p>
      <h3 class="settings-group-label" id="settings-time-format">
        Timestamp format
      </h3>
      <div
        class="theme-picker"
        role="radiogroup"
        aria-labelledby="settings-time-format"
      >
        {TIME_FORMATS.map(({ value, label }) => (
          <label key={value}>
            <input
              type="radio"
              name="time-format"
              value={value}
              checked={settings.timeFormat.value === value}
              onChange={() => (settings.timeFormat.value = value)}
            />
            {label}
          </label>
        ))}
      </div>
    </section>
  )
}

export function RoomSettings() {
  const { settings, rooms, markRead } = useServices()
  const [asking, setAsking] = useState<readonly RoomDto[] | null>(null)
  const [busy, setBusy] = useState(false)
  const [message, setMessage] = useState<{
    text: string
    failed: boolean
  } | null>(null)

  const ask = async () => {
    setMessage(null)
    // A cached list would silently skip rooms joined since it was written, so
    // this waits for a confirmed one.
    await rooms.ensureLoaded()
    if (!rooms.confirmed.peek()) {
      setMessage({
        text: 'Could not load your rooms. Try again.',
        failed: true,
      })
      return
    }
    // Spaces too, which the room list leaves out: an unread space counts toward
    // the app icon badge, and has no row there to clear it from.
    const unread = rooms.listedRooms.peek().filter(markRead.isUnread)
    if (unread.length === 0) {
      setMessage({ text: 'You have no unread rooms.', failed: false })
      return
    }
    setAsking(unread)
  }
  const markAllRead = async (unread: readonly RoomDto[]) => {
    setAsking(null)
    setBusy(true)
    const outcome = await markRead.markRoomsRead(unread)
    setBusy(false)
    if (outcome !== null) setMessage(markReadMessage(outcome))
  }

  return (
    <section class="panel">
      <h2>Rooms</h2>
      <label class="setting-row">
        <input
          type="checkbox"
          checked={settings.previewRoom.value}
          onChange={(event) =>
            (settings.previewRoom.value = event.currentTarget.checked)
          }
        />
        Preview room
      </label>
      <p class="muted">Show the latest messages in the room list.</p>
      <label class="setting-row">
        <input
          type="checkbox"
          checked={settings.favoritesByActivity.value}
          onChange={(event) =>
            (settings.favoritesByActivity.value = event.currentTarget.checked)
          }
        />
        Sort favorites by recent activity
      </label>
      <p class="muted">
        When Favs is on in the room list, show the most recently active
        favorites first instead of using your custom order. You can&apos;t
        reorder favorites while this is on.
      </p>
      <label class="setting-row">
        <input
          type="checkbox"
          checked={settings.confirmMarkShownRead.value}
          onChange={(event) =>
            (settings.confirmMarkShownRead.value = event.currentTarget.checked)
          }
        />
        Ask before marking shown rooms as read
      </label>
      <p class="muted">
        Applies to the check-mark button above the room list. Marking rooms as
        read can&apos;t be undone. Mark all as read, below, always asks.
      </p>
      <label class="setting-row">
        <input
          type="checkbox"
          checked={settings.cacheRoomList.value}
          onChange={(event) =>
            (settings.cacheRoomList.value = event.currentTarget.checked)
          }
        />
        Keep the room list on this device
      </label>
      <p class="muted">
        Shows your rooms immediately rather than wait for the server, and keeps
        them visible when you're offline. Stores room names, topics, unread
        counts and the addresses of room and contact pictures unencrypted on
        this device. Turning this off erases any stored data.
      </p>
      <button
        type="button"
        aria-disabled={busy}
        onClick={() => {
          if (!busy) void ask()
        }}
      >
        {busy ? 'Marking…' : 'Mark all as read'}
      </button>
      {/* Always here: a status is only announced for a change to it. */}
      <div role="status">
        {message?.failed === false && <p class="muted">{message.text}</p>}
      </div>
      {message?.failed === true && (
        <p class="error" role="alert">
          {message.text}
        </p>
      )}
      {asking !== null && (
        <MarkRoomsReadDialog
          count={asking.length}
          onCancel={() => setAsking(null)}
          onConfirm={() => void markAllRead(asking)}
        />
      )}
    </section>
  )
}

/** Browser only: a packaged build is already the handler it registers. */
export function MatrixLinkSettings() {
  const { settings, platform } = useServices()
  const [protocolMessage, setProtocolMessage] = useState<string | null>(null)

  if (!platform.browserCanAdoptApp) {
    return null
  }

  const setMatrixProtocolHandler = (enabled: boolean) => {
    if (!enabled) {
      settings.matrixProtocolHandler.value = false
      setProtocolMessage(null)
      return
    }
    const result = registerMatrixProtocolHandler()
    if (result.ok) {
      settings.matrixProtocolHandler.value = true
      setProtocolMessage('Matrix link handling registered for this browser.')
    } else {
      settings.matrixProtocolHandler.value = false
      setProtocolMessage(result.message)
    }
  }

  return (
    <section class="panel">
      <h2>Matrix links</h2>
      <label class="setting-row">
        <input
          type="checkbox"
          checked={settings.matrixProtocolHandler.value}
          disabled={!matrixProtocolHandlerAvailable()}
          onChange={(event) =>
            setMatrixProtocolHandler(event.currentTarget.checked)
          }
        />
        Handle <code>matrix:</code> links
      </label>
      <p class="muted">
        Registers this web origin as a browser handler for <code>matrix:</code>{' '}
        links. Axon also handles <code>https://matrix.to/</code> links clicked
        inside the app.
      </p>
      {!matrixProtocolHandlerAvailable() && (
        <p class="muted">
          This browser does not support protocol-handler registration.
        </p>
      )}
      {protocolMessage !== null && <p class="muted">{protocolMessage}</p>}
    </section>
  )
}

function sameMessageGestures(
  left: MessageGesturePreferences,
  right: MessageGesturePreferences,
): boolean {
  return (
    left.reaction_emoji === right.reaction_emoji &&
    MESSAGE_GESTURES.every(
      ({ value }) => left.bindings[value] === right.bindings[value],
    )
  )
}

function duplicateMessageGestureAction(
  value: MessageGesturePreferences,
): boolean {
  const actions = Object.values(value.bindings).filter(
    (action): action is MessageGestureAction => action !== null,
  )
  return new Set(actions).size !== actions.length
}

function MessageGestureSettings() {
  const { messageGestures, settings } = useServices()
  const current = messageGestures.preferences.value
  const revision = messageGestures.revision.value
  const [draft, setDraft] = useState(defaultMessageGestures)
  const [pickerOpen, setPickerOpen] = useState(false)
  const [saveStatus, setSaveStatus] = useState<string | null>(null)
  const saveRequest = useRef(0)

  useEffect(() => {
    void messageGestures.hydrate()
  }, [messageGestures])

  useEffect(() => {
    if (current === null) {
      return
    }
    setDraft(cloneMessageGesturePreferences(current))
  }, [current, revision])

  const autosave = (
    next: MessageGesturePreferences,
    statusAfterSave = 'Gestures saved',
  ) => {
    const attempted = cloneMessageGesturePreferences(next)
    const request = ++saveRequest.current
    setDraft(attempted)
    setSaveStatus(null)
    void messageGestures.save(attempted).then((ok) => {
      if (ok && request === saveRequest.current) {
        const winner = messageGestures.preferences.peek()
        setSaveStatus(
          winner !== null && !sameMessageGestures(winner, attempted)
            ? 'Another device updated gestures'
            : statusAfterSave,
        )
      }
    })
  }

  const updateBinding = (
    gesture: MessageGesture,
    action: MessageGestureAction | null,
  ) => {
    const assignment = assignMessageGestureAction(draft, gesture, action)
    if (assignment.displaced === null) {
      autosave(assignment.value)
      return
    }
    const displacedLabel = MESSAGE_GESTURES.find(
      ({ value }) => value === assignment.displaced,
    )!.label
    const replacementLabel =
      assignment.replacement === null
        ? 'Off'
        : MESSAGE_GESTURE_ACTION_LABELS[assignment.replacement]
    autosave(
      assignment.value,
      `${displacedLabel} changed to ${replacementLabel}`,
    )
  }

  const updateEmoji = (emoji: string) => {
    autosave({ ...draft, reaction_emoji: emoji })
    setPickerOpen(false)
  }

  const invalid =
    duplicateMessageGestureAction(draft) || !isSingleEmoji(draft.reaction_emoji)
  const loading =
    current === null &&
    (messageGestures.status.value === 'idle' ||
      messageGestures.status.value === 'loading')

  return (
    <div class="message-gesture-settings">
      <div class="info-heading message-gesture-heading">
        <h3 class="settings-group-label">Gestures</h3>
        <InfoPopover label="About gestures" noteLabel="Gesture help">
          Gesture settings sync across clients. Swipe right returns from threads
          to messages or from messages to rooms. Tap or click a timestamp to
          copy a link to the message. Long tap (or double-click) a timestamp to
          copy the text of the message. Set Double tap to Off to restore native
          double-tap/double-click word selection.
        </InfoPopover>
      </div>
      <p class="muted message-gesture-swap-help">
        Choosing an action already used by another gesture swaps their
        assignments.
      </p>
      {loading ? (
        <p class="muted" role="status">
          Loading gestures…
        </p>
      ) : (
        <>
          <div class="message-gesture-bindings">
            {MESSAGE_GESTURES.map(({ value: gesture, label }) => (
              <label key={gesture}>
                {label}
                <select
                  value={draft.bindings[gesture] ?? ''}
                  onChange={(event) =>
                    updateBinding(
                      gesture,
                      event.currentTarget.value === ''
                        ? null
                        : (event.currentTarget.value as MessageGestureAction),
                    )
                  }
                >
                  <option value="">Off</option>
                  {MESSAGE_GESTURE_ACTIONS.map((action) => (
                    <option key={action} value={action}>
                      {MESSAGE_GESTURE_ACTION_LABELS[action]}
                    </option>
                  ))}
                </select>
              </label>
            ))}
            <div class="message-gesture-fixed">
              <span>Swipe right</span>
              <span>Go back</span>
            </div>
          </div>
          <div class="message-gesture-emoji">
            <span>Default reaction</span>
            <button
              type="button"
              class="message-gesture-emoji-button"
              aria-label={`Choose reaction emoji, currently ${draft.reaction_emoji}`}
              aria-expanded={pickerOpen}
              onClick={() => setPickerOpen((open) => !open)}
            >
              <span aria-hidden="true">{draft.reaction_emoji}</span>
            </button>
          </div>
          {pickerOpen && (
            <ReactionPicker
              ariaLabel="Choose gesture reaction"
              settings={settings}
              onClose={() => setPickerOpen(false)}
              onReact={updateEmoji}
            />
          )}
          {draft.bindings.touch_and_hold === null && (
            <p class="muted">
              Native text selection and link previews are available while touch
              and hold is Off. Timestamp hold-to-copy is also disabled.
            </p>
          )}
          {messageGestures.error.value !== null && (
            <div class="message-gesture-conflict error" role="alert">
              <span>Could not sync gestures.</span>
              <button
                type="button"
                class="ghost"
                disabled={messageGestures.saving.value}
                onClick={() => autosave(draft)}
              >
                Retry
              </button>
            </div>
          )}
          {invalid && (
            <p class="error" role="alert">
              Choose one emoji and assign each action at most once.
            </p>
          )}
          <div class="message-gesture-settings-actions">
            <button
              type="button"
              class="ghost"
              disabled={invalid}
              onClick={() =>
                autosave(defaultMessageGestures(), 'Defaults restored')
              }
            >
              Restore defaults
            </button>
          </div>
          {(messageGestures.saving.value || saveStatus !== null) && (
            <p role="status">
              {messageGestures.saving.value ? 'Saving gestures…' : saveStatus}
            </p>
          )}
        </>
      )}
    </div>
  )
}

export function InstallAppSettings() {
  const [installing, setInstalling] = useState(false)
  const platform = detectInstallPlatform()
  const copy = installCopy(platform)
  const installed = isInstalledDisplay()

  const install = async () => {
    setInstalling(true)
    try {
      await promptInstallApp()
    } finally {
      setInstalling(false)
    }
  }

  return (
    <section class="panel">
      <h2>{copy.heading}</h2>
      {installed ? (
        <p class="muted">{copy.installed}</p>
      ) : installPromptAvailable.value ? (
        <>
          <button type="button" onClick={() => void install()}>
            {installing ? 'Opening…' : copy.button}
          </button>
          <InstallOutcomeMessage />
        </>
      ) : installOutcome.value !== 'idle' ? (
        <InstallOutcomeMessage />
      ) : platform === 'ios' ? (
        <ol class="install-steps">
          <li>Tap the Share button in Safari.</li>
          <li>Choose Add to Home Screen.</li>
          <li>Tap Add.</li>
        </ol>
      ) : platform === 'android' ? (
        <p class="muted">
          Open your browser menu and choose Add to home screen. Chrome will also
          show an install button here when it makes the prompt available.
        </p>
      ) : (
        <p class="muted">{copy.unavailable}</p>
      )}
      <AppIconBadgeFields />
    </section>
  )
}

function InstallOutcomeMessage() {
  switch (installOutcome.value) {
    case 'accepted':
      return <p class="muted">Install request accepted.</p>
    case 'dismissed':
      return <p class="muted">Install request dismissed.</p>
    case 'error':
      return <p class="muted">Install prompt could not be opened.</p>
    default:
      return null
  }
}

type InstallPlatform =
  'android' | 'ios' | 'linux' | 'macos' | 'windows' | 'other'

interface InstallCopy {
  heading: string
  button: string
  installed: string
  unavailable: string
}

function detectInstallPlatform(): InstallPlatform {
  const platform = currentPlatform().toLowerCase()
  const userAgent = navigator.userAgent.toLowerCase()
  const touchPoints = navigator.maxTouchPoints ?? 0
  if (/android/.test(userAgent)) {
    return 'android'
  }
  if (/\b(iphone|ipad|ipod)\b/.test(userAgent)) {
    return 'ios'
  }
  if (/win/.test(platform) || /windows/.test(userAgent)) {
    return 'windows'
  }
  if (isApplePlatform(platform, touchPoints)) {
    return 'macos'
  }
  if (/linux|x11/.test(platform) || /linux|x11/.test(userAgent)) {
    return 'linux'
  }
  return 'other'
}

function installCopy(platform: InstallPlatform): InstallCopy {
  switch (platform) {
    case 'android':
    case 'ios':
      return {
        heading: 'Home screen',
        button: 'Add to home screen',
        installed: 'Axon is already running from your home screen.',
        unavailable:
          'Home-screen install is available from supported mobile browsers.',
      }
    case 'windows':
      return {
        heading: 'Desktop app',
        button: 'Add to Start Menu',
        installed: 'Axon is already available from your Start menu.',
        unavailable:
          'Desktop app install is available from supported browsers.',
      }
    case 'macos':
      return {
        heading: 'Desktop app',
        button: 'Add to Applications',
        installed: 'Axon is already available from Applications.',
        unavailable:
          'Desktop app install is available from supported browsers.',
      }
    case 'linux':
      return {
        heading: 'Desktop app',
        button: 'Install desktop app',
        installed: 'Axon is already available from your app launcher.',
        unavailable:
          'Desktop app install is available from supported browsers.',
      }
    default:
      return {
        heading: 'Install app',
        button: 'Install Axon',
        installed: 'Axon is already installed as an app.',
        unavailable: 'App install is available from supported browsers.',
      }
  }
}
