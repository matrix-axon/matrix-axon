/** Shared download glyph and touch target for attachment cards and lightboxes. */
export function MediaDownloadButton({
  onClick,
  downloading = false,
  label,
  className = '',
}: {
  /** Handed the button itself, so a share sheet can be anchored to it. */
  onClick: (button: HTMLButtonElement) => void
  downloading?: boolean
  label: string
  className?: string
}) {
  return (
    <button
      type="button"
      class={`ghost media-download-button ${className}`.trim()}
      aria-label={label}
      aria-busy={downloading}
      title={label}
      disabled={downloading}
      onClick={(event) => onClick(event.currentTarget)}
    >
      <span aria-hidden="true">{downloading ? '…' : '⤓'}</span>
    </button>
  )
}
