import { useState } from 'preact/hooks'
import { useServices } from '../services'
import {
  isLikelyDm,
  roomKey,
  roomPlacement,
  type RoomDto,
} from '../stores/room-list'

/** A direct-message write in flight or failed, for one room. */
interface DirectWrite {
  key: string
  /** The value being written, shown while it is. */
  target: boolean
  saving: boolean
  error: string | null
}

/**
 * Where the room sits in the room list: a favorite (`m.favourite`, ADR 0103)
 * or low priority (`m.lowpriority`), and whether it is a direct message
 * (`m.direct`). Favorite is the same write as the room list's star and
 * `/pin`, low priority the same as `/lowpriority`, and turning one on turns
 * the other off. Direct message is the same write as `/direct`.
 */
export function RoomListTagsSection({ room }: { room: RoomDto }) {
  const { favourites, rooms, settings } = useServices()
  const key = roomKey(room)
  const placement = roomPlacement(room, settings.pinnedRooms.value)
  const favourite = placement === 'favourite'
  const lowPriority = placement === 'low_priority'
  const error = favourites.error.value
  const direct = isLikelyDm(room)
  const [directWrite, setDirectWrite] = useState<DirectWrite | null>(null)
  // The panel stays mounted across a room switch, so a write for the room
  // shown before is not this room's.
  const write = directWrite?.key === key ? directWrite : null

  async function toggleDirect() {
    const target = !direct
    setDirectWrite({ key, target, saving: true, error: null })
    const result = await rooms.setDirect(room.account_id, room.room_id, target)
    // A later write for this room, or the panel moving on, owns the state.
    setDirectWrite((latest) =>
      latest?.key === key && latest.saving
        ? result.ok
          ? null
          : { key, target, saving: false, error: result.message }
        : latest,
    )
  }
  return (
    <section class="room-info-section" aria-labelledby="room-info-room-list">
      <h3 id="room-info-room-list">Room list</h3>
      <div class="settings-radio-list">
        <div>
          <label class="setting-row">
            <input
              type="checkbox"
              checked={favourite}
              aria-describedby="room-info-favorite-detail"
              onChange={() => {
                if (favourite) favourites.unpin(key)
                else favourites.pin(key)
              }}
            />
            Favorite
          </label>
          <p id="room-info-favorite-detail" class="muted setting-detail">
            Keep this room with your favorites at the top of the list.
          </p>
        </div>
        <div>
          <label class="setting-row">
            <input
              type="checkbox"
              checked={lowPriority}
              aria-describedby="room-info-low-priority-detail"
              onChange={() => favourites.setLowPriority(key, !lowPriority)}
            />
            Low priority
          </label>
          <p id="room-info-low-priority-detail" class="muted setting-detail">
            Move this room below the rest of the list.
          </p>
        </div>
        <div>
          <label class="setting-row">
            <input
              type="checkbox"
              checked={write?.saving === true ? write.target : direct}
              disabled={write?.saving === true}
              aria-describedby="room-info-direct-detail"
              onChange={() => void toggleDirect()}
            />
            Direct message
          </label>
          <p id="room-info-direct-detail" class="muted setting-detail">
            List this room with your DMs (only affects your view).
          </p>
        </div>
      </div>
      {error !== null && (
        <p class="error" role="alert">
          {error}
        </p>
      )}
      {write?.saving === true && (
        <p class="room-info-status" role="status">
          Saving…
        </p>
      )}
      {write !== null && write.error !== null && (
        <p class="error" role="alert">
          {write.error}
        </p>
      )}
    </section>
  )
}
