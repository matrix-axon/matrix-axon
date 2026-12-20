import { useEffect, useRef, useState } from 'preact/hooks'
import { useFileDrop } from '../media/use-file-drop'
import { RoomAvatar } from './RoomAvatar'
import { ViewableAvatar } from './ViewableAvatar'

/**
 * An avatar ceiling well below `MAX_UPLOAD_BYTES` (100 MiB). That cap is sized
 * for arbitrary media sends; an avatar is displayed at ~56px and many
 * people download it, so a multi-megabyte original is nobody's intent. The
 * bytes are sent unresized (matching media-send) — this only refuses the
 * absurd, it does not silently re-encode what the user chose.
 */
const MAX_AVATAR_BYTES = 8 * 1024 * 1024

/**
 * Validate a picked avatar before anything reaches the network. Both refusals
 * mirror a real server `400` observed against a live homeserver — "image
 * uploads must have an image/* content type" and "avatar upload must declare a
 * content type" — so this turns two round trips into an immediate message. A
 * file with no detectable type fails the same test, which is what makes the
 * second case unreachable from this client.
 */
function avatarFileError(file: File): string | null {
  if (!file.type.startsWith('image/')) {
    return file.type === ''
      ? 'That file has no detectable type. Choose an image file.'
      : `An avatar must be an image. That file is ${file.type}.`
  }
  if (file.size > MAX_AVATAR_BYTES) {
    return `That image is ${Math.round(file.size / (1024 * 1024))} MB. Choose one under 8 MB.`
  }
  return null
}

/**
 * The image on the clipboard, if there is one.
 *
 * `clipboardData.files` covers a file copied from a file manager; a
 * screenshot or an image copied from a web page arrives only as an *item*
 * with no entry in `files` on some engines, so both are checked. Returns
 * `null` for a text paste, which must be left alone to reach the field the
 * user was typing in.
 */
function imageFromClipboard(event: ClipboardEvent): File | null {
  const data = event.clipboardData
  if (data === null) {
    return null
  }
  for (const file of Array.from(data.files)) {
    if (file.type.startsWith('image/')) {
      return file
    }
  }
  for (const item of Array.from(data.items)) {
    if (item.kind === 'file' && item.type.startsWith('image/')) {
      const file = item.getAsFile()
      if (file !== null) {
        return file
      }
    }
  }
  return null
}

/**
 * Whether these bytes actually decode as an image.
 *
 * `file.type` is derived from the file's *extension*, not its content, so a
 * text file renamed to `.jpg` arrives as `image/jpeg` and passes every cheap
 * check — including the server's, which also only inspects the declared type
 * (verified against a live Axon: a 30-byte ASCII file uploads fine). Without
 * this the avatar is set to bytes no client can render, and every member sees
 * a broken image with nothing having reported an error.
 *
 * Decoding is the only check that looks at the bytes, and it covers every
 * format the browser itself can display — no per-format magic-number table to
 * keep in step with what `accept="image/*"` lets through.
 */
function decodeImage(url: string): Promise<boolean> {
  return new Promise((resolve) => {
    const image = new Image()
    image.onload = () =>
      resolve(image.naturalWidth > 0 && image.naturalHeight > 0)
    image.onerror = () => resolve(false)
    image.src = url
  })
}

export function useAvatarPicker(
  busy: boolean,
  setError: (error: string | null) => void,
) {
  // undefined leaves the saved avatar alone, null removes it.
  const [avatar, setAvatar] = useState<File | null | undefined>()
  const [preview, setPreview] = useState<string | null>(null)
  const [checking, setChecking] = useState(false)
  const pendingUrl = useRef<string | null>(null)
  const previewUrl = useRef<string | null>(null)

  useEffect(
    () => () => {
      if (pendingUrl.current !== null) URL.revokeObjectURL(pendingUrl.current)
      if (previewUrl.current !== null) URL.revokeObjectURL(previewUrl.current)
      pendingUrl.current = null
      previewUrl.current = null
    },
    [],
  )

  const showPreview = (url: string | null) => {
    if (previewUrl.current !== null) URL.revokeObjectURL(previewUrl.current)
    previewUrl.current = url
    setPreview(url)
  }

  const acceptFile = async (file: File) => {
    if (busy || pendingUrl.current !== null) return

    const invalid = avatarFileError(file)
    if (invalid !== null) {
      setError(invalid)
      return
    }
    setError(null)
    setChecking(true)
    const url = URL.createObjectURL(file)
    pendingUrl.current = url
    const readable = await decodeImage(url)
    if (pendingUrl.current !== url) return
    pendingUrl.current = null
    setChecking(false)
    if (!readable) {
      URL.revokeObjectURL(url)
      setError(
        `${file.name} is named like an image but its contents could not be ` +
          'read as one. It may be corrupt, or renamed from another format.',
      )
      return
    }
    setAvatar(file)
    showPreview(url)
    setError(null)
  }

  const { dragging, handlers: dropHandlers } = useFileDrop((files) => {
    const file = files[0]
    if (file !== undefined) void acceptFile(file)
  })

  const pasteAvatar = (event: ClipboardEvent) => {
    if (busy || checking) return
    const file = imageFromClipboard(event)
    if (file === null) return
    event.preventDefault()
    void acceptFile(file)
  }

  const remove = () => {
    setAvatar(null)
    showPreview(null)
    setError(null)
  }

  return {
    avatar,
    preview,
    checking,
    acceptFile,
    remove,
    dragging,
    dropHandlers,
    pasteAvatar,
  }
}

export function AvatarPicker({
  picker,
  accountId,
  mxcUrl,
  title,
  color,
  disabled,
  opensLightbox = false,
  retryNotFound = false,
}: {
  picker: ReturnType<typeof useAvatarPicker>
  accountId: string
  mxcUrl: string | null
  title: string
  color: number
  disabled: boolean
  opensLightbox?: boolean
  retryNotFound?: boolean
}) {
  const Avatar = opensLightbox ? ViewableAvatar : RoomAvatar
  const unavailable = disabled || picker.checking
  return (
    <div class="avatar-picker">
      <Avatar
        accountId={accountId}
        mxcUrl={picker.avatar === null ? null : mxcUrl}
        previewUrl={picker.preview}
        retryNotFound={retryNotFound}
        title={title}
        color={color}
      />
      <div class="avatar-picker-actions">
        <label class="button-like avatar-picker-file">
          {picker.checking ? 'Checking image…' : 'Change avatar…'}
          <input
            class="visually-hidden"
            type="file"
            accept="image/*"
            disabled={unavailable}
            onChange={(event) => {
              const file = event.currentTarget.files?.[0]
              event.currentTarget.value = ''
              if (file !== undefined) void picker.acceptFile(file)
            }}
          />
        </label>
        <button
          type="button"
          class="ghost"
          disabled={unavailable || (mxcUrl === null && picker.avatar == null)}
          onClick={picker.remove}
        >
          Remove avatar
        </button>
      </div>
    </div>
  )
}
