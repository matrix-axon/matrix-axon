import { useLocation } from 'preact-iso'
import { useEffect, useRef } from 'preact/hooks'
import {
  roomListBackPresentation,
  useMobileSwipeBack,
} from '../../components/use-mobile-swipe-back'
import { SINGLE_PANE_QUERY, useMediaQuery } from '../../layout'
import { useServices } from '../../services'
import {
  LEGACY_ACCOUNTS_PATH,
  SETTINGS_ACCOUNTS_PATH,
  SETTINGS_PATH,
  settingsPageOf,
  type SettingsPageId,
} from '../../settings-paths'
import { awaitingFirstAccount } from '../../stores/accounts'
import { AccountsPage } from './AccountsPage'
import { AdvancedPage } from './AdvancedPage'
import { GeneralPage } from './GeneralPage'
import { NotificationsPage } from './NotificationsPage'
import {
  SETTINGS_PAGE_TITLES,
  SettingsBackLink,
  SettingsMenu,
  SettingsTabs,
} from './SettingsNav'
import { SettingsFooter } from './shared'

const PAGES: Record<SettingsPageId, () => preact.JSX.Element> = {
  general: GeneralPage,
  accounts: AccountsPage,
  notifications: NotificationsPage,
  advanced: AdvancedPage,
}

/**
 * Settings, at `/settings` and each of its four pages (ADR 0148).
 *
 * - Two-pane layout: a tab row across the top of the pane. `/settings` shows
 *   General without rewriting the URL, so widening a window on the phone menu
 *   does not add a history entry.
 * - Single-pane layout: `/settings` is a menu of the four pages, and each page
 *   has a link back to it.
 * - First run: the Accounts page alone, with no way to the other pages, which
 *   would only send the user back (§ 4).
 */
export function SettingsPage() {
  const location = useLocation()
  const { accounts } = useServices()
  const singlePane = useMediaQuery(SINGLE_PANE_QUERY)
  const settingsPane = useRef<HTMLDivElement>(null)
  const requested = settingsPageOf(location.path)
  const firstRun =
    awaitingFirstAccount(accounts) && location.path === SETTINGS_ACCOUNTS_PATH
  const page: SettingsPageId | null =
    requested === null || requested === 'index'
      ? singlePane
        ? null
        : 'general'
      : requested
  const onMenu = page === null

  const mobileSwipeBack = useMobileSwipeBack<HTMLDivElement>({
    getPresentation: (surface) => {
      if (firstRun) {
        // Nowhere to go back to: `/` returns here.
        return null
      }
      if (onMenu) {
        return roomListBackPresentation(surface, settingsPane.current)
      }
      // The menu is not mounted behind a page, so the page slides alone.
      return settingsPane.current === null
        ? null
        : { foreground: settingsPane.current }
    },
    onBack: () => location.route(onMenu ? '/' : SETTINGS_PATH),
  })

  return (
    <div class="settings-back-surface mobile-back-surface" {...mobileSwipeBack}>
      <div ref={settingsPane} class="settings-back-pane">
        <div class="page settings-page">
          {page === null ? (
            <>
              <h1>Settings</h1>
              <SettingsMenu />
              <SettingsFooter />
            </>
          ) : (
            <SettingsPageFrame
              page={page}
              firstRun={firstRun}
              singlePane={singlePane}
            />
          )}
        </div>
      </div>
    </div>
  )
}

function SettingsPageFrame({
  page,
  firstRun,
  singlePane,
}: {
  page: SettingsPageId
  firstRun: boolean
  singlePane: boolean
}) {
  const Page = PAGES[page]
  if (firstRun) {
    // No footer either: Licenses and Privacy policy are pages first run would
    // send straight back here.
    return (
      <>
        <h1>{SETTINGS_PAGE_TITLES.accounts}</h1>
        <Page />
      </>
    )
  }
  return (
    <>
      {singlePane ? (
        <>
          <SettingsBackLink />
          <h1>{SETTINGS_PAGE_TITLES[page]}</h1>
        </>
      ) : (
        <>
          <h1>Settings</h1>
          <SettingsTabs current={page} />
        </>
      )}
      <Page />
      <SettingsFooter />
    </>
  )
}

/**
 * `/accounts`, the path before ADR 0148: replaced by Settings → Accounts with
 * the same query string, so `?recover=<account_id>` links still open the
 * recovery form (§ 5). Kept indefinitely: the path is in bookmarks, installed
 * apps' start URLs and the docs.
 */
export function LegacyAccountsRedirect() {
  const location = useLocation()
  useEffect(() => {
    if (location.path !== LEGACY_ACCOUNTS_PATH) {
      return
    }
    const query = location.url.indexOf('?')
    location.route(
      `${SETTINGS_ACCOUNTS_PATH}${query === -1 ? '' : location.url.slice(query)}`,
      true,
    )
  }, [location])
  return null
}
