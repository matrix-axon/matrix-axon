import { afterEach, expect, it, vi } from 'vitest'
import { TIMELINE_EVENT, UNREAD_COUNTS_CHANGED } from './api/frames'
import { browserPlatform } from './platform'
import { memoryStorage } from './test/memory-storage'
import { FakeWebSocket } from './test/fake-socket'

let socket: FakeWebSocket | undefined
vi.mock('./api/ws', async (original) => ({
  ...(await original<typeof import('./api/ws')>()),
  openLiveSocket: () => {
    socket = new FakeWebSocket()
    return socket.asWebSocket()
  },
}))

const { createServices } = await import('./services')

const ACCT = '11111111-1111-1111-1111-111111111111'
const ROOM = '!room:server'
const T0 = Date.now()

const messageFrame = (originTs: number) =>
  JSON.stringify({
    type: TIMELINE_EVENT,
    account_id: ACCT,
    payload: {
      event_id: `$m-${originTs}`,
      account_id: ACCT,
      room_id: ROOM,
      sender: '@alice:server',
      origin_ts: originTs,
      arrival_order: originTs,
      type: 'm.room.message',
      body: 'hello',
      redacted: false,
      relates_to: null,
    },
  })

const countFrame = (notification: number) =>
  JSON.stringify({
    type: UNREAD_COUNTS_CHANGED,
    account_id: ACCT,
    payload: {
      room_id: ROOM,
      notification_count: notification,
      highlight_count: 0,
    },
  })

afterEach(() => {
  vi.restoreAllMocks()
  socket = undefined
})

// The notifier's own tests inject both readers. This one goes through
// `createServices`, so it fails if the setting is not passed to the
// notifier, or if the default visibility or focus read is wrong.
it('reads Notify while Axon is on screen from settings, document visibility and focus', async () => {
  const visibility = vi
    .spyOn(document, 'visibilityState', 'get')
    .mockReturnValue('visible')
  const focus = vi.spyOn(document, 'hasFocus').mockReturnValue(true)
  const notify = vi.fn(() => Promise.resolve())
  const fetch = ((input: RequestInfo | URL) => {
    const url = String(input instanceof Request ? input.url : input)
    const data = url.includes('/v1/accounts')
      ? [{ account_id: ACCT, user_id: '@me:server' }]
      : []
    return Promise.resolve(
      new Response(JSON.stringify({ data }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      }),
    )
  }) as typeof globalThis.fetch
  const services = createServices(
    memoryStorage({ 'axon.token': 'synthetic-review-token' }),
    memoryStorage(),
    {
      ...browserPlatform(),
      defaultApiBaseUrl: 'https://axon.example.com',
      fetch,
      notificationPermission: () => Promise.resolve('granted'),
      notify,
    },
  )
  try {
    await services.accounts.refresh()
    services.settings.messageNotifications.value = true
    services.live.start()
    socket!.emitOpen()

    const deliver = async (n: number) => {
      socket!.emitMessage(messageFrame(T0 + n * 1000))
      socket!.emitMessage(countFrame(n))
      // The post awaits the permission read, then calls notify.
      for (let i = 0; i < 5; i++) await Promise.resolve()
    }

    // The default: on screen still notifies.
    await deliver(1)
    await vi.waitFor(() => expect(notify).toHaveBeenCalledTimes(1))

    services.settings.notifyWhileVisible.value = false
    await deliver(2)
    expect(notify).toHaveBeenCalledTimes(1)

    // Another window has focus.
    focus.mockReturnValue(false)
    await deliver(3)
    await vi.waitFor(() => expect(notify).toHaveBeenCalledTimes(2))

    // Focused but hidden (minimized, another tab).
    focus.mockReturnValue(true)
    visibility.mockReturnValue('hidden')
    await deliver(4)
    await vi.waitFor(() => expect(notify).toHaveBeenCalledTimes(3))
  } finally {
    services.live.stop()
  }
})
