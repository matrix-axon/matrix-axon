import { useEffect, useRef, useState } from 'preact/hooks'
import { inBackground } from '../api/client'
import { useServices } from '../services'
import type { RoomDto } from '../stores/room-list'
import type { RoomSettingsResult } from '../stores/rooms'
import { AvatarPicker, useAvatarPicker } from './AvatarPicker'

export interface RoomSettingsFormProps {
  accountId: string
  roomId: string
  room: RoomDto | undefined
  displayTitle: string
  avatarMxc: string | null
  avatarColor: number
  /** Closes edit mode. `status` is the sentence to show in the panel. */
  onDone: (status: string | null) => void
  /** Reports whether anything is unsaved, so Close can confirm before discarding. */
  onDirtyChange: (dirty: boolean) => void
  /** Cancel pressed with unsaved changes — the panel confirms, then unmounts. */
  onRequestCancel: () => void
  /** An image chosen elsewhere (the avatar viewer) for this form to validate. */
  initialAvatar?: File | null
  /** Called once `initialAvatar` has been consumed, so it is not re-applied. */
  onAvatarTaken?: () => void
  /** True when the panel is displaying a DM peer's picture in place of one. */
  peerAvatarShown?: boolean
  /**
   * Whether a save is in flight. The panel uses it to stop offering "Discard
   * changes" — once the requests are out, the changes are not unsaved, and a
   * discard prompt would be describing something that is already happening.
   */
  onSavingChange?: (saving: boolean) => void
}

/**
 * The form is only reachable once `room` has loaded — the edit gate derives
 * `ownUserId` from it — so the `undefined` fallbacks here are defensive, not a
 * path that would silently clear a field the user never saw.
 */
export function currentName(room: RoomDto | undefined): string {
  return room?.name ?? ''
}

export function currentTopic(room: RoomDto | undefined): string {
  return room?.topic ?? ''
}

export function RoomSettingsForm({
  accountId,
  roomId,
  room,
  displayTitle,
  avatarMxc,
  avatarColor,
  onDone,
  onDirtyChange,
  onRequestCancel,
  initialAvatar = null,
  onAvatarTaken,
  onSavingChange,
  peerAvatarShown = false,
}: RoomSettingsFormProps) {
  const { rooms, media } = useServices()
  /**
   * The room's name and topic as they were when this editor opened.
   *
   * Dirtiness is measured against this, never against the live `room` prop:
   * that prop keeps updating while the editor is open (a rename from another
   * client arrives over the socket and `noteTimelineEvent` patches it in).
   * Compared against the live value, a field the user never touched would
   * turn "dirty" the moment someone else changed it, and Save would write the
   * stale value back — silently reverting their change.
   */
  const [baseline] = useState(() => ({
    name: currentName(room),
    topic: currentTopic(room),
  }))
  const [draft, setDraft] = useState(baseline)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const picker = useAvatarPicker(busy, setError)

  /**
   * False once this form has gone away. A save is several awaits long, and
   * the panel keeps one instance per room: without this, a save started for
   * room A that lands after the user has switched to room B and started
   * editing would call the panel's `onDone` and wipe B's draft. The requests
   * themselves are still allowed to finish — they are A's, and correct.
   */
  const alive = useRef(true)
  useEffect(
    () => () => {
      alive.current = false
    },
    [],
  )

  const nameDirty = draft.name !== baseline.name
  const topicDirty = draft.topic !== baseline.topic
  const avatarDirty = picker.avatar !== undefined
  const dirty = nameDirty || topicDirty || avatarDirty

  // Derived from the draft rather than pushed from each edit site: the avatar
  // path now sets the draft *after* an await, where the `draft` captured by
  // the handler's closure may already be stale.
  useEffect(() => {
    onDirtyChange(dirty)
  }, [dirty, onDirtyChange])

  const update = (patch: Partial<typeof draft>) => {
    setDraft((current) => ({ ...current, ...patch }))
    setError(null)
  }

  // A file picked in the avatar viewer arrives here rather than being written
  // from there, so it goes through exactly the same decode and size checks as
  // one chosen with this form's own picker, and lands as a preview awaiting
  // Save rather than as an immediate write.
  const taken = useRef(false)
  useEffect(() => {
    if (initialAvatar === null || taken.current) {
      return
    }
    taken.current = true
    void picker.acceptFile(initialAvatar).then(() => onAvatarTaken?.())
    // `picker.acceptFile` is recreated every render; this must run once per handoff.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [initialAvatar])

  const cancel = () => {
    if (dirty) {
      // The panel owns the confirm, so one dialog serves both this and Close.
      onRequestCancel()
      return
    }
    onDone(null)
  }

  const save = async (event: Event) => {
    event.preventDefault()
    if (busy || picker.checking) {
      return
    }
    if (!dirty) {
      cancel()
      return
    }
    setBusy(true)
    onSavingChange?.(true)
    setError(null)
    const saved: string[] = []
    const failed: string[] = []
    const note = (label: string, result: RoomSettingsResult): void => {
      if (result.ok) {
        saved.push(label)
        return
      }
      failed.push(
        result.code === 'forbidden'
          ? `${label} (you are not allowed to change it in this room)`
          : `${label} (${result.message})`,
      )
    }

    if (nameDirty) {
      note('name', await rooms.setRoomName(accountId, roomId, draft.name))
    }
    if (topicDirty) {
      note('topic', await rooms.setRoomTopic(accountId, roomId, draft.topic))
    }
    if (picker.avatar === null) {
      note('avatar', await rooms.removeRoomAvatar(accountId, roomId))
    } else if (picker.avatar !== undefined) {
      const staged = await media.upload(accountId, picker.avatar)
      if (staged.ok) {
        note(
          'avatar',
          await rooms.setRoomAvatar(accountId, roomId, staged.uploadId),
        )
      } else {
        failed.push('avatar (the image could not be uploaded)')
      }
    }
    // Both of these run whether or not this form still exists.
    //
    // The saving flag is the parent's, and the parent outlives the form: left
    // stuck `true` by an unmount it would disable the discard confirmation
    // for whatever room the user moved on to, silently dropping *that* room's
    // edit.
    //
    // The refresh is the socket-down fallback — without it a save that landed
    // while the socket was down shows nothing until an unrelated refresh
    // happens by. The writes succeeded regardless of who is still on screen,
    // so the room list should reflect them either way.
    onSavingChange?.(false)
    if (saved.length > 0) {
      // The authoritative update normally arrives as an `m.room.*` live frame
      // that `rooms.noteTimelineEvent` patches in; this only covers its
      // absence. Fire-and-forget: the form's own result does not depend on it.
      inBackground(rooms.refresh())
    }

    if (!alive.current) {
      // This form is gone — the user switched rooms, or closed the panel.
      // Only the *local* UI update is dropped: reporting an outcome into a
      // form that no longer exists, or onto whatever replaced it.
      return
    }
    setBusy(false)

    if (failed.length > 0) {
      // Partial success is reported as partial, never as success: some of
      // these writes may well have landed.
      const parts = [
        saved.length > 0 ? `Saved ${formatList(saved)}.` : null,
        `Could not save ${formatList(failed)}.`,
      ].filter((part): part is string => part !== null)
      setError(parts.join(' '))
      return
    }
    onDone(`Saved ${formatList(saved)}.`)
  }

  return (
    <form
      class="room-settings-form"
      onSubmit={(event) => void save(event)}
      onPaste={picker.pasteAvatar}
      {...picker.dropHandlers}
    >
      {picker.dragging && (
        <div class="drop-overlay" aria-hidden="true">
          <p>Drop to set the avatar</p>
        </div>
      )}
      <AvatarPicker
        picker={picker}
        accountId={accountId}
        mxcUrl={avatarMxc}
        title={displayTitle}
        color={avatarColor}
        disabled={busy}
      />

      <label>
        Name
        <input
          type="text"
          value={draft.name}
          placeholder="No name"
          disabled={busy}
          onInput={(event) => update({ name: event.currentTarget.value })}
        />
      </label>
      <label>
        Topic
        <textarea
          rows={3}
          value={draft.topic}
          placeholder="No topic"
          disabled={busy}
          onInput={(event) => update({ topic: event.currentTarget.value })}
        />
      </label>
      {peerAvatarShown && (
        // Without this the avatar appears to vanish on opening the editor: the
        // panel shows the other member's picture for a DM with no room avatar,
        // and this form only ever shows the room's own.
        <p class="room-settings-hint muted">
          This conversation shows the other member&rsquo;s picture. Setting an
          avatar here replaces it for everyone in the room.
        </p>
      )}
      <p class="room-settings-hint muted">
        Drop or paste an image to set the avatar. Clearing a field removes it
        for everyone in the room.
      </p>

      {error !== null && (
        <p class="error" role="alert">
          {error}
        </p>
      )}

      <div class="dialog-actions">
        <button
          type="button"
          class="ghost"
          disabled={busy || picker.checking}
          onClick={cancel}
        >
          Cancel
        </button>
        <button type="submit" disabled={busy || picker.checking || !dirty}>
          {busy ? 'Saving…' : 'Save'}
        </button>
      </div>
    </form>
  )
}

function formatList(parts: readonly string[]): string {
  if (parts.length <= 2) {
    return parts.join(' and ')
  }
  return `${parts.slice(0, -1).join(', ')}, and ${parts[parts.length - 1]}`
}
