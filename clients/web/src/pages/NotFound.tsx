import { appUrl } from '../app-base'

export function NotFound() {
  return (
    <div class="page">
      <h1>Not found</h1>
      <p>No page lives at this address.</p>
      <a href={appUrl('/')}>Back to rooms</a>
    </div>
  )
}
