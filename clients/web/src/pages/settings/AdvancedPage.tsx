import { useState } from 'preact/hooks'
import { BUILD_INFO } from '../../build-info'
import { CopyableText } from '../../components/CopyableText'
import { browserReloadEnvironment, reloadNow } from '../../reload'
import { useServices } from '../../services'
import { formatTelemetry } from '../../stores/telemetry'
import { ServerStatus } from './ServerStatus'

/**
 * Settings → Advanced (ADR 0148 § 2): diagnostics, server status and version
 * details.
 */
export function AdvancedPage() {
  return (
    <>
      <ServerStatus />
      <DebugSettings />
    </>
  )
}

/**
 * The web client's version and build time, and this install's ID: what a bug
 * report starts with.
 */
export function BuildDetails() {
  const { deviceState } = useServices()
  return (
    <>
      Web client{' '}
      <CopyableText text={BUILD_INFO.displayVersion} label="web client version">
        <code>{BUILD_INFO.displayVersion}</code>
      </CopyableText>{' '}
      · built{' '}
      <time dateTime={BUILD_INFO.builtAt}>{BUILD_INFO.builtAtLabel}</time>
      <br />
      {/* The id this install's device-state requests carry
          (`/v1/devices/{id}/state/…`, ADR 0048). Not the Matrix device id the
          Accounts page shows: it is minted per install, so it is what ties a
          server or proxy log line back to one phone, tablet or browser. On a
          line of its own, because 36 characters inline in the sentence above
          split mid-id at phone widths (review of #1051). */}
      Install ID{' '}
      <CopyableText text={deviceState.deviceId} label="install ID">
        <code>{deviceState.deviceId}</code>
      </CopyableText>
    </>
  )
}

/**
 * Manual "is there a new build?" (ADR 0087). The automatic path is silent by
 * design, which leaves nowhere to confirm that a client *is* current — the
 * question a bug report starts with. This is that place, and it doubles as the
 * escape hatch when the user wants the update now rather than on next idle.
 */
export function UpdateCheckControl() {
  const { updates, platform } = useServices()
  // A packaged build's bundle is its binary, so there is nothing to check
  // against: this control could only ever answer "This is the latest version",
  // which is a currency claim it has no way to establish. The footer above
  // already prints the build id, which is what a bug report actually needs.
  // Say how updates arrive instead, and say nothing that is not true.
  if (!platform.updatesFromOrigin) {
    return <span>Updates arrive by installing a new build.</span>
  }
  const status = updates.status.value
  const message =
    status === 'checking'
      ? 'Checking…'
      : status === 'available'
        ? 'A new version is available.'
        : status === 'current'
          ? 'This is the latest version.'
          : status === 'error'
            ? "Couldn't reach the server."
            : null

  return (
    <>
      <button
        type="button"
        class="ghost settings-update-check"
        disabled={status === 'checking'}
        onClick={() => void updates.check()}
      >
        Check for updates
      </button>
      {message !== null && <span> {message}</span>}
      {status === 'available' && (
        <>
          {' '}
          <button
            type="button"
            onClick={() => reloadNow(browserReloadEnvironment())}
          >
            Reload
          </button>
        </>
      )}
    </>
  )
}

/**
 * Keeping the performance summaries, and getting them off the device.
 *
 * The overlay only helps when someone is watching: the slow load this
 * instrumentation was built for has never happened while a screen recording
 * was running. Persisting the summaries removes that requirement, and Copy is
 * how they leave a phone that has no console and no usable file download in
 * standalone mode.
 */
function TelemetrySettings() {
  const { settings, telemetry } = useServices()
  const [status, setStatus] = useState<string | null>(null)

  async function withText(
    hand: (text: string) => Promise<void>,
    done: string,
  ): Promise<void> {
    try {
      const text = formatTelemetry(await telemetry.read())
      await hand(text)
      setStatus(done)
    } catch {
      // Clipboard and share both reject when the gesture is not trusted or the
      // user dismisses the sheet. Neither is an error worth a banner.
      setStatus('Could not share the telemetry.')
    }
  }

  return (
    <>
      <label class="setting-row">
        <input
          type="checkbox"
          checked={settings.persistTelemetry.value}
          onChange={(event) =>
            (settings.persistTelemetry.value = event.currentTarget.checked)
          }
        />
        Keep performance summaries on this device
      </label>
      <p class="muted">
        Stores the summary lines — timings and failed requests, no room or
        account identifiers — so a slow load or a connection error can be read
        back afterwards instead of needing a screen recording at the moment it
        happens. Requires performance instrumentation. Cleared on sign-out.
      </p>
      <div class="setting-row">
        <button
          type="button"
          onClick={() =>
            void withText(
              (text) => navigator.clipboard.writeText(text),
              'Copied.',
            )
          }
        >
          Copy telemetry
        </button>
        {typeof navigator.share === 'function' && (
          <button
            type="button"
            onClick={() =>
              void withText((text) => navigator.share({ text }), 'Shared.')
            }
          >
            Share
          </button>
        )}
        <button
          type="button"
          onClick={() => {
            void telemetry.clear().then(() => setStatus('Cleared.'))
          }}
        >
          Clear
        </button>
      </div>
      {status !== null && (
        <p class="muted" aria-live="polite">
          {status}
        </p>
      )}
    </>
  )
}

/**
 * Developer / diagnostic toggles. Hidden behind a Debug button so the rest of
 * Settings stays a user-facing page; these three exist to diagnose a device,
 * not to configure day-to-day use.
 */
export function DebugSettings() {
  const { settings } = useServices()
  const [open, setOpen] = useState(false)

  return (
    <section class="panel">
      <button
        type="button"
        aria-expanded={open}
        aria-controls={open ? 'debug-settings' : undefined}
        onClick={() => setOpen((current) => !current)}
      >
        Debug
      </button>
      {open && (
        <div id="debug-settings" class="settings-debug-body">
          <label class="setting-row">
            <input
              type="checkbox"
              checked={settings.developerMode.value}
              onChange={(event) =>
                (settings.developerMode.value = event.currentTarget.checked)
              }
            />
            Developer mode
          </label>
          <p class="muted">
            Adds per-event diagnostics to the message list. Inspect panels show
            decrypted event content.
          </p>
          <label class="setting-row">
            <input
              type="checkbox"
              checked={settings.perfMarks.value}
              onChange={(event) =>
                (settings.perfMarks.value = event.currentTarget.checked)
              }
            />
            Performance instrumentation
          </label>
          <p class="muted">
            Records timing marks and draws a live scroll-anchoring readout over
            the app — the numbers a screen recording needs on a phone, where
            there is no console to read marks from.
          </p>
          <label class="setting-row">
            <input
              type="checkbox"
              checked={settings.perfOverlay.value}
              onChange={(event) =>
                (settings.perfOverlay.value = event.currentTarget.checked)
              }
            />
            Show the live readout on screen
          </label>
          <p class="muted">
            Draws the numbers over the app. Turn this off to record during
            ordinary use — the summaries are still collected, and still kept
            below if that is enabled.
          </p>
          <TelemetrySettings />
          <label class="setting-row">
            <input
              type="checkbox"
              checked={settings.pageScrollReset.value}
              onChange={(event) =>
                (settings.pageScrollReset.value = event.currentTarget.checked)
              }
            />
            Correct iOS keyboard page drift
          </label>
          <p class="muted">
            Off by default. On, the app snaps the page back when iOS Safari
            scrolls it behind the keyboard — which measurably causes the shell
            to jitter while scrolling, because the snap and Safari fight each
            frame. The layout is already correct without it. Turn it on only to
            compare.
          </p>
        </div>
      )}
    </section>
  )
}
