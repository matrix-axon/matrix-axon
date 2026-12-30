import type { AppServices } from '../services'
import type { NewPollScope } from '../stores/new-polls'
import type { ComposerAction } from './use-message-composer'

/**
 * What a composer's poll button does, or `undefined` for no button: the server
 * takes no polls or has not said so, or the composer is editing a message. A
 * reply in progress becomes the poll's.
 */
export function newPollOpener(
  { newPolls, capabilities }: Pick<AppServices, 'newPolls' | 'capabilities'>,
  scope: NewPollScope,
  action: ComposerAction | null,
): (() => void) | undefined {
  if (capabilities.polls.value !== true || action?.kind === 'edit') return
  return () => {
    newPolls.start(scope, { replyTo: action?.event.event_id })
  }
}
