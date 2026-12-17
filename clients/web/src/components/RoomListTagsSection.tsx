import { useServices } from '../services'
import { roomKey, roomPlacement, type RoomDto } from '../stores/room-list'

/**
 * Where the room sits in the room list: a favorite (`m.favourite`, ADR 0103)
 * or low priority (`m.lowpriority`). Favorite is the same write as the room
 * list's star and `/pin`, low priority the same as `/lowpriority`, and
 * turning one on turns the other off.
 */
export function RoomListTagsSection({ room }: { room: RoomDto }) {
  const { favourites, settings } = useServices()
  const key = roomKey(room)
  const placement = roomPlacement(room, settings.pinnedRooms.value)
  const favourite = placement === 'favourite'
  const lowPriority = placement === 'low_priority'
  const error = favourites.error.value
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
      </div>
      {error !== null && (
        <p class="error" role="alert">
          {error}
        </p>
      )}
    </section>
  )
}
