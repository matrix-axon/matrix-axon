import { useLocation } from 'preact-iso'
import { useEffect, useLayoutEffect, useRef } from 'preact/hooks'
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
import { EmojiPage } from './EmojiPage'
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
  emoji: EmojiPage,
  advanced: AdvancedPage,
}

/**
 * Settings, at `/settings` and each of its pages (ADR 0148).
 *
 * - Two-pane layout: a tab row across the top of the pane. `/settings` shows
 *   General without rewriting the URL, so widening a window on the phone menu
 *   does not add a history entry.
 * - Single-pane layout: `/settings` is a menu of the pages, and each page
 *   has a link back to it. A page is stacked over the menu: each is one screen
 *   tall and scrolls itself, the way `main` does over the room list, so a back
 *   swipe moves a screen-sized pane and reveals the menu it lands on. Sliding
 *   the whole page instead, as tall as its content, was visibly slower on a
 *   phone than the room swipe.
 * - First run: the Accounts page alone, with no way to the other pages, which
 *   would only send the user back (§ 4).
 */
export function SettingsPage() {
  const location = useLocation()
  const { accounts } = useServices()
  const singlePane = useMediaQuery(SINGLE_PANE_QUERY)
  const settingsPane = useRef<HTMLDivElement>(null)
  const settingsMenu = useRef<HTMLDivElement>(null)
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
  const stacked = singlePane && !onMenu && !firstRun

  // On a phone a page scrolls itself in this one reused pane, so without this
  // a page reached straight from another would open at that page's offset.
  // Reset rather than remount the pane: a remount would also replace the tab
  // row, dropping the focus of a keyboard user who just chose a tab.
  useLayoutEffect(() => {
    if (settingsPane.current !== null) {
      settingsPane.current.scrollTop = 0
    }
  }, [page])

  const mobileSwipeBack = useMobileSwipeBack<HTMLDivElement>({
    getPresentation: (surface) => {
      if (firstRun) {
        // Nowhere to go back to: `/` returns here.
        return null
      }
      if (onMenu) {
        return roomListBackPresentation(surface, settingsPane.current)
      }
      const foreground = settingsPane.current
      const destination = settingsMenu.current
      if (foreground === null) {
        return null
      }
      return destination === null ? { foreground } : { foreground, destination }
    },
    onBack: () => location.route(onMenu ? '/' : SETTINGS_PATH),
  })

  return (
    <div
      class={`settings-back-surface mobile-back-surface${stacked ? ' settings-stacked' : ''}`}
      {...mobileSwipeBack}
    >
      {stacked && (
        // Behind the page, and `hidden` until a back swipe reveals it: the
        // swipe's destination class overrides `hidden` in the stylesheet, and
        // the hook makes it inert while it shows.
        <div ref={settingsMenu} class="settings-back-menu" hidden>
          <div class="page settings-page">
            <SettingsMenuScreen />
          </div>
        </div>
      )}
      <div ref={settingsPane} class="settings-back-pane">
        <div class="page settings-page">
          {page === null ? (
            <SettingsMenuScreen />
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

function SettingsMenuScreen() {
  return (
    <>
      <h1>Settings</h1>
      <SettingsMenu />
      <SettingsFooter />
    </>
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
