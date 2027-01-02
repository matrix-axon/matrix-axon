import { useId, useLayoutEffect, useRef } from 'preact/hooks'
import { appUrl } from '../../app-base'
import { useServices } from '../../services'
import {
  SETTINGS_PAGES,
  SETTINGS_PATH,
  settingsPagePath,
  type SettingsPageId,
} from '../../settings-paths'

export const SETTINGS_PAGE_TITLES: Record<SettingsPageId, string> = {
  general: 'General',
  accounts: 'Accounts',
  notifications: 'Notifications',
  emoji: 'Emoji & stickers',
  advanced: 'Advanced',
}

/**
 * The one-line summary of each page on the phone menu (ADR 0148 § 3), saying
 * only what the page holds today. Two of § 3's summaries wait for step 3 of
 * § 7: a browser shows the app icon badge in General's Install app panel until
 * it moves to Notifications, and the version is in the footer on every page
 * until About moves it to Advanced.
 */
function settingsPageSummary(
  page: SettingsPageId,
  browserCanAdoptApp: boolean,
): string {
  switch (page) {
    case 'general':
      return 'Theme, messages, rooms'
    case 'accounts':
      return 'Matrix accounts, sign-in, server'
    case 'notifications':
      return browserCanAdoptApp
        ? 'Message alerts, account defaults'
        : 'Message alerts, account defaults, app icon badge'
    case 'emoji':
      return 'Custom emoji and sticker packs'
    case 'advanced':
      return 'Encryption warnings, server status, debugging'
  }
}

/**
 * The pages to offer. Emoji & stickers needs a server that can manage packs
 * (ADR 0156 § 5), so it is left out until the server says it does.
 */
function useSettingsPages(): readonly SettingsPageId[] {
  const { capabilities } = useServices()
  const packs = capabilities.imagePackManagement.value === true
  return SETTINGS_PAGES.filter((page) => page !== 'emoji' || packs)
}

/**
 * The row of page links across the top of the settings pane, in the
 * two-pane layout. It scrolls sideways when the pane is too narrow for all
 * the labels (ADR 0148 § 3), starting with the current page's in view.
 */
export function SettingsTabs({ current }: { current: SettingsPageId }) {
  const pages = useSettingsPages()
  const row = useRef<HTMLElement>(null)
  useLayoutEffect(() => {
    const nav = row.current
    const tab = nav?.querySelector<HTMLElement>('[aria-current="page"]')
    if (nav === null || tab == null) return
    // Not `scrollIntoView`, which would also scroll the page to the row.
    const { left, right } = nav.getBoundingClientRect()
    const box = tab.getBoundingClientRect()
    if (box.right > right) nav.scrollLeft += box.right - right
    else if (box.left < left) nav.scrollLeft -= left - box.left
  }, [current, pages.length])
  return (
    <nav ref={row} class="settings-tabs" aria-label="Settings">
      {pages.map((page) => (
        <a
          key={page}
          href={appUrl(settingsPagePath(page))}
          aria-current={page === current ? 'page' : undefined}
        >
          {SETTINGS_PAGE_TITLES[page]}
        </a>
      ))}
    </nav>
  )
}

/** `/settings` in the single-pane layout: a menu of the pages. */
export function SettingsMenu() {
  const pages = useSettingsPages()
  return (
    <nav aria-label="Settings">
      <ul class="settings-menu">
        {pages.map((page) => (
          <SettingsMenuEntry key={page} page={page} />
        ))}
      </ul>
    </nav>
  )
}

function SettingsMenuEntry({ page }: { page: SettingsPageId }) {
  const id = useId()
  const { platform } = useServices()
  return (
    <li>
      <a
        href={appUrl(settingsPagePath(page))}
        aria-labelledby={`${id}-name`}
        aria-describedby={`${id}-summary`}
      >
        <SettingsPageIcon page={page} />
        <span class="settings-menu-text">
          <span id={`${id}-name`} class="settings-menu-name">
            {SETTINGS_PAGE_TITLES[page]}
          </span>
          <span id={`${id}-summary`} class="settings-menu-summary muted">
            {settingsPageSummary(page, platform.browserCanAdoptApp)}
          </span>
        </span>
        <span class="settings-menu-chevron" aria-hidden="true">
          ›
        </span>
      </a>
    </li>
  )
}

/** A page's way back to the menu, in the single-pane layout. */
export function SettingsBackLink() {
  return (
    <a href={appUrl(SETTINGS_PATH)} class="settings-back-link">
      <span aria-hidden="true">←</span> Settings
    </a>
  )
}

function SettingsPageIcon({ page }: { page: SettingsPageId }) {
  return (
    <svg
      class="settings-menu-icon"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="1.8"
      stroke-linecap="round"
      stroke-linejoin="round"
      aria-hidden="true"
    >
      {SETTINGS_PAGE_ICON_PATHS[page].map((d) => (
        <path key={d} d={d} />
      ))}
    </svg>
  )
}

const SETTINGS_PAGE_ICON_PATHS: Record<SettingsPageId, string[]> = {
  // Three sliders.
  general: ['M4 6h16M4 12h16M4 18h16', 'M15 4v4M9 10v4M17 16v4'],
  // A person.
  accounts: [
    'M12 12a4 4 0 1 0 0-8 4 4 0 0 0 0 8Z',
    'M4 20c0-3.3 3.6-6 8-6s8 2.7 8 6',
  ],
  // A bell.
  notifications: [
    'M6 16v-5a6 6 0 1 1 12 0v5l2 2H4l2-2Z',
    'M10 20a2 2 0 0 0 4 0',
  ],
  // A smiling face.
  emoji: [
    'M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18Z',
    'M8 14c1 1.3 2.3 2 4 2s3-.7 4-2',
    'M9 9.5v.01M15 9.5v.01',
  ],
  // Code brackets.
  advanced: ['M8 7l-5 5 5 5', 'M16 7l5 5-5 5', 'M14 4l-4 16'],
}
