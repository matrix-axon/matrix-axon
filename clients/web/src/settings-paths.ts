/**
 * The Settings pages and their paths (ADR 0148 § 1).
 *
 * Lives apart from the pages so `layout.ts`, which the room list imports,
 * can name them without importing any page.
 */
export const SETTINGS_PAGES = [
  'general',
  'accounts',
  'notifications',
  'emoji',
  'advanced',
] as const

export type SettingsPageId = (typeof SETTINGS_PAGES)[number]

export const SETTINGS_PATH = '/settings'

/** Where first run holds a user with no active account (ADR 0148 § 4). */
export const SETTINGS_ACCOUNTS_PATH = '/settings/accounts'

export function encryptionRecoverySettingsPath(
  accountId: string,
  mode: 'setup' | 'reset' = 'setup',
): string {
  const query = new URLSearchParams({
    [mode === 'setup' ? 'setupRecovery' : 'resetRecovery']: accountId,
  })
  return `${SETTINGS_ACCOUNTS_PATH}?${query}`
}

/** The Accounts page with the sign-in form open for a signed-out account. */
export function signInAgainPath(accountId: string): string {
  return `${SETTINGS_ACCOUNTS_PATH}?${new URLSearchParams({ signIn: accountId })}`
}

/** The path that predates ADR 0148 and now redirects (§ 5). */
export const LEGACY_ACCOUNTS_PATH = '/accounts'

export function settingsPagePath(page: SettingsPageId): string {
  return `${SETTINGS_PATH}/${page}`
}

/**
 * Which Settings page `path` names: one of them, `'index'` for `/settings`
 * itself, or `null` for a path that is not a Settings page at all.
 */
export function settingsPageOf(path: string): SettingsPageId | 'index' | null {
  if (path === SETTINGS_PATH) {
    return 'index'
  }
  return SETTINGS_PAGES.find((page) => path === settingsPagePath(page)) ?? null
}
