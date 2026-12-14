import type { NotificationRecovery } from './api/recovery'
import { createContext } from 'preact'
import { useContext } from 'preact/hooks'
import type { PinnedMessagesToggleProps } from './components/PinnedMessages'

export interface ShellActions {
  /** Only the current notification navigation owns retries for its target. */
  notificationRecovery?: NotificationRecovery & {
    followThread(url: string): void
  }
  jumpAction: (() => void) | null
  setJumpAction(action: (() => void) | null): void
  openUnreadThreads(): void
  roomTitle: string | null
  roomInfoAction: (() => void) | null
  setRoomChrome(
    title: string | null,
    action: (() => void) | null,
    pinned?: PinnedMessagesToggleProps | null,
  ): void
}

export const ShellActionsContext = createContext<ShellActions>({
  jumpAction: null,
  setJumpAction: () => {},
  openUnreadThreads: () => {},
  roomTitle: null,
  roomInfoAction: null,
  setRoomChrome: () => {},
})

export function useShellActions(): ShellActions {
  return useContext(ShellActionsContext)
}
