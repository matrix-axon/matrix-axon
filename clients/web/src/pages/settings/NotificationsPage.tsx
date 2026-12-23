import { useEffect, useState } from 'preact/hooks'
import type { ApiClient } from '../../api/client'
import {
  appBadgeAvailable,
  badgeNeedsNotificationPermission,
  notificationPermissionAvailable,
  requestAppBadgeNotificationPermission,
} from '../../app-badge'
import type { NotificationPermissionState } from '../../platform'
import {
  publishNotificationPermission,
  subscribeNotificationPermission,
} from '../../platform/notifications'
import { PUSH_DISCLOSURES, type PushDisclosure } from '../../push/registration'
import { useServices } from '../../services'
import { NotificationDefaultsPanel } from './NotificationDefaultsPanel'

/**
 * Settings → Notifications (ADR 0148 § 2): what alerts you and how. A browser
 * still shows the app icon badge under General's install panel until the badge
 * moves here (ADR 0148 § 7, step 3).
 */
export function NotificationsPage() {
  const { platform } = useServices()
  return (
    <>
      <MessageNotificationSettings />
      <NotificationDefaultsPanel />
      {!platform.browserCanAdoptApp && <AppIconSettings />}
    </>
  )
}

const PUSH_DISCLOSURE_LABELS: Record<PushDisclosure, string> = {
  activity: 'New activity',
  sender_and_room: 'Sender and room',
  preview: 'Preview',
}

function pushDisclosureNote(disclosure: PushDisclosure): string {
  if (disclosure === 'sender_and_room') {
    return 'A banner names the sender and the room, not the message.'
  }
  if (disclosure === 'preview') {
    return 'A banner includes a preview of the message.'
  }
  return 'A banner says "New activity" only.'
}

/**
 * What "Notify while Axon is on screen" does on this device. On screen means
 * visible and focused, so a window behind another app is not on screen.
 *
 * `push` is whether this device can be alerted in the background: it has a
 * remote push path, the server loaded its key, and registration has not
 * failed. Without it, a phone that turns this off is not alerted at all while
 * Axon is suspended, so the note says that rather than promise push.
 */
function visibleNote(
  notifyWhileVisible: boolean,
  remote: boolean,
  push: boolean,
): string {
  if (notifyWhileVisible) {
    return 'Messages in other rooms notify while you are using Axon.'
  }
  if (push) {
    return 'Notifications arrive only while Axon is in the background.'
  }
  if (remote) {
    return "Push isn't working on this device, so Axon can't notify you while it's in the background."
  }
  return 'Notifications appear only while you are in another window or tab, or Axon is minimized.'
}

/**
 * One status read per API client. `GET /v1/status` also computes backfill
 * progress, and opening Settings again must not start another of those.
 * A failure is cached as "not missing" so a hung call is not retried.
 */
const pushKeyMissingByApi = new WeakMap<ApiClient, Promise<boolean>>()

function loadPushKeyMissing(
  api: ApiClient,
  provider: 'apns' | 'fcm',
): Promise<boolean> {
  const existing = pushKeyMissingByApi.get(api)
  if (existing !== undefined) {
    return existing
  }
  const pending = api.GET('/v1/status').then(
    ({ data }) => {
      const push = data?.data.push
      const loaded = provider === 'apns' ? push?.apns : push?.fcm
      return loaded === false
    },
    () => false,
  )
  pushKeyMissingByApi.set(api, pending)
  return pending
}

export function MessageNotificationSettings() {
  const { api, platform, remotePushError, settings } = useServices()
  const enabled = settings.messageNotifications.value
  const remote = platform.remotePush
  const [permission, setPermission] =
    useState<NotificationPermissionState | null>(null)
  const [askFailed, setAskFailed] = useState(false)
  const [pushKeyMissing, setPushKeyMissing] = useState(false)

  useEffect(() => {
    if (remote === null) {
      return
    }
    let cancelled = false
    void loadPushKeyMissing(api, remote.provider).then((missing) => {
      if (!cancelled) {
        setPushKeyMissing(missing)
      }
    })
    return () => {
      cancelled = true
    }
  }, [api, remote])

  useEffect(() => {
    let cancelled = false
    const apply = (state: NotificationPermissionState) => {
      if (!cancelled) {
        setPermission(state)
      }
    }
    void platform.notificationPermission().then(
      (state) => {
        apply(state)
        publishNotificationPermission(state)
      },
      () => {
        // A failed check is not a denial. Leave the control so the click can
        // try the request itself.
        apply('default')
      },
    )
    const unsubscribe = subscribeNotificationPermission(apply)
    return () => {
      cancelled = true
      unsubscribe()
    }
  }, [platform])

  const onToggle = (event: Event) => {
    const next = (event.currentTarget as HTMLInputElement).checked
    settings.messageNotifications.value = next
    setAskFailed(false)
    if (
      !next ||
      permission === 'granted' ||
      permission === 'denied' ||
      permission === 'unsupported'
    ) {
      return
    }
    // The platform method starts the OS request before it awaits. This click
    // must not await anything first, or iOS and Android drop the sheet.
    const request = platform.requestNotificationPermission()
    void request.then(
      (state) => {
        setPermission(state)
        publishNotificationPermission(state)
        if (state === 'unsupported') {
          settings.messageNotifications.value = false
        }
      },
      () => {
        settings.messageNotifications.value = false
        setAskFailed(true)
      },
    )
  }

  return (
    <section class="panel">
      <h2>Notifications</h2>
      <p class="muted">
        Show new message notifications when you are not in the room.
      </p>
      <label class="setting-row">
        <input
          type="checkbox"
          checked={enabled}
          disabled={permission === 'unsupported'}
          onChange={onToggle}
        />
        Message notifications
      </label>
      {permission === 'unsupported' ? (
        <p class="muted">
          This browser can't show a message notification from the page.
        </p>
      ) : permission === 'denied' ? (
        <p class="muted">
          Notifications are blocked. Enable them for Axon in your system
          settings, then reopen Axon.
        </p>
      ) : askFailed ? (
        <p class="muted">Axon couldn't ask for permission. Try again.</p>
      ) : enabled && permission === 'granted' ? (
        <p class="muted">
          Notifications are allowed. Banners and sounds follow your system
          settings.
        </p>
      ) : (
        <p class="muted">
          Off until you turn it on. A permission used for the app-icon badge
          does not turn this on, and a desktop app does not ask on its own.
        </p>
      )}
      <label class="setting-row">
        <input
          type="checkbox"
          checked={settings.notifyWhileVisible.value}
          disabled={!enabled || permission === 'unsupported'}
          onChange={(event) =>
            (settings.notifyWhileVisible.value = event.currentTarget.checked)
          }
        />
        Notify while Axon is on screen
      </label>
      <p class="muted">
        {visibleNote(
          settings.notifyWhileVisible.value,
          remote !== null,
          remote !== null && !pushKeyMissing && remotePushError.value === null,
        )}
      </p>
      {remote !== null && (
        <div
          class="theme-picker"
          role="radiogroup"
          aria-label="Push notification detail"
        >
          {PUSH_DISCLOSURES.map((value) => (
            <label key={value}>
              <input
                type="radio"
                name="push-disclosure"
                value={value}
                checked={settings.pushDisclosure.value === value}
                onChange={() => (settings.pushDisclosure.value = value)}
              />
              {PUSH_DISCLOSURE_LABELS[value]}
            </label>
          ))}
        </div>
      )}
      {remote !== null && (
        <p class="muted">{pushDisclosureNote(settings.pushDisclosure.value)}</p>
      )}
      {pushKeyMissing && (
        <p class="muted">
          This server has not loaded the{' '}
          {remote?.provider === 'fcm' ? 'Android' : 'Apple'} push key. Axon
          still registers this device.
        </p>
      )}
      {remotePushError.value !== null && (
        <p class="muted">{remotePushError.value}</p>
      )}
    </section>
  )
}

function isBadgePermission(
  state: NotificationPermissionState,
): state is NotificationPermission {
  return state === 'granted' || state === 'denied' || state === 'default'
}

/**
 * The unread-count checkbox and the note that explains why it may paint
 * nothing. The browser keeps this under the install panel. A packaged shell
 * has nothing to install, so it renders the same fields in their own section.
 *
 * Which note appears is `platform.iconBadgeSupport`. The shell already knows
 * its target, so this does not sniff the user agent, and a fixture does not
 * have to omit `setIconBadge` to count as a browser.
 */
export function AppIconBadgeFields() {
  const { settings, platform: appPlatform } = useServices()
  const badgeAvailable = appBadgeAvailable()
  const support = appPlatform.iconBadgeSupport
  const needsNotificationPermission =
    support === 'web' &&
    badgeAvailable &&
    notificationPermissionAvailable() &&
    badgeNeedsNotificationPermission()
  const [notificationPermission, setNotificationPermission] =
    useState<NotificationPermission | null>(
      notificationPermissionAvailable() ? Notification.permission : null,
    )

  useEffect(() => {
    // Message notifications already read this for the whole page. The badge
    // notes use the answer only on the iOS shell and for Safari's permission
    // prompt, so every other Settings visit skips the extra round-trip.
    if (support !== 'permission' && !needsNotificationPermission) {
      return
    }
    let cancelled = false
    const apply = (state: NotificationPermissionState) => {
      if (!cancelled && isBadgePermission(state)) {
        setNotificationPermission(state)
      }
    }
    void appPlatform.notificationPermission().then(apply, () => {
      // A failed check is not a denial. Leave whatever the page already knew.
    })
    const unsubscribe = subscribeNotificationPermission(apply)
    return () => {
      cancelled = true
      unsubscribe()
    }
  }, [appPlatform, support, needsNotificationPermission])

  const requestBadgePermission = () => {
    // Must run synchronously inside this click handler, with no `await`
    // ahead of it — Safari only honors `Notification.requestPermission()`
    // from a real user gesture (ADR 0080).
    const request = requestAppBadgeNotificationPermission()
    if (request !== null) {
      void request.then((state) => {
        setNotificationPermission(state)
        publishNotificationPermission(state)
      })
    }
  }

  const requestShellBadgePermission = () => {
    // The platform method starts the OS request before it awaits. This click
    // must not await anything first, or iOS drops the sheet. Message
    // notifications stay whatever the user set them to.
    const request = appPlatform.requestNotificationPermission()
    void request.then(
      (state) => {
        if (isBadgePermission(state)) {
          setNotificationPermission(state)
          publishNotificationPermission(state)
        }
      },
      () => {
        // The button stays, so the click can be tried again.
      },
    )
  }

  return (
    <>
      <label class="setting-row">
        <input
          type="checkbox"
          checked={settings.appBadgeEnabled.value}
          onChange={(event) =>
            (settings.appBadgeEnabled.value = event.currentTarget.checked)
          }
        />
        Show unread count on the app icon
      </label>
      <p class="muted">
        Badges the app icon with the number of unread messages while installed
        and open in the background. On by default.
      </p>
      {support === 'none' && (
        <p class="muted">
          Not available on Android. The launcher does not show this count.
        </p>
      )}
      {support === 'launcher-dependent' && (
        <p class="muted">
          Shown when the desktop launcher supports a Unity unread count. Other
          desktops leave the icon unchanged.
        </p>
      )}
      {support === 'web' && !badgeAvailable && (
        <p class="muted">
          Not available in this browser right now — some browsers (Safari on
          iOS/iPadOS) only support this once Axon is added to your home screen
          and reopened from there. The setting is saved either way and takes
          effect as soon as it's supported.
        </p>
      )}
      {needsNotificationPermission && notificationPermission === 'default' && (
        <>
          <button type="button" onClick={requestBadgePermission}>
            Allow notifications to enable the badge
          </button>
          <p class="muted">
            Safari only displays this badge once notification permission is
            granted. This asks for that permission.
          </p>
        </>
      )}
      {needsNotificationPermission && notificationPermission === 'denied' && (
        <p class="muted">
          Notification permission was denied, so this badge won't appear. Enable
          notifications for Axon in your device's system settings, then reopen
          the app.
        </p>
      )}
      {/* The device registers for push only while message notifications are
          on, so only then can the server repaint the badge (ADR 0129). */}
      {appPlatform.remotePush?.provider === 'apns' &&
        settings.appBadgeEnabled.value &&
        !settings.messageNotifications.value && (
          <p class="muted">
            Message notifications are off, so this count does not update while
            Axon is suspended.
          </p>
        )}
      {support === 'permission' && notificationPermission === 'default' && (
        <>
          <button type="button" onClick={requestShellBadgePermission}>
            Allow notifications to enable the badge
          </button>
          <p class="muted">
            This asks for notification permission so the icon can show a number.
            It does not turn on message notifications.
          </p>
        </>
      )}
      {support === 'permission' && notificationPermission === 'denied' && (
        <p class="muted">
          Enable notifications for Axon in Settings, then reopen Axon.
        </p>
      )}
    </>
  )
}

/** The badge on its own, for a packaged build, which has nothing to install. */
export function AppIconSettings() {
  return (
    <section class="panel">
      <h2>App icon</h2>
      <AppIconBadgeFields />
    </section>
  )
}
