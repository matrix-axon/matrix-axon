import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import { afterAll, afterEach, beforeAll, expect, it } from 'vitest'
import { POLL_ACCOUNT, POLL_ROOM } from '../test/polls'
import { TEST_BASE_URL, testServices } from '../test/services'

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => server.resetHandlers())
afterAll(() => server.close())

function make() {
  const levels: { own_level: number | string; redact: number } = {
    own_level: 0,
    redact: 50,
  }
  const state = { reads: 0, up: true }
  server.use(
    http.get(`${TEST_BASE_URL}/v1/accounts/:a/rooms/:r/power_levels`, () => {
      state.reads += 1
      return state.up
        ? HttpResponse.json({ data: levels })
        : HttpResponse.json({ error: { code: 'x' } }, { status: 503 })
    }),
  )
  const services = testServices({ token: 't' })
  const { redactPower } = services
  return {
    services,
    levels,
    state,
    redactPower,
    ensure: () => redactPower.ensure(POLL_ACCOUNT, POLL_ROOM),
    may: () => redactPower.mayRedactOthers(POLL_ACCOUNT, POLL_ROOM),
  }
}

it('compares the account’s level with the room’s, read once', async () => {
  const { ensure, may, state } = make()
  expect(may()).toBeNull()
  ensure()
  ensure()
  await expect.poll(may).toBe(false)
  ensure()
  expect(state.reads).toBe(1)
})

it('takes the level itself, and a creator’s infinite one', async () => {
  const exact = make()
  exact.levels.own_level = 50
  exact.ensure()
  await expect.poll(exact.may).toBe(true)

  const creator = make()
  creator.levels.own_level = 'infinite'
  creator.ensure()
  await expect.poll(creator.may).toBe(true)
})

it('reads again when the room’s power levels change', async () => {
  const { services, ensure, may, levels, state } = make()
  services.live.start()
  await expect.poll(() => services.sockets.length).toBe(1)
  services.sockets[0].emitOpen()
  ensure()
  await expect.poll(may).toBe(false)
  const change = (room_id: string) =>
    services.sockets[0].emitMessage(
      JSON.stringify({
        type: 'timeline.event',
        account_id: POLL_ACCOUNT,
        payload: {
          account_id: POLL_ACCOUNT,
          room_id,
          event_id: '$levels',
          sender: '@admin:hs',
          type: 'm.room.power_levels',
          state_key: '',
          origin_ts: 1,
          arrival_order: 1,
          content: {},
        },
      }),
    )
  levels.own_level = 100
  change('!elsewhere:hs')
  change(POLL_ROOM)
  await expect.poll(may).toBe(true)
  expect(state.reads).toBe(2)
  services.live.stop()
})

it('asks again after a failure', async () => {
  const { ensure, may, levels, state } = make()
  state.up = false
  ensure()
  await expect.poll(() => state.reads).toBe(1)
  levels.own_level = 50
  state.up = true
  await expect
    .poll(() => {
      ensure()
      return may()
    })
    .toBe(true)
})
