import type { ApiClient } from '../api/client'
import type { CustomEmoji } from '../emoji-packs'
import { useShortcuts } from '../shortcuts'
import { BodyPortal } from './BodyPortal'
import { ImagePackPicker } from './CustomEmojiPicker'
import { useModalFocus } from './use-modal-focus'

export interface StickerPickerOptions {
  api: ApiClient
  accountId: string
  roomId: string
  /**
   * `imagePacks.revision` for the account: completions read their packs again
   * when it changes. A function, so that only the composer renders again.
   */
  packRevision?: () => number
  onSelect: (image: CustomEmoji) => void
}

export function StickerPicker({
  accountId,
  roomId,
  onSelect,
  onClose,
  restoreTo,
}: StickerPickerOptions & {
  onClose: () => void
  restoreTo: () => HTMLElement | null
}) {
  const { containerRef } = useModalFocus<HTMLDivElement>({
    restoreTo,
    initialFocus: (): HTMLElement | null =>
      containerRef.current?.querySelector<HTMLInputElement>(
        'input[type="search"]',
      ) ?? null,
  })
  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        onClose()
      },
    },
    { whileTyping: true, capture: true },
  )
  return (
    <BodyPortal>
      <div
        class="overlay"
        role="dialog"
        aria-modal="true"
        aria-label="Sticker picker"
        ref={containerRef}
      >
        <div class="overlay-panel sticker-picker-panel">
          <div class="overlay-head">
            <h2>Stickers</h2>
            <button type="button" class="ghost" onClick={onClose}>
              Close
            </button>
          </div>
          <ImagePackPicker
            accountId={accountId}
            roomId={roomId}
            usage="sticker"
            onSelect={onSelect}
          />
        </div>
      </div>
    </BodyPortal>
  )
}
