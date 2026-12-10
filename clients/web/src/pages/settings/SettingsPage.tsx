import { useLocation } from 'preact-iso'
import { useRef } from 'preact/hooks'
import { appUrl } from '../../app-base'
import {
  roomListBackPresentation,
  useMobileSwipeBack,
} from '../../components/use-mobile-swipe-back'
import { useServices } from '../../services'
import { ServerSettings, SessionSettings } from './AccountsPage'
import { DebugSettings } from './AdvancedPage'
import {
  InstallAppSettings,
  LinkPreviewSettings,
  MatrixLinkSettings,
  MessageSettings,
  RoomSettings,
  SharingSettings,
  ThemeSettings,
} from './GeneralPage'
import { LinkedSignIns } from './LinkedSignIns'
import {
  AppIconSettings,
  MessageNotificationSettings,
} from './NotificationsPage'
import { SettingsFooter, SettingsStorageNote } from './shared'

/** Theme + (schema-versioned) local settings (ADR 0046, M-W3). */
export function SettingsPage() {
  const location = useLocation()
  const settingsPane = useRef<HTMLDivElement>(null)
  const mobileSwipeBack = useMobileSwipeBack<HTMLDivElement>({
    getPresentation: (surface) =>
      roomListBackPresentation(surface, settingsPane.current),
    onBack: () => location.route('/'),
  })

  return (
    <div class="settings-back-surface mobile-back-surface" {...mobileSwipeBack}>
      <div ref={settingsPane} class="settings-back-pane">
        <SettingsPageContents />
      </div>
    </div>
  )
}

/**
 * Every panel, in the order Settings has always shown them. Each panel lives
 * in the module for the page ADR 0148 gives it (General, Accounts,
 * Notifications, Advanced); this one page still renders them all until the
 * four routes exist (ADR 0148 § 7, step 2).
 */
function SettingsPageContents() {
  const { platform } = useServices()

  return (
    <div class="page">
      <h1>Settings</h1>
      <ThemeSettings />
      <SharingSettings />
      <MessageSettings />
      <LinkPreviewSettings />
      <RoomSettings />
      <MessageNotificationSettings />
      {platform.browserCanAdoptApp ? (
        <InstallAppSettings />
      ) : (
        <AppIconSettings />
      )}
      <MatrixLinkSettings />
      <section class="panel">
        <h2>Accounts</h2>
        <p>
          Add Matrix accounts, choose the active account, and manage recovery,
          verification, logout, and deletion on the dedicated accounts page.
        </p>
        <a href={appUrl('/accounts')} class="button-link">
          Manage accounts
        </a>
      </section>
      <ServerSettings />
      <LinkedSignIns />
      <DebugSettings />
      <SessionSettings />
      <SettingsStorageNote />
      <SettingsFooter />
    </div>
  )
}
