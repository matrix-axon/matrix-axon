import { roomNotificationGlyph, type RoomDto } from '../stores/room-list'

const GLYPH_LABEL = {
  mute: 'Muted',
  mentions: 'Mentions and keywords only',
} as const

/**
 * A muted or mentions-only room's glyph on its room-list row (ADR 0145 § 5),
 * or nothing. Labelled for screen readers and with a tooltip, since a bell
 * with a stroke through it reads differently to different people.
 */
export function RoomNotificationGlyph({
  room,
}: {
  room: Pick<RoomDto, 'notification_mode'>
}) {
  const glyph = roomNotificationGlyph(room)
  if (glyph === null) return null
  const label = GLYPH_LABEL[glyph]
  return (
    <span
      class={`room-notification-glyph ${glyph}`}
      role="img"
      aria-label={label}
      title={label}
    >
      <svg
        viewBox="0 0 24 24"
        fill="none"
        stroke="currentColor"
        stroke-width="2"
        stroke-linecap="round"
        stroke-linejoin="round"
        aria-hidden="true"
        focusable="false"
      >
        {glyph === 'mute' ? (
          <>
            {/* The settings menu's bell, struck through. */}
            <path d="M6 16v-5a6 6 0 1 1 12 0v5l2 2H4l2-2Z" />
            <path d="M10 20a2 2 0 0 0 4 0" />
            <path d="M3 3l18 18" />
          </>
        ) : (
          <>
            {/* An at sign: a ring, and a tail that wraps round it. */}
            <circle cx="12" cy="12" r="4" />
            <path d="M16 8v5a3 3 0 0 0 6 0v-1a10 10 0 1 0-4 8" />
          </>
        )}
      </svg>
    </span>
  )
}
