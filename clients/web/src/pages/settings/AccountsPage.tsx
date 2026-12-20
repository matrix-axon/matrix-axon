import { signal } from '@preact/signals'
import {
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
} from 'preact/hooks'
import { useLocation } from 'preact-iso'
import {
  BACKUP_ALREADY_UPLOADING_HINT,
  backupBadge,
  enableBackupNotice,
  megolmBackupStatus,
  recoverHonestyNotice,
} from '../../backup'
import { OWN_IDENTITY_WARNING } from '../../components/AccountTrustActions'
import { InsecureDevicesButton } from '../../components/InsecureDevicesSetting'
import { CopyableText } from '../../components/CopyableText'
import { ErrorBanner } from '../../components/ErrorBanner'
import { NoticeBanner, type Notice } from '../../components/NoticeBanner'
import { RoomAvatar, roomAvatarColor } from '../../components/RoomAvatar'
import { SettingStatusBadge } from '../../components/SettingStatusBadge'
import { isValidRecoveryKey } from '../../recovery-key'
import { appLocalStorage } from '../../app-base'
import { disconnectFromServer } from '../../server-url'
import { resolveApiBaseUrl, useServices } from '../../services'
import {
  hasActiveAccount,
  type Account,
  type SyncState,
} from '../../stores/accounts'
import { isTerminalMatrixOAuthBrowserFlow } from '../../stores/matrix-oauth-browser'
import { isTerminalMatrixOAuthQrFlow } from '../../stores/matrix-oauth-qr'
import { flowKey } from '../../stores/verification'
import { LinkedSignIns } from './LinkedSignIns'
import {
  AccountProfileEditor,
  readAccountProfile,
} from './accounts/AccountProfileEditor'
import { MatrixOAuthBrowserAcquisition } from './accounts/MatrixOAuthBrowserAcquisition'
import { MatrixOAuthQrAcquisition } from './accounts/MatrixOAuthQrAcquisition'
import { MatrixOAuthQrGrant } from './accounts/MatrixOAuthQrGrant'

/**
 * Settings → Accounts (ADR 0148 § 2): who you are signed in as, and to which
 * Axon server.
 *
 * The account lifecycle (ADR 0046, M-W3): list with state and sync-readiness,
 * login (add or reactivate), logout, recover, megolm backup snapshot and
 * enable (ADR 0098), delete-with-confirm, and the saved default account for
 * actions outside a room. Then linked sign-ins, the server, and signing out.
 *
 * This is also the page first run holds a user on (ADR 0148 § 4), so
 * everything here must work with no active account.
 */
export function AccountsPage() {
  const { query } = useLocation()
  const { accounts, matrixOAuthQr, matrixOAuthBrowser } = useServices()
  const [acquisition, setAcquisition] = useState<{
    reactivation: Account | null
    method: AcquisitionMethod
  }>(() => ({
    reactivation: null,
    // A reload in the middle of a browser sign-in comes back to it: the user
    // is on their way back from the homeserver's page and the default tab
    // would hide the sign-in they are waiting on.
    method: matrixOAuthBrowser.hasStoredFlow() ? 'browser' : 'password',
  }))
  const finishReactivation = useCallback(
    () =>
      setAcquisition((current) => ({
        ...current,
        reactivation: null,
      })),
    [],
  )
  const beginReactivation = useCallback(
    (account: Account) =>
      setAcquisition({ reactivation: account, method: 'password' }),
    [],
  )
  // A sign-in that refuses to be cancelled says why on its own tab, which
  // need not be the one on screen when the user cancels.
  const showMethod = useCallback(
    (method: AcquisitionMethod) =>
      setAcquisition((current) => ({ ...current, method })),
    [],
  )
  const cancelReactivation = useCallback(async () => {
    const current = matrixOAuthQr.flow.value
    if (
      current !== null &&
      !isTerminalMatrixOAuthQrFlow(current) &&
      !(await matrixOAuthQr.cancel())
    ) {
      showMethod('qr')
      return
    }
    // Over now whatever the browser sign-in does, so it cannot come back.
    matrixOAuthQr.reset()
    const browserFlow = matrixOAuthBrowser.flow.value
    if (
      browserFlow !== null &&
      !isTerminalMatrixOAuthBrowserFlow(browserFlow) &&
      !(await matrixOAuthBrowser.cancel())
    ) {
      showMethod('browser')
      // Too late to cancel: the sign-in finished instead, and with it the
      // reactivation. Its tab says the account is still to be verified.
      if (matrixOAuthBrowser.flow.value?.stage === 'done') {
        finishReactivation()
      }
      return
    }
    matrixOAuthBrowser.reset()
    finishReactivation()
  }, [finishReactivation, matrixOAuthBrowser, matrixOAuthQr, showMethod])

  useEffect(() => {
    void accounts.refresh()
  }, [accounts])

  return (
    <div class="accounts-page">
      <p class="muted">
        Add Matrix accounts and manage verification and recovery.
      </p>
      <ErrorBanner error={accounts.error} />
      {accounts.loading.value ? (
        <p>Loading accounts…</p>
      ) : accounts.accounts.value.length === 0 ? (
        <p>No accounts yet — add one below.</p>
      ) : (
        <>
          <DefaultAccountPicker />
          <ul class="cards">
            {accounts.accounts.value.map((account) => (
              <AccountCard
                key={account.account_id}
                account={account}
                openRecovery={query.recover === account.account_id}
                onReactivate={beginReactivation}
              />
            ))}
          </ul>
        </>
      )}
      <MatrixOAuthQrGrant />
      <AccountAcquisition
        reactivation={acquisition.reactivation}
        method={acquisition.method}
        onMethodChange={showMethod}
        onCancelReactivation={cancelReactivation}
        onSuccess={finishReactivation}
      />
      <LinkedSignIns />
      <ServerSettings />
      <SessionSettings />
    </div>
  )
}

function DefaultAccountPicker() {
  const { accounts, settings } = useServices()
  const hintId = useId()
  const signedIn = accounts.accounts.value.filter(
    (account) => account.state === 'active',
  )
  if (signedIn.length < 2) return null

  const preferred = settings.activeAccountId.value
  const selected =
    signedIn.find((account) => account.account_id === preferred)?.account_id ??
    ''
  return (
    <div class="default-account-picker">
      <label>
        Default account
        <select
          value={selected}
          aria-describedby={hintId}
          onChange={(event) =>
            (settings.activeAccountId.value = event.currentTarget.value || null)
          }
        >
          <option value="">Automatic</option>
          {signedIn.map((account) => (
            <option key={account.account_id} value={account.account_id}>
              {account.user_id}
            </option>
          ))}
        </select>
      </label>
      <p id={hintId} class="muted">
        Preselected for room discovery and used to open Matrix room links from
        outside a room.
      </p>
    </div>
  )
}

type AcquisitionMethod = 'password' | 'qr' | 'browser'

function Badge({
  className,
  title,
  children,
}: {
  className: string
  title: string
  children: string
}) {
  return (
    <span class={`badge ${className}`} title={title} aria-label={title}>
      {children}
    </span>
  )
}

const VERIFY_DEVICE_HINT =
  'Start emoji verification (Short Authentication String or SAS) with one of your other Matrix sessions. Pick a device you can confirm on (Element, Element X, another Axon). Matching emoji cross-signs this Axon device so encrypted rooms can decrypt, without entering a recovery key.'

const RECOVER_KEYS_HINT =
  'Import Matrix Server-Side Secret Storage (4S) with a recovery key. That unlocks megolm backup so stored encrypted messages can decrypt, and verifies this Axon device when cross-signing keys are present. Messages stay undecryptable if those session keys were never uploaded to backup.'

const secretStorageStatus = {
  enabled: 'On',
  disabled: 'Off',
  incomplete: 'Incomplete',
  unknown: 'Unknown',
} as const

const LOG_OUT_HINT =
  'Log out of Axon while keeping the local archive. Sign in again later to resume. A new login creates a fresh Matrix device.'

const DELETE_HINT =
  'Permanently remove this account and its Axon data. The Matrix account on the homeserver is not affected.'

function accountStateTitle(state: Account['state']): string {
  switch (state) {
    case 'active':
      return 'Logged in to Axon. Messages sync while this account stays active.'
    case 'deactivated':
      return 'Logged out of Axon. The local archive is kept until you sign in again or delete the account.'
    case 'deleting':
      return 'Axon is removing this account and its local data.'
  }
}

function syncStateTitle(state: Exclude<SyncState, 'ready'>): string {
  switch (state) {
    case 'offline':
      return 'Axon lost the homeserver connection and is retrying. Sending may fail until it reconnects.'
    case 'connecting':
      return 'Sync is starting. Sending may be unreliable until the first cycle finishes.'
    case 'syncing':
      return 'First sync has not finished. Sending may be unreliable until it completes.'
  }
}

/** Sync-readiness per ADR 0030 — hidden once the account is `ready`. */
function SyncBadge({ account }: { account: Account }) {
  const state = account.sync_state
  if (state === 'ready' || state === undefined) {
    return null
  }
  return (
    <Badge className={`sync-${state}`} title={syncStateTitle(state)}>
      {state}
    </Badge>
  )
}

function AccountCard({
  account,
  openRecovery,
  onReactivate,
}: {
  account: Account
  openRecovery: boolean
  onReactivate: (account: Account) => void
}) {
  const { accounts, api, verification } = useServices()
  const [confirmingDelete, setConfirmingDelete] = useState(false)
  const [secretForm, setSecretForm] = useState<'recover' | 'enable' | null>(
    null,
  )
  const [secretKey, setSecretKey] = useState('')
  const recoveryInput = useRef<HTMLInputElement>(null)
  useEffect(() => {
    if (openRecovery) {
      setSecretForm('recover')
      setSecretKey('')
    }
  }, [openRecovery])
  useEffect(() => {
    if (secretForm === 'recover') recoveryInput.current?.focus()
  }, [secretForm])
  const [profile, setProfile] = useState<
    | (Awaited<ReturnType<typeof readAccountProfile>> & {
        retryAvatar: boolean
      })
    | null
  >(null)
  const [profileRefresh, setProfileRefresh] = useState({
    revision: 0,
    retryAvatar: false,
  })
  const [editingProfile, setEditingProfile] = useState(false)
  const [savingProfile, setSavingProfile] = useState(false)
  const editProfileButton = useRef<HTMLButtonElement>(null)
  const restoreProfileFocus = useRef(false)
  const refreshProfile = (retryAvatar = false) =>
    setProfileRefresh(({ revision }) => ({
      revision: revision + 1,
      retryAvatar,
    }))
  const closeProfile = () => {
    restoreProfileFocus.current = true
    setEditingProfile(false)
  }
  // Per-card recover / enable outcome, held in a signal so it survives the
  // form closing on success; `NoticeBanner` reads and dismisses it (same idiom
  // as the store error signals feeding `ErrorBanner`).
  const notice = useMemo(() => signal<Notice | null>(null), [])

  const id = account.account_id
  const accountFlows = verification.inbox.value.filter(
    (flow) => flow.accountId === id,
  )
  const pending = accounts.pending.value
  const busy = pending !== null || savingProfile
  useEffect(() => {
    if (restoreProfileFocus.current && !editingProfile && !busy) {
      restoreProfileFocus.current = false
      editProfileButton.current?.focus()
    }
  }, [editingProfile, busy])
  const recovering = pending?.kind === 'recover' && pending.accountId === id
  const enabling = pending?.kind === 'enable-backup' && pending.accountId === id
  const keyValid = isValidRecoveryKey(secretKey)
  const enableKeyOk = secretKey.trim() === '' || keyValid
  const snapshot = account.backup
  const badge = snapshot !== undefined ? backupBadge(snapshot) : null
  const alreadyUploading = snapshot?.this_device_uploading === true

  const openSecretForm = (kind: 'recover' | 'enable') => {
    notice.value = null
    if (secretForm === kind) {
      setSecretForm(null)
      setSecretKey('')
      return
    }
    setSecretForm(kind)
    setSecretKey('')
  }

  const closeSecretForm = () => {
    setSecretForm(null)
    setSecretKey('')
  }

  useEffect(() => {
    if (account.state !== 'active') {
      setProfile(null)
      setEditingProfile(false)
      return
    }
    const controller = new AbortController()
    void readAccountProfile(api, id, account.user_id, controller.signal).then(
      (current) => {
        if (controller.signal.aborted) return
        setProfile((previous) => ({
          ...current,
          retryAvatar:
            profileRefresh.retryAvatar ||
            (previous?.retryAvatar === true &&
              previous.avatar_url === current.avatar_url),
        }))
      },
      () => {
        // The MXID is already on the card. Opening the editor retries the read.
      },
    )
    return () => controller.abort()
  }, [api, id, account.user_id, account.state, profileRefresh])

  useEffect(() => {
    if (account.state !== 'active') {
      return
    }
    void verification.loadDevices(account.account_id)
  }, [account.state, account.account_id, verification])

  const ownDeviceId =
    account.device_id !== undefined &&
    account.device_id !== null &&
    account.device_id !== ''
      ? account.device_id
      : null
  const ownDevice = (verification.devicesByAccount.value[id] ?? []).find(
    (device) => ownDeviceId !== null && device.device_id === ownDeviceId,
  )
  const deviceName = ownDevice?.display_name?.trim() ?? ''
  const displayName = profile?.display_name?.trim() ?? ''
  const avatarUrl = profile?.avatar_url ?? null

  return (
    <li
      class={`card account-${account.state}`}
      aria-busy={recovering || enabling || savingProfile}
    >
      <div class="card-head">
        {avatarUrl !== null && (
          <RoomAvatar
            accountId={id}
            mxcUrl={avatarUrl}
            title={displayName || account.user_id}
            color={roomAvatarColor(id)}
            retryNotFound={profile?.retryAvatar}
          />
        )}
        <CopyableText text={account.user_id} label="user ID">
          <strong>{account.user_id}</strong>
        </CopyableText>
        <Badge
          className={`state-${account.state}`}
          title={accountStateTitle(account.state)}
        >
          {account.state}
        </Badge>
        {account.verified === true && (
          <Badge
            className="verified"
            title="Axon's Matrix device is cross-signed. This is independent of megolm key backup."
          >
            verified
          </Badge>
        )}
        {badge !== null && (
          <Badge className={badge.className} title={badge.title}>
            {badge.label}
          </Badge>
        )}
        {account.state === 'active' && <SyncBadge account={account} />}
      </div>
      {account.state === 'active' && (
        <div class="card-meta account-profile-summary">
          {displayName !== '' && displayName !== account.user_id && (
            <span class="account-display-name">{displayName}</span>
          )}
          <button
            ref={editProfileButton}
            type="button"
            disabled={busy}
            aria-expanded={editingProfile}
            onClick={() => {
              if (editingProfile) {
                closeProfile()
              } else {
                notice.value = null
                setEditingProfile(true)
              }
            }}
          >
            Edit profile
          </button>
        </div>
      )}
      {editingProfile && account.state === 'active' && (
        <AccountProfileEditor
          accountId={id}
          userId={account.user_id}
          disabled={pending !== null}
          onCancel={closeProfile}
          onRefresh={refreshProfile}
          onSavingChange={setSavingProfile}
          onSaved={(avatarUploaded) => {
            refreshProfile(avatarUploaded)
            closeProfile()
            notice.value = { tone: 'success', message: 'Profile saved.' }
          }}
        />
      )}
      <div class="card-meta">
        <CopyableText text={id} label="account ID">
          <code>{id}</code>
        </CopyableText>
      </div>
      {account.homeserver_url !== '' && (
        <div class="card-meta">
          <CopyableText text={account.homeserver_url} label="homeserver URL">
            {account.homeserver_url}
          </CopyableText>
        </div>
      )}
      {account.state === 'active' && ownDeviceId !== null && (
        <div class="card-meta account-device">
          {deviceName !== '' ? `${deviceName} · ` : null}
          <CopyableText text={ownDeviceId} label="device ID">
            <code>{ownDeviceId}</code>
          </CopyableText>
        </div>
      )}
      {snapshot !== undefined && (
        <div class="card-meta backup-snapshot">
          <div>{megolmBackupStatus(snapshot)}</div>
          <div>
            Matrix Server-Side Secret Storage (4S){' '}
            <SettingStatusBadge
              label="4S status"
              status={secretStorageStatus[snapshot.recovery_state] ?? 'Unknown'}
            />
          </div>
        </div>
      )}
      {account.exclude_insecure_devices !== undefined && (
        <div class="card-meta">
          Exclude insecure devices{' '}
          <SettingStatusBadge
            label="Exclude insecure devices status"
            status={account.exclude_insecure_devices ? 'On' : 'Off'}
          />
        </div>
      )}

      {account.state === 'active' && account.own_identity_changed === true && (
        <p class="trust-warning" role="status">
          {OWN_IDENTITY_WARNING}
        </p>
      )}

      <div class="card-actions account-card-actions">
        {account.state === 'deactivated' && (
          <button
            type="button"
            disabled={busy}
            onClick={() => onReactivate(account)}
          >
            Sign in again
          </button>
        )}
        {account.state === 'active' && (
          <>
            <button
              type="button"
              disabled={busy}
              title={VERIFY_DEVICE_HINT}
              onClick={() =>
                verification.openPicker({
                  accountId: id,
                  ownDeviceId,
                })
              }
            >
              Verify device
            </button>
            {accountFlows.length > 0 && (
              <button
                type="button"
                disabled={busy}
                onClick={() => {
                  const live = accountFlows.filter(
                    (flow) => flow.stage !== 'done',
                  )
                  const target = live[0] ?? accountFlows[0]
                  verification.open(flowKey(target))
                }}
              >
                Resume verification
              </button>
            )}
            <button
              type="button"
              disabled={busy}
              title={RECOVER_KEYS_HINT}
              onClick={() => openSecretForm('recover')}
            >
              Recover keys
            </button>
            {account.verified === true && (
              <button
                type="button"
                class={alreadyUploading ? 'quiet' : undefined}
                disabled={busy}
                title={
                  alreadyUploading ? BACKUP_ALREADY_UPLOADING_HINT : undefined
                }
                onClick={() => openSecretForm('enable')}
              >
                Enable backup
              </button>
            )}
          </>
        )}
        <InsecureDevicesButton
          key={account.state}
          account={account}
          disabled={busy}
          recoveryTarget={() => recoveryInput.current}
          onRecover={() => {
            setSecretForm('recover')
            setSecretKey('')
          }}
        />
        {account.state === 'active' && (
          <button
            type="button"
            disabled={busy}
            title={LOG_OUT_HINT}
            onClick={() => void accounts.logout(id)}
          >
            Log out
          </button>
        )}
        {account.state !== 'deleting' &&
          (confirmingDelete ? (
            <span class="confirm">
              Delete {account.user_id} from axon permanently?
              <button
                type="button"
                class="danger"
                disabled={busy}
                onClick={() => {
                  void accounts
                    .remove(id)
                    .then(() => setConfirmingDelete(false))
                }}
              >
                Confirm delete
              </button>
              <button type="button" onClick={() => setConfirmingDelete(false)}>
                Cancel
              </button>
            </span>
          ) : (
            <button
              type="button"
              class="danger"
              disabled={busy}
              title={DELETE_HINT}
              onClick={() => setConfirmingDelete(true)}
            >
              Delete
            </button>
          ))}
      </div>

      {secretForm === 'recover' && account.state === 'active' && (
        <>
          <form
            class="inline-form"
            onSubmit={(event) => {
              event.preventDefault()
              void accounts.recover(id, secretKey).then((result) => {
                if (!result.ok) {
                  return
                }
                closeSecretForm()
                notice.value = recoverHonestyNotice(
                  result.verified,
                  result.backupAction,
                )
              })
            }}
          >
            <label>
              Recovery key
              <input
                ref={recoveryInput}
                type="password"
                value={secretKey}
                placeholder="EsTc …"
                disabled={recovering}
                onInput={(event) => setSecretKey(event.currentTarget.value)}
              />
            </label>
            <button type="submit" disabled={busy || !keyValid}>
              {recovering ? 'Recovering…' : 'Recover'}
            </button>
          </form>
          {recovering && (
            <p class="field-hint" role="status" aria-live="polite">
              Importing Matrix Server-Side Secret Storage (4S) — this can take a
              while.
            </p>
          )}
          {secretKey.trim() !== '' && !keyValid && (
            <p class="field-hint error">
              That doesn&rsquo;t look like a valid recovery key — check for a
              missing or extra character.
            </p>
          )}
        </>
      )}
      {secretForm === 'enable' && account.state === 'active' && (
        <>
          <form
            class="inline-form"
            onSubmit={(event) => {
              event.preventDefault()
              void accounts.enableBackup(id, secretKey).then((result) => {
                if (!result.ok || result.backupAction === undefined) {
                  return
                }
                closeSecretForm()
                notice.value = enableBackupNotice(result.backupAction)
              })
            }}
          >
            <label>
              Recovery key
              <input
                type="password"
                value={secretKey}
                placeholder="EsTc …"
                disabled={enabling}
                onInput={(event) => setSecretKey(event.currentTarget.value)}
              />
            </label>
            <button type="submit" disabled={busy || !enableKeyOk}>
              {enabling ? 'Enabling…' : 'Enable'}
            </button>
            <button type="button" disabled={enabling} onClick={closeSecretForm}>
              Cancel
            </button>
          </form>
          {enabling ? (
            <p class="field-hint" role="status" aria-live="polite">
              Enabling megolm backup — this can take a while.
            </p>
          ) : (
            <p class="field-hint">
              Leave blank to retry an already-enabled upload.
            </p>
          )}
          {secretKey.trim() !== '' && !keyValid && (
            <p class="field-hint error">
              That doesn&rsquo;t look like a valid recovery key — check for a
              missing or extra character.
            </p>
          )}
        </>
      )}
      <NoticeBanner notice={notice} />
    </li>
  )
}

function AccountAcquisition({
  reactivation,
  method,
  onMethodChange,
  onCancelReactivation,
  onSuccess,
}: {
  reactivation: Account | null
  method: AcquisitionMethod
  onMethodChange: (method: AcquisitionMethod) => void
  onCancelReactivation: () => Promise<void>
  onSuccess: () => void
}) {
  const { matrixOAuthQr, matrixOAuthBrowser } = useServices()
  const section = useRef<HTMLElement>(null)
  // Shared by the three methods so switching tabs keeps what was typed.
  const [userId, setUserId] = useState('')
  const cancelling =
    matrixOAuthQr.operation.value === 'cancelling' ||
    matrixOAuthBrowser.operation.value === 'cancelling'

  useEffect(() => {
    setUserId('')
    if (reactivation === null) {
      return
    }
    section.current?.scrollIntoView?.({ block: 'start' })
  }, [reactivation])

  return (
    <section
      ref={section}
      class="account-add panel"
      aria-labelledby="add-account-heading"
    >
      <h2 id="add-account-heading">
        {reactivation === null
          ? 'Add account'
          : `Reactivate ${reactivation.user_id}`}
      </h2>
      {reactivation !== null && (
        <>
          <p class="muted">
            Sign in again with this account&rsquo;s password, a trusted Matrix
            device, or your homeserver&rsquo;s sign-in page. Axon will reuse its
            stored homeserver.
          </p>
          <div class="card-actions">
            <button
              type="button"
              disabled={cancelling}
              onClick={() => void onCancelReactivation()}
            >
              {cancelling ? 'Cancelling reactivation…' : 'Cancel reactivation'}
            </button>
          </div>
        </>
      )}
      <div
        class="acquisition-methods"
        role="tablist"
        aria-label="Sign-in method"
      >
        <button
          type="button"
          role="tab"
          aria-selected={method === 'password'}
          onClick={() => onMethodChange('password')}
        >
          Sign in with password
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={method === 'qr'}
          onClick={() => onMethodChange('qr')}
        >
          Sign in with QR code
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={method === 'browser'}
          onClick={() => onMethodChange('browser')}
        >
          Sign in with browser
        </button>
      </div>
      <div role="tabpanel">
        {method === 'password' ? (
          <>
            <ErrorBanner error={matrixOAuthQr.error} />
            <PasswordAccountAcquisition
              reactivation={reactivation}
              username={userId}
              onUsernameChange={setUserId}
              onSuccess={onSuccess}
            />
          </>
        ) : method === 'qr' ? (
          <MatrixOAuthQrAcquisition
            expectedUserId={reactivation?.user_id}
            userId={userId}
            onUserIdChange={setUserId}
            onSuccess={onSuccess}
          />
        ) : (
          <MatrixOAuthBrowserAcquisition
            expectedUserId={reactivation?.user_id}
            userId={userId}
            onUserIdChange={setUserId}
            onSuccess={onSuccess}
          />
        )}
      </div>
    </section>
  )
}

function PasswordAccountAcquisition({
  reactivation,
  username,
  onUsernameChange,
  onSuccess,
}: {
  reactivation: Account | null
  username: string
  onUsernameChange: (username: string) => void
  onSuccess: () => void
}) {
  const { accounts } = useServices()
  const location = useLocation()
  const passwordInput = useRef<HTMLInputElement>(null)
  const [password, setPassword] = useState('')
  const [recoveryKey, setRecoveryKey] = useState('')
  const [homeserver, setHomeserver] = useState('')
  const notice = useMemo(() => signal<Notice | null>(null), [])
  const busy = accounts.pending.value !== null
  const effectiveUsername = reactivation?.user_id ?? username
  // The key is optional here (SAS or a later recover can supply it), so an
  // empty field is fine; a non-empty one must be well-formed before submit.
  const keyOk = recoveryKey.trim() === '' || isValidRecoveryKey(recoveryKey)

  useEffect(() => {
    setPassword('')
    setRecoveryKey('')
    setHomeserver('')
    if (reactivation !== null) {
      passwordInput.current?.focus()
    }
  }, [reactivation])

  return (
    <div class="password-acquisition">
      <form
        class="stack-form"
        onSubmit={(event) => {
          event.preventDefault()
          const firstActiveLogin = !hasActiveAccount(accounts.accounts.value)
          void accounts
            .login({
              username: effectiveUsername.trim(),
              password,
              recovery_key:
                recoveryKey.trim() === '' ? undefined : recoveryKey.trim(),
              homeserver_url:
                reactivation !== null || homeserver.trim() === ''
                  ? undefined
                  : homeserver.trim(),
            })
            .then((result) => {
              setPassword('')
              setRecoveryKey('')
              if (result.ok) {
                onUsernameChange('')
                setHomeserver('')
                onSuccess()
                if (firstActiveLogin) {
                  location.route('/')
                  return
                }
                if (result.recover?.ok === true) {
                  notice.value = recoverHonestyNotice(
                    result.recover.verified,
                    result.recover.backupAction,
                  )
                }
              }
            })
        }}
      >
        <label>
          Matrix user ID
          <input
            value={effectiveUsername}
            placeholder="@alice:example.org"
            readOnly={reactivation !== null}
            disabled={busy}
            onInput={(event) => onUsernameChange(event.currentTarget.value)}
          />
        </label>
        <label>
          Password
          <input
            ref={passwordInput}
            type="password"
            value={password}
            disabled={busy}
            onInput={(event) => setPassword(event.currentTarget.value)}
          />
        </label>
        <label>
          Matrix Recovery Key (optional; you can also verify this device with
          SAS after login)
          <input
            type="password"
            value={recoveryKey}
            placeholder="EsTc …"
            disabled={busy}
            onInput={(event) => setRecoveryKey(event.currentTarget.value)}
          />
        </label>
        {recoveryKey.trim() !== '' && !keyOk && (
          <p class="field-hint error">
            That doesn&rsquo;t look like a valid recovery key — check for a
            missing or extra character, or leave it blank to skip.
          </p>
        )}
        {reactivation === null && (
          <label>
            Homeserver URL{' '}
            <span class="muted">(optional — autodiscovered when omitted)</span>
            <input
              value={homeserver}
              placeholder="https://matrix.example.org"
              disabled={busy}
              onInput={(event) => setHomeserver(event.currentTarget.value)}
            />
          </label>
        )}
        <button
          type="submit"
          disabled={
            busy || effectiveUsername.trim() === '' || password === '' || !keyOk
          }
        >
          {accounts.pending.value?.kind === 'login'
            ? reactivation === null
              ? 'Logging in…'
              : 'Reactivating…'
            : reactivation === null
              ? 'Log in'
              : 'Reactivate account'}
        </button>
      </form>
      <p class="muted">
        The password authenticates once with the homeserver and is never stored.
        Logging in with a logged-out account's user ID reactivates it.
      </p>
      <NoticeBanner notice={notice} />
    </div>
  )
}

/**
 * Which server this client is pointed at, and how to change it (ADR 0102 § 3).
 *
 * Hidden wherever the platform has a same-origin default — i.e. every browser
 * deployment, where the server is not a choice the user made and offering to
 * "change" it would be offering to break the app. Only a packaged build, which
 * asked for the address on first run, can act on this.
 *
 * Changing it reloads rather than rebuilding in place: the base URL is baked
 * into the service graph at construction (`createServices`), and there is no
 * mechanism — nor any reason to build one — for swapping it under a live
 * socket, an open timeline and a warm cache. Navigating to `/` first is
 * deliberate: a reload at a deep room path would be a route belonging to the
 * *old* server.
 */
export function ServerSettings() {
  // From the graph, not `browserPlatform()`. Constructing one here always sees
  // the browser's `'/'` default and hides this panel — including in the shell,
  // which is the only build that can reach it.
  const { auth, platform } = useServices()
  const [failed, setFailed] = useState(false)
  if (platform.defaultApiBaseUrl !== null) {
    return null
  }
  // Through the graph's platform, not a fresh `browserPlatform()`: with nothing
  // stored and nothing baked in, the browser answers `'/'` and this would read
  // "Server: /" — the browser's same-origin default, in the one build that has
  // no same-origin server. Storage stays the window's because the graph does
  // not expose its own, and `createServices` is constructed with that same one.
  const current = resolveApiBaseUrl(undefined, platform)
  return (
    <section class="panel">
      <h2>Axon Server</h2>
      <p class="muted">{current ?? 'No server configured.'}</p>
      <button
        type="button"
        class="danger"
        // No navigation of its own: `disconnectFromServer` ends with
        // `reload('/')`, and assigning `/` again here was a second document
        // load racing the first.
        onClick={() => {
          setFailed(false)
          void disconnectFromServer(
            appLocalStorage(),
            () => auth.clearToken(),
            undefined,
            undefined,
            platform.secureStorage,
          ).then((reloaded) => setFailed(!reloaded))
        }}
      >
        Change server
      </button>
      {failed && (
        <p class="error" role="alert">
          Could not finish signing out, so the server was not changed. Try
          again.
        </p>
      )}
      <p class="muted">
        Disconnect from this Axon server and choose another. This signs you out:
        credentials belong to the server that issued them, so you will sign in
        again even if you switch back.
      </p>
    </section>
  )
}

/** Sign out of Axon in this browser or app. */
export function SessionSettings() {
  const { auth } = useServices()
  const [signOutFailed, setSignOutFailed] = useState(false)
  return (
    <section class="panel">
      <h2>Session</h2>
      <button
        type="button"
        class="danger"
        onClick={() => {
          setSignOutFailed(false)
          void Promise.resolve(auth.clearToken()).then((cleared) => {
            if (cleared === false) {
              setSignOutFailed(true)
            }
          })
        }}
      >
        Sign out
      </button>
      {signOutFailed && (
        <p class="error" role="alert">
          Could not finish signing out. Try again.
        </p>
      )}
      <p class="muted">
        Clear this browser's Axon access and refresh tokens, along with
        everything cached for the session: the room list, message history, and
        the names shown for direct messages. Your settings on every Settings
        page are kept.
      </p>
    </section>
  )
}
