import type { Signal } from '@preact/signals'
import type { AppServices } from '../services'
import type { NewPollScope } from '../stores/new-polls'
import type { ComposerAction } from './use-message-composer'

/** Why a new poll cannot be started: there is one draft for each composer. */
export const POLL_STILL_SENDING =
  'Your last poll is still being sent. Try again in a moment.'

/**
 * What a composer's poll button does, or `undefined` for no button: the server
 * takes no polls or has not said so, or the composer is editing a message. A
 * reply in progress becomes the poll's. `error` is where the composer's own
 * problems are shown.
 */
export function newPollOpener(
  { newPolls, capabilities }: Pick<AppServices, 'newPolls' | 'capabilities'>,
  scope: NewPollScope,
  action: ComposerAction | null,
  error: Signal<string | null>,
): (() => void) | undefined {
  if (capabilities.polls.value !== true || action?.kind === 'edit') return
  return () => {
    if (!newPolls.start(scope, { replyTo: action?.event.event_id }))
      error.value = POLL_STILL_SENDING
  }
}
