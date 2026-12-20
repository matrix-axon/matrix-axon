import { useEffect, useRef, useState } from 'preact/hooks'
import {
  apiErrorMessage,
  inBackground,
  type ApiClient,
} from '../../../api/client'
import { AvatarPicker, useAvatarPicker } from '../../../components/AvatarPicker'
import { roomAvatarColor } from '../../../components/RoomAvatar'
import { uploadFailureMessage } from '../../../media/media-service'
import { useServices } from '../../../services'

export async function readAccountProfile(
  api: ApiClient,
  accountId: string,
  userId: string,
  signal: AbortSignal,
) {
  const result = await api.GET(
    '/v1/accounts/{account_id}/users/{user_id}/profile',
    {
      params: { path: { account_id: accountId, user_id: userId } },
      signal,
    },
  )
  if (result.error !== undefined) {
    throw new Error(apiErrorMessage(result.error))
  }
  return result.data.data
}

interface EditorProps {
  accountId: string
  userId: string
  disabled: boolean
  onCancel: () => void
  onSaved: (avatarUploaded: boolean) => void
  onRefresh: (avatarPutStarted: boolean) => void
  retryAvatarMxc: string | null
  onSavingChange: (saving: boolean) => void
}

type Profile = Awaited<ReturnType<typeof readAccountProfile>>

export function AccountProfileEditor(props: EditorProps) {
  const { accountId, userId, onCancel } = props
  const { api } = useServices()
  const [profile, setProfile] = useState<Profile | null>(null)
  const [readError, setReadError] = useState<string | null>(null)
  const [attempt, setAttempt] = useState(0)

  useEffect(() => {
    // Read on opening so the form starts with the current homeserver values.
    const controller = new AbortController()
    void readAccountProfile(api, accountId, userId, controller.signal).then(
      (current) => {
        if (!controller.signal.aborted) setProfile(current)
      },
      (error: unknown) => {
        if (!controller.signal.aborted) {
          setReadError(
            error instanceof Error ? error.message : 'request failed',
          )
        }
      },
    )
    return () => controller.abort()
  }, [api, accountId, userId, attempt])

  if (profile === null) {
    return (
      <div class="account-profile-editor">
        {readError === null ? (
          <p role="status">Loading profile…</p>
        ) : (
          <p class="error" role="alert">
            Could not load profile. {readError}
          </p>
        )}
        <div class="dialog-actions">
          <button type="button" class="ghost" onClick={onCancel}>
            Cancel
          </button>
          {readError !== null && (
            <button
              type="button"
              onClick={() => {
                setReadError(null)
                setAttempt((current) => current + 1)
              }}
            >
              Retry
            </button>
          )}
        </div>
      </div>
    )
  }

  return <ProfileForm {...props} profile={profile} />
}

function ProfileForm({
  accountId,
  userId,
  profile,
  disabled,
  onCancel,
  onSaved,
  onRefresh,
  retryAvatarMxc,
  onSavingChange,
}: EditorProps & { profile: Profile }) {
  const { api, media } = useServices()
  const [savedName, setSavedName] = useState(profile.display_name ?? '')
  const [name, setName] = useState(savedName)
  const [error, setError] = useState<string | null>(null)
  const [saving, setSaving] = useState(false)
  const nameInput = useRef<HTMLInputElement>(null)
  const saveInFlight = useRef(false)
  const visible = useRef(true)
  const picker = useAvatarPicker(saving || disabled, setError)
  const mxcUrl = profile.avatar_url ?? null
  const nameChanged = name !== savedName
  const avatarChanged =
    picker.avatar !== undefined && (picker.avatar !== null || mxcUrl !== null)

  useEffect(() => {
    nameInput.current?.focus()
    return () => {
      visible.current = false
    }
  }, [])

  const save = async (event: Event) => {
    event.preventDefault()
    if (
      saveInFlight.current ||
      disabled ||
      picker.checking ||
      (!nameChanged && !avatarChanged)
    ) {
      return
    }

    saveInFlight.current = true
    setSaving(true)
    onSavingChange(true)
    setError(null)
    const params = { path: { account_id: accountId } }
    let field = 'display name'
    let nameSaved = false
    let avatarPutStarted = false
    try {
      // The homeserver can propagate both values to room memberships. Keep
      // the writes in order and advance the baseline as each one succeeds.
      if (nameChanged) {
        const { error } = await api.PUT(
          '/v1/accounts/{account_id}/profile/display_name',
          { params, body: { display_name: name } },
        )
        if (error !== undefined) throw new Error(apiErrorMessage(error))
        nameSaved = true
        if (visible.current) setSavedName(name)
      }
      field = 'avatar'
      if (avatarChanged && picker.avatar === null) {
        const { error } = await api.DELETE(
          '/v1/accounts/{account_id}/profile/avatar',
          { params },
        )
        if (error !== undefined) throw new Error(apiErrorMessage(error))
      } else if (picker.avatar) {
        const staged = await media.upload(accountId, picker.avatar)
        if (!staged.ok) throw new Error(uploadFailureMessage(staged.error))
        let consumed = false
        try {
          avatarPutStarted = true
          const { error } = await api.PUT(
            '/v1/accounts/{account_id}/profile/avatar',
            { params, body: { upload_id: staged.uploadId } },
          )
          if (error !== undefined) throw new Error(apiErrorMessage(error))
          consumed = true
        } finally {
          if (!consumed) {
            inBackground(
              api.DELETE(
                '/v1/accounts/{account_id}/media/uploads/{upload_id}',
                {
                  params: {
                    path: { account_id: accountId, upload_id: staged.uploadId },
                  },
                },
              ),
            )
          }
        }
      }

      if (visible.current) onSaved(avatarPutStarted)
    } catch (error: unknown) {
      if (visible.current) {
        // A write can still land after an upstream timeout. Refresh the card
        // while preserving the draft. A new avatar may still be syncing.
        onRefresh(avatarPutStarted)
        const message =
          error instanceof Error ? error.message : 'request failed'
        setError(
          `${nameSaved ? 'Display name saved. ' : ''}Could not save ${field}. ${message}`,
        )
      }
    } finally {
      saveInFlight.current = false
      onSavingChange(false)
      if (visible.current) setSaving(false)
    }
  }

  const unavailable = disabled || saving
  return (
    <form
      class="account-profile-editor"
      aria-label={`Edit profile for ${userId}`}
      aria-busy={saving}
      onSubmit={(event) => void save(event)}
      onPaste={picker.pasteAvatar}
      {...picker.dropHandlers}
    >
      {picker.dragging && (
        <div class="drop-overlay" aria-hidden="true">
          <p>Drop to set the avatar</p>
        </div>
      )}
      <label>
        Display name
        <input
          ref={nameInput}
          type="text"
          value={name}
          placeholder="No display name"
          disabled={unavailable}
          onInput={(event) => {
            setName(event.currentTarget.value)
            setError(null)
          }}
        />
      </label>
      <AvatarPicker
        opensLightbox
        picker={picker}
        accountId={accountId}
        mxcUrl={mxcUrl}
        retryNotFound={mxcUrl !== null && mxcUrl === retryAvatarMxc}
        title={name || userId}
        color={roomAvatarColor(accountId)}
        disabled={unavailable}
      />
      {error !== null && (
        <p class="error" role="alert">
          {error}
        </p>
      )}
      <div class="dialog-actions">
        <button
          type="button"
          class="ghost"
          disabled={saving}
          onClick={onCancel}
        >
          Cancel
        </button>
        <button
          type="submit"
          disabled={
            unavailable || picker.checking || (!nameChanged && !avatarChanged)
          }
        >
          {saving ? 'Saving…' : 'Save profile'}
        </button>
      </div>
    </form>
  )
}
