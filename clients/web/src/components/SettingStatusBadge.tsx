export function SettingStatusBadge({
  label,
  status,
}: {
  label: string
  status: 'On' | 'Off' | 'Incomplete' | 'Unknown'
}) {
  return (
    <span
      class={status === 'On' ? 'badge state-active' : 'badge'}
      role="status"
      aria-label={label}
    >
      {status}
    </span>
  )
}
