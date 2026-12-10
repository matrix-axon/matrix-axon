import { appUrl } from '../../app-base'
import { BuildDetails, UpdateCheckControl } from './AdvancedPage'

/** Where the settings on the page are stored (ADR 0148 § 2, "On every page"). */
export function SettingsStorageNote() {
  return (
    <p class="muted">
      Gestures sync through Axon. Other settings on this page are stored only in
      this client.
    </p>
  )
}

/**
 * The version line and the Licenses and Privacy policy links. ADR 0148 keeps
 * the links on every Settings page and moves the build details to Advanced.
 */
export function SettingsFooter() {
  return (
    <footer class="settings-version muted">
      <BuildDetails />
      <br />
      <a href={appUrl('/licenses')}>Open-source licenses</a>
      {' · '}
      <a href={appUrl('/privacy')}>Privacy policy</a>
      <br />
      <UpdateCheckControl />
    </footer>
  )
}
