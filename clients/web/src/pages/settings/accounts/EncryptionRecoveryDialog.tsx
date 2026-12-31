import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'preact/hooks'
import {
  apiErrorCode,
  apiErrorMessage,
  isMissingRoute,
} from '../../../api/client'
import {
  ENCRYPTION_RECOVERY_PATH,
  type EncryptionRecoveryRequest,
  type EncryptionRecoveryResponse,
} from '../../../api/encryption-recovery'
import { BodyPortal } from '../../../components/BodyPortal'
import { useCopyFeedback } from '../../../components/CopyableText'
import { useModalFocus } from '../../../components/use-modal-focus'
import { NativeSignInCancelled } from '../../../platform'
import { useServices, type EncryptionRecoveryTarget } from '../../../services'
import { encryptionRecoverySettingsPath } from '../../../settings-paths'
import { useShortcuts } from '../../../shortcuts'
import { BackupCoverageReport, coverageSummary } from './BackupCoverageReport'
import { safeVerificationUri } from './MatrixOAuthQrAcquisition'
import { useBackupCoverage } from './use-backup-coverage'

type Step = Exclude<EncryptionRecoveryResponse, { status: 'cancelled' }>
const STEP_LIFETIME_MS = 300_000
// The server counts an Axon sign-in as recent for ten minutes. This is less,
// because the dialog learns of the sign-in only after the server recorded it.
const RECENT_SIGN_IN_MS = 540_000
const SECRET_STORAGE_EXISTS = 'Secret Storage is already configured'
const IDENTITY_UNAVAILABLE =
  'the required cross-signing identity is unavailable'
const BACKUP_UNAVAILABLE = 'this device cannot use the existing key backup'

// The homeserver accepts an approval for the right account at once, but Axon
// then has more to do before it answers, so this is a hint and not a verdict.
const APPROVAL_HINT_MS = 8_000

function secondsRemaining(deadline: number | null, now: number): number {
  return deadline === null ? 0 : Math.max(0, Math.ceil((deadline - now) / 1000))
}

function safeApprovalUrl(value: string, homeserverUrl: string): string | null {
  const safe = safeVerificationUri(value)
  if (safe === null) return null
  const url = new URL(safe)
  if (url.username !== '' || url.password !== '') return null
  if (url.protocol === 'https:') return safe
  const homeserver = safeVerificationUri(homeserverUrl)
  return homeserver !== null && new URL(homeserver).protocol === 'http:'
    ? safe
    : null
}

function refusedMessage(
  status: number,
  error: unknown,
  action: EncryptionRecoveryRequest['action'],
  mode: EncryptionRecoveryTarget['mode'],
): string {
  if (status === 405 || isMissingRoute(status, error))
    return 'This Axon server needs an update to set up or reset encryption recovery.'
  if (status === 404)
    return action === 'confirm_reset' ||
      action === 'authenticate' ||
      action === 'cancel'
      ? 'This recovery step expired or is no longer available. Start again.'
      : 'This Matrix account is no longer available.'
  if (status === 403)
    return 'Matrix authorization failed. Start again and try authorizing the operation.'
  switch (apiErrorMessage(error)) {
    case SECRET_STORAGE_EXISTS:
      return 'Encryption recovery is already configured. Use Recover keys if you have the existing key, or verify from another device.'
    case IDENTITY_UNAVAILABLE:
      if (action === 'prepare_reset')
        return 'Axon found no usable signing identity to reset. Check your encryption settings in another Matrix client.'
      if (
        action === 'confirm_reset' ||
        (mode === 'reset' && action === 'authenticate')
      )
        return 'The reset may already have replaced your signing identity. Check the account in another Matrix client before trying again.'
      return 'Axon cannot use the current signing identity. Try your existing recovery key or verify from another device.'
    case BACKUP_UNAVAILABLE:
      return 'Axon cannot use the existing room-key backup. Recover from another Matrix client and check the account before starting again.'
    case 'the cross-signing identity changed; start again':
    case 'the cross-signing identity was not replaced; start again':
      return 'The signing identity did not match the reset request. Check your account and start again if you still need to reset it.'
    case 'homeserver requires an unsupported authentication flow':
      return 'This homeserver requires an authorization method that Axon does not support.'
    case 'account is not active':
      return 'Sign in to this Matrix account before changing encryption recovery.'
    default:
      return 'Axon declined this encryption recovery request. Check your account before starting again.'
  }
}

function RecoveryKeyConfirmation({
  recoveryKey,
  onDone,
}: {
  recoveryKey: string
  onDone: () => void
}) {
  const { status, copy } = useCopyFeedback()
  const [verifying, setVerifying] = useState(false)
  const [confirmation, setConfirmation] = useState<
    'incomplete' | 'mismatch' | 'match'
  >('incomplete')
  const [closing, setClosing] = useState(false)
  const feedbackId = `recovery-key-feedback-${useId()}`
  const input = useRef<HTMLInputElement>(null)
  const keepOpen = useRef<HTMLButtonElement>(null)
  useLayoutEffect(() => {
    if (closing) keepOpen.current?.focus()
    else if (verifying) input.current?.focus()
  }, [closing, verifying])

  if (closing) {
    return (
      <>
        <p>
          Axon can only show this key during this session. If you leave without
          saving it, you may have to reset encryption recovery again.
        </p>
        <div class="card-actions">
          <button
            ref={keepOpen}
            type="button"
            onClick={() => setClosing(false)}
          >
            Keep recovery key open
          </button>
          <button type="button" class="danger" onClick={onDone}>
            Leave without confirming
          </button>
        </div>
      </>
    )
  }

  const leave = (
    <button
      type="button"
      class="ghost"
      onClick={() => {
        setConfirmation('incomplete')
        setClosing(true)
      }}
    >
      Close without confirming
    </button>
  )

  if (!verifying) {
    return (
      <>
        <p>
          Save your new recovery key in a password manager or another secure
          place. Axon only shows it during this step. Room keys may still be
          uploading.
        </p>
        <p class="encryption-recovery-key">
          <code>{recoveryKey}</code>
        </p>
        <div class="card-actions">
          <button type="button" onClick={() => void copy(recoveryKey)}>
            Copy recovery key
          </button>
          <button type="button" onClick={() => setVerifying(true)}>
            Verify saved key
          </button>
          {leave}
        </div>
        {status !== 'idle' && (
          <p role="status">
            {status === 'copied'
              ? 'Copied'
              : 'Could not copy. Select the displayed key to copy it.'}
          </p>
        )}
      </>
    )
  }

  function checkKey(value: string) {
    const normalized = value.replace(/\s/g, '')
    const expected = recoveryKey.replace(/\s/g, '')
    if (normalized.length < expected.length) {
      setConfirmation('incomplete')
      return
    }
    setConfirmation(normalized === expected ? 'match' : 'mismatch')
  }

  return (
    <>
      <label>
        Saved recovery key
        <input
          ref={input}
          type="password"
          autoComplete="off"
          spellcheck={false}
          aria-describedby={feedbackId}
          aria-invalid={confirmation === 'mismatch'}
          onInput={(event) => checkKey(event.currentTarget.value)}
        />
      </label>
      <p
        id={feedbackId}
        role="status"
        class={confirmation === 'mismatch' ? 'field-hint error' : 'field-hint'}
      >
        {confirmation === 'mismatch'
          ? 'The recovery key does not match. Enter the full new key and try again.'
          : confirmation === 'match'
            ? 'The recovery keys match.'
            : 'Enter the full recovery key to enable Done.'}
      </p>
      <div class="card-actions">
        <button
          type="button"
          onClick={() => {
            setConfirmation('incomplete')
            setVerifying(false)
          }}
        >
          Show recovery key
        </button>
        <button
          type="button"
          disabled={confirmation !== 'match'}
          aria-describedby={feedbackId}
          onClick={onDone}
        >
          Done
        </button>
        {leave}
      </div>
    </>
  )
}

export function EncryptionRecoveryDialog({
  target,
}: {
  target: EncryptionRecoveryTarget
}) {
  const { accounts, api, auth, encryptionRecovery, platform } = useServices()
  const { oauth } = auth
  const titleId = useId()
  const heading = useRef<HTMLHeadingElement>(null)
  const { containerRef } = useModalFocus<HTMLDivElement>({
    initialFocus: () => heading.current,
    restoreTo: () => {
      const card = document.getElementById(
        `matrix-account-card-${target.accountId}`,
      )
      return (
        card?.querySelector<HTMLButtonElement>(
          `button[data-recovery-action="${target.mode}"]:enabled`,
        ) ??
        card?.querySelector<HTMLButtonElement>(
          'button[data-recovery-action]:enabled',
        ) ??
        null
      )
    },
  })
  const submitting = useRef(false)
  const resumed = useRef(false)
  // When a sign-in made for this dialog finished. Reading the report can come
  // between that and the request it was for.
  const signedInAt = useRef<number | null>(null)
  const mounted = useRef(true)
  const [busy, setBusy] = useState(false)
  const [step, setStep] = useState<Step | null>(null)
  const [problem, setProblem] = useState<string | null>(null)
  // The report revision the waiting reset is tied to, if any.
  const [flowRevision, setFlowRevision] = useState<string | null>(null)
  const [mode, setMode] = useState(target.mode)
  const [canReviewReset, setCanReviewReset] = useState(false)
  const [axonSignIn, setAxonSignIn] = useState(false)
  const [approvalSlow, setApprovalSlow] = useState(false)
  const [stepExpiresAt, setStepExpiresAt] = useState<number | null>(null)
  const [retryAt, setRetryAt] = useState<number | null>(null)
  const [now, setNow] = useState(Date.now)
  const retryAfter = secondsRemaining(retryAt, now)
  const pendingFor = secondsRemaining(stepExpiresAt, now)
  const { accountId, userId, homeserverUrl } = target
  const {
    check,
    run: checkBackups,
    importKeys,
    clear: clearCheck,
    fail: failCheck,
  } = useBackupCoverage(api, accountId)

  useEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
    }
  }, [])
  useEffect(() => {
    if (retryAt === null && stepExpiresAt === null) return
    const timer = window.setInterval(() => setNow(Date.now()), 1000)
    return () => window.clearInterval(timer)
  }, [retryAt, stepExpiresAt])
  useEffect(() => {
    if (retryAt !== null && retryAfter === 0) setRetryAt(null)
    if (stepExpiresAt === null || pendingFor > 0 || busy) return
    setStepExpiresAt(null)
    setStep(null)
    if (!axonSignIn) setProblem('This recovery step expired. Start again.')
  }, [retryAt, retryAfter, stepExpiresAt, pendingFor, busy, axonSignIn])
  useEffect(() => {
    if ((!busy || axonSignIn) && step?.status !== 'complete') return
    const keepOpen = (event: BeforeUnloadEvent) => {
      event.preventDefault()
      event.returnValue = true
    }
    window.addEventListener('beforeunload', keepOpen)
    return () => window.removeEventListener('beforeunload', keepOpen)
  }, [busy, step, axonSignIn])
  useEffect(() => {
    heading.current?.focus()
  }, [step, axonSignIn, mode, check.status])

  const close = useCallback(() => {
    encryptionRecovery.value = null
  }, [encryptionRecovery])

  const revision =
    check.status === 'ready' ? check.coverage.revision : undefined
  const initialRequest = useMemo<EncryptionRecoveryRequest>(
    () =>
      mode === 'setup'
        ? { action: 'setup' }
        : {
            action: 'prepare_reset',
            // Ties the reset to the backups in the report.
            ...(revision !== undefined && { backup_revision: revision }),
          },
    [mode, revision],
  )

  const send = useCallback(
    async (body: EncryptionRecoveryRequest) => {
      if (submitting.current) return
      submitting.current = true
      setBusy(true)
      setProblem(null)
      setCanReviewReset(false)
      setRetryAt(null)
      const ambiguous = () => {
        setStepExpiresAt(null)
        setStep(null)
        clearCheck()
        setProblem(
          body.action === 'prepare_reset' || body.action === 'cancel'
            ? 'Axon could not confirm the recovery step. A pending step expires after five minutes.'
            : 'Axon could not confirm the outcome. The change may have completed. Check the account and use another device with access to recovery before starting again.',
        )
        void accounts.refresh()
      }
      // Without a password, this step waits for a browser approval.
      const approvalHint =
        body.action === 'authenticate' && body.password === undefined
          ? window.setTimeout(() => {
              if (mounted.current) setApprovalSlow(true)
            }, APPROVAL_HINT_MS)
          : undefined
      try {
        const { data, error, response } = await api.POST(
          ENCRYPTION_RECOVERY_PATH,
          {
            params: { path: { account_id: accountId } },
            body,
            cache: 'no-store',
          },
        )
        if (!mounted.current) return
        if (data !== undefined) {
          if (data.data.status === 'cancelled') {
            close()
          } else {
            const receivedAt = Date.now()
            if (body.action === 'prepare_reset')
              setFlowRevision(body.backup_revision ?? null)
            setStep(data.data)
            setNow(receivedAt)
            setStepExpiresAt(
              data.data.status === 'complete'
                ? null
                : receivedAt + STEP_LIFETIME_MS,
            )
            if (data.data.status === 'complete') void accounts.refresh()
          }
          return
        }
        if (apiErrorCode(error) === 'recent_sign_in_required') {
          // Another sign-in would not help if one this recent did not. An older
          // one has simply expired.
          if (
            signedInAt.current !== null &&
            Date.now() - signedInAt.current < RECENT_SIGN_IN_MS
          ) {
            setProblem(
              'Axon still needs a recent sign-in. Sign out and sign back in, then start again.',
            )
          } else {
            // The server checks freshness before reading the command, including Cancel.
            // Keep the old session's reservation visible until its original expiry.
            setAxonSignIn(true)
          }
          return
        }
        const seconds = Number(response.headers.get('Retry-After'))
        if (
          (response.status === 409 || response.status === 503) &&
          Number.isFinite(seconds) &&
          seconds > 0
        ) {
          const wait = Math.min(Math.ceil(seconds), STEP_LIFETIME_MS / 1000)
          const receivedAt = Date.now()
          setNow(receivedAt)
          setRetryAt(receivedAt + wait * 1000)
          setProblem(
            response.status === 409
              ? 'An encryption recovery step is already waiting for input. Use the original window if it is still open.'
              : 'The account is busy.',
          )
          return
        }
        if (apiErrorCode(error) === 'backup_check_failed') {
          setStepExpiresAt(null)
          setStep(null)
          failCheck(
            'Axon could not check whether the room-key backups changed, so it stopped before resetting anything.',
          )
          return
        }
        if (response.status >= 500) {
          ambiguous()
          return
        }
        if (apiErrorCode(error) === 'backup_changed') {
          setStepExpiresAt(null)
          setStep(null)
          setProblem(
            'The room-key backups changed after Axon checked them, so Axon stopped before resetting anything.',
          )
          void checkBackups()
          return
        }
        setProblem(
          apiErrorCode(error) === 'approval_not_received'
            ? `Your homeserver received no approval for ${userId}, so nothing was changed. If you did approve it, that browser was probably signed in as another account. Sign in there as ${userId}, then start again.`
            : refusedMessage(response.status, error, body.action, mode),
        )
        // Setup can be refused even when the account's last snapshot shows
        // recovery off. Let the user ask the server to prepare a reset.
        if (mode === 'setup' && response.status === 409) {
          setCanReviewReset(
            [
              SECRET_STORAGE_EXISTS,
              IDENTITY_UNAVAILABLE,
              BACKUP_UNAVAILABLE,
            ].includes(apiErrorMessage(error)),
          )
        }
        setStepExpiresAt(null)
        setStep(null)
        clearCheck()
        if (
          response.status === 404 ||
          (mode === 'reset' &&
            (body.action === 'confirm_reset' ||
              body.action === 'authenticate') &&
            apiErrorMessage(error) === IDENTITY_UNAVAILABLE)
        )
          void accounts.refresh()
      } catch {
        if (mounted.current) ambiguous()
      } finally {
        window.clearTimeout(approvalHint)
        submitting.current = false
        if (mounted.current) {
          setBusy(false)
          setApprovalSlow(false)
        }
      }
    },
    [
      accountId,
      accounts,
      api,
      checkBackups,
      clearCheck,
      close,
      failCheck,
      mode,
      userId,
    ],
  )

  const review = useCallback(async () => {
    // A step being sent must not have its report replaced under it.
    if (submitting.current) return
    setProblem(null)
    // An older server has no backup check, and resets as it did before.
    if (!(await checkBackups()) && mounted.current)
      void send({ action: 'prepare_reset' })
  }, [checkBackups, send])

  const cancel = () => {
    if (submitting.current || step?.status === 'complete') return
    if (step === null || axonSignIn) close()
    else void send({ action: 'cancel', flow_id: step.flow_id })
  }
  useEffect(() => {
    if (!target.resumeAfterSignIn || resumed.current) return
    resumed.current = true
    signedInAt.current = Date.now()
    if (mode === 'reset') void review()
    else void send(initialRequest)
  }, [initialRequest, mode, review, send, target.resumeAfterSignIn])
  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        cancel()
      },
    },
    { whileTyping: true, capture: true },
  )

  const signInAgain = async () => {
    if (submitting.current || pendingFor > 0) return
    submitting.current = true
    setBusy(true)
    setProblem(null)
    let retryInitial = false
    try {
      const provider = oauth.sessionProvider.value
      await oauth.discoverProviders()
      if (!mounted.current) return
      if (
        provider === null ||
        !oauth.providers.value.some((entry) => entry.provider === provider)
      ) {
        setProblem(
          'Sign out and sign back in to Axon, then try again within ten minutes.',
        )
        return
      }
      const outcome = await oauth.startSignIn(provider, {
        returnTo: encryptionRecoverySettingsPath(accountId, mode),
      })
      if (!mounted.current) return
      if (outcome === 'signed-in') {
        retryInitial = true
        signedInAt.current = Date.now()
        setStepExpiresAt(null)
        setStep(null)
        setAxonSignIn(false)
      } else {
        close()
      }
    } catch (error) {
      if (mounted.current && !(error instanceof NativeSignInCancelled))
        setProblem('Could not start Axon sign-in. Try again.')
    } finally {
      submitting.current = false
      if (mounted.current) setBusy(false)
    }
    if (retryInitial && mounted.current) void send(initialRequest)
  }

  const oauthUrl =
    step?.status === 'oauth'
      ? safeApprovalUrl(step.approval_url, homeserverUrl)
      : null
  const wait = busy || retryAfter > 0

  return (
    <BodyPortal>
      <div
        ref={containerRef}
        class="overlay"
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
      >
        <div class="overlay-panel encryption-recovery-dialog">
          <div class="overlay-head">
            <h2 id={titleId} ref={heading} tabIndex={-1}>
              {step?.status === 'complete'
                ? 'Save your recovery key'
                : mode === 'setup'
                  ? 'Set up encryption recovery'
                  : 'Reset encryption recovery'}
            </h2>
            {step?.status !== 'complete' && (
              <button
                type="button"
                class="ghost"
                aria-disabled={busy}
                onClick={cancel}
              >
                Cancel
              </button>
            )}
          </div>
          <p class="muted">{userId}</p>
          {problem !== null && (
            <p class="error" role="alert">
              {problem}
            </p>
          )}
          {retryAfter > 0 && (
            <p role="timer">
              Try again in {retryAfter}{' '}
              {retryAfter === 1 ? 'second' : 'seconds'}.
            </p>
          )}
          {busy && (
            <p role="status">Working… Keep this window open for the result.</p>
          )}
          {approvalSlow && (
            <p role="status">
              This is taking longer than usual. If you approved as{' '}
              <strong>{userId}</strong>, Axon may still be finishing. If the
              approval page was signed in as another account, that account was
              approved instead. Sign in there as <strong>{userId}</strong> and
              approve again. Axon waits up to two minutes for the approval.
            </p>
          )}
          {axonSignIn ? (
            <>
              <p>
                {pendingFor > 0
                  ? 'Axon now requires a fresh sign-in. The current recovery step is still reserved and will expire automatically.'
                  : 'Sign in to Axon again to continue.'}
              </p>
              {pendingFor > 0 && (
                <p role="timer">
                  The recovery step expires in {pendingFor}{' '}
                  {pendingFor === 1 ? 'second' : 'seconds'}.
                </p>
              )}
              <button
                type="button"
                aria-disabled={busy || pendingFor > 0}
                onClick={() => void signInAgain()}
              >
                Sign in to Axon again
              </button>
            </>
          ) : step === null && check.status === 'checking' ? (
            <p role="status">
              Comparing the room-key backups on your homeserver with the keys
              Axon has. This can take a few minutes and changes nothing.
            </p>
          ) : step === null && check.status === 'importing' ? (
            <p role="status">
              Importing room keys from the backup. This can take several
              minutes, and continues if you close this window.
            </p>
          ) : step === null && check.status === 'failed' ? (
            <>
              <p role="alert">{check.message}</p>
              <div class="card-actions">
                <button
                  type="button"
                  aria-disabled={busy}
                  onClick={() => void review()}
                >
                  Check again
                </button>
                <button
                  type="button"
                  class="ghost"
                  aria-disabled={wait}
                  onClick={() => {
                    if (!wait) void send(initialRequest)
                  }}
                >
                  Continue without a check
                </button>
              </div>
            </>
          ) : step === null && check.status === 'ready' ? (
            <>
              {check.result !== null && (
                <p role="status">
                  Imported {check.result.imported}{' '}
                  {check.result.imported === 1 ? 'key' : 'keys'}.
                  {check.result.failed > 0 &&
                    ` Axon could not import ${check.result.failed}.`}
                </p>
              )}
              {check.importProblem !== null && (
                <p role="alert">{check.importProblem}</p>
              )}
              <BackupCoverageReport
                accountId={accountId}
                coverage={check.coverage}
              />
              <div class="card-actions">
                {check.coverage.can_import && (
                  <button
                    type="button"
                    aria-disabled={wait}
                    onClick={() => {
                      if (wait) return
                      setProblem(null)
                      void importKeys(check.coverage)
                    }}
                  >
                    Import keys to Axon
                  </button>
                )}
                {check.importProblem !== null && (
                  <button
                    type="button"
                    class="ghost"
                    aria-disabled={busy}
                    onClick={() => void review()}
                  >
                    Check again
                  </button>
                )}
                <button
                  type="button"
                  class={check.coverage.can_import ? 'ghost' : undefined}
                  aria-disabled={wait}
                  onClick={() => {
                    if (!wait) void send(initialRequest)
                  }}
                >
                  Continue to reset
                </button>
              </div>
            </>
          ) : step === null ? (
            <>
              {mode === 'setup' ? (
                <p>
                  Set up Matrix encryption recovery for this account. If you
                  already have a recovery key, use Recover keys on the account
                  card.
                </p>
              ) : (
                <>
                  <p>
                    Use this reset if you lost your encryption recovery key and
                    cannot recover your identity from another Matrix device. If
                    you still have a verified device for this Matrix account,
                    try Verify device on the account card first.
                  </p>
                  <p>
                    People who previously verified you or whose clients remember
                    your old identity may see that it changed. Depending on
                    their client and settings, they may need to accept your new
                    identity or verify you again before they can send you
                    encrypted messages.
                  </p>
                </>
              )}
              <button
                type="button"
                aria-disabled={wait}
                onClick={() => {
                  if (wait) return
                  if (mode === 'reset') void review()
                  else void send(initialRequest)
                }}
              >
                {mode === 'setup' ? 'Set up' : 'Review reset'}
              </button>
              {canReviewReset && (
                <button
                  type="button"
                  class="ghost"
                  onClick={() => {
                    setProblem(null)
                    setCanReviewReset(false)
                    setMode('reset')
                  }}
                >
                  Reset encryption recovery
                </button>
              )}
            </>
          ) : step.status === 'confirm_reset' ? (
            <>
              <p>
                Reset replaces this account’s Matrix signing identity and
                recovery key, and deletes its room-key backups from the
                homeserver. Encrypted history may become inaccessible if its
                keys only exist in those backups. Other devices may need to
                verify again.
              </p>
              {check.status === 'ready' && revision === flowRevision && (
                <p>
                  <strong>{coverageSummary(check.coverage)}</strong>
                </p>
              )}
              <button
                class="danger"
                type="button"
                aria-disabled={wait}
                onClick={() => {
                  if (!wait)
                    void send({
                      action: 'confirm_reset',
                      flow_id: step.flow_id,
                    })
                }}
              >
                Reset encryption recovery
              </button>
            </>
          ) : step.status === 'password' ? (
            <form
              onSubmit={(event) => {
                event.preventDefault()
                if (wait) return
                const form = event.currentTarget
                const password = new FormData(form).get('matrix-password')
                form.reset()
                if (typeof password === 'string' && password !== '')
                  void send({
                    action: 'authenticate',
                    flow_id: step.flow_id,
                    password,
                  })
              }}
            >
              <label>
                Matrix password
                <input
                  name="matrix-password"
                  type="password"
                  autoComplete="off"
                  required
                />
              </label>
              <button type="submit" aria-disabled={wait}>
                Authorize with Matrix password
              </button>
            </form>
          ) : step.status === 'oauth' ? (
            oauthUrl === null ? (
              <p role="alert">
                Axon returned an unsafe approval link. Cancel and contact your
                homeserver operator.
              </p>
            ) : (
              <>
                <p>
                  Open {new URL(oauthUrl).host} and approve the operation as{' '}
                  <strong>{userId}</strong>. Return here to continue.
                </p>
                <p class="muted">
                  The approval goes to whichever account that browser is signed
                  in as, and the page may not show which one. If you use more
                  than one account, check first.
                </p>
                <div class="card-actions">
                  {platform.openExternal === null ? (
                    <a
                      class="button-like"
                      href={oauthUrl}
                      target="_blank"
                      rel="noopener noreferrer"
                    >
                      Open approval page
                    </a>
                  ) : (
                    <button
                      type="button"
                      onClick={() => {
                        // Usable while Axon waits, to approve again.
                        void platform.openExternal?.(oauthUrl).catch(() => {
                          if (mounted.current)
                            setProblem(
                              'Could not open the homeserver approval page.',
                            )
                        })
                      }}
                    >
                      Open approval page
                    </button>
                  )}
                  <button
                    type="button"
                    aria-disabled={wait}
                    onClick={() => {
                      if (!wait)
                        void send({
                          action: 'authenticate',
                          flow_id: step.flow_id,
                        })
                    }}
                  >
                    Continue after approval
                  </button>
                </div>
              </>
            )
          ) : (
            <RecoveryKeyConfirmation
              recoveryKey={step.recovery_key}
              onDone={() => {
                close()
                // Sync may still have reported the old state on completion.
                void accounts.refresh()
              }}
            />
          )}
        </div>
      </div>
    </BodyPortal>
  )
}
