import type { ComponentProps } from 'preact'
import { useEffect, useRef, useState } from 'preact/hooks'
import { Lightbox, LightboxImage, LightboxPicture } from './Lightbox'
import { RoomAvatar } from './RoomAvatar'

export function ViewableAvatar(props: ComponentProps<typeof RoomAvatar>) {
  const { accountId, mxcUrl, previewUrl, title } = props
  const source = previewUrl ?? mxcUrl
  const [viewing, setViewing] = useState<string | null>(null)
  const opener = useRef<HTMLButtonElement>(null)
  const label = `${title} avatar`
  const avatar = <RoomAvatar {...props} />

  useEffect(() => {
    setViewing((current) => (current === source ? current : null))
  }, [source])

  // The initial in a card with no photo has no full-size image.
  if (source === null) return avatar

  return (
    <>
      <button
        ref={opener}
        type="button"
        class="avatar-view-button"
        aria-label={`View the ${label} at full size`}
        aria-haspopup="dialog"
        onClick={() => setViewing(source)}
      >
        {avatar}
      </button>
      {viewing === source && (
        <Lightbox
          label={label}
          caption={null}
          onClose={() => setViewing(null)}
          restoreTo={() => opener.current}
        >
          {previewUrl != null ? (
            <div tabindex={0} class="lightbox-image">
              <LightboxPicture url={previewUrl} alt={label} />
            </div>
          ) : (
            <LightboxImage
              accountId={accountId}
              retryNotFound={props.retryNotFound}
              media={{
                kind: 'image',
                url: source,
                thumbnailUrl: null,
                filename: label,
                caption: null,
                encrypted: false,
              }}
            />
          )}
        </Lightbox>
      )}
    </>
  )
}
