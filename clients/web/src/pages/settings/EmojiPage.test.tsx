import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from '@testing-library/preact'
import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import { afterAll, afterEach, beforeAll, expect, it } from 'vitest'
import { ServicesContext } from '../../services'
import type { ImagePack, ImagePackList } from '../../stores/image-packs'
import { TEST_BASE_URL, testServices } from '../../test/services'
import { EmojiPage } from './EmojiPage'

const ALICE = '6b53f7f0-0000-4000-8000-000000000001'
const BOB = '6b53f7f0-0000-4000-8000-000000000002'
const V1 = `${TEST_BASE_URL}/v1`
const MINE = '!mine:hs'
const CATS = '!cats:hs'
const THEIRS = '!theirs:hs'

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  cleanup()
  server.resetHandlers()
})
afterAll(() => server.close())

function pack(change: Partial<ImagePack>): ImagePack {
  return {
    room_id: CATS,
    state_key: '',
    event_id: '$pack',
    event_type: 'm.room.image_pack',
    display_name: null,
    avatar_url: null,
    attribution: null,
    usage: ['emoticon', 'sticker'],
    image_count: 2,
    images: null,
    unusable_shortcodes: [],
    own: false,
    enabled: false,
    can_edit: false,
    partial: false,
    ...change,
  }
}

function room(roomId: string, name: string, room_type: string | null = null) {
  return {
    account_id: ALICE,
    account_user_id: '@alice:hs',
    room_id: roomId,
    name,
    room_type,
    last_activity_ts: 1,
    notification_count: 0,
    highlight_count: 0,
    is_direct: false,
  }
}

const PACK_ROOM = 'com.beeper.image_pack'
const ROOMS = [
  room(CATS, 'Cat lovers'),
  room(MINE, 'My emoji and stickers', PACK_ROOM),
  room(THEIRS, 'Blob packs', PACK_ROOM),
]
const PACKS: ImagePack[] = [
  pack({
    room_id: null,
    state_key: null,
    event_type: 'im.ponies.user_emotes',
  }),
  pack({
    state_key: 'b',
    display_name: 'Cat emoji',
    usage: ['emoticon'],
    image_count: 1,
  }),
  pack({
    room_id: MINE,
    state_key: 'uuid',
    display_name: 'Holiday',
    own: true,
    enabled: true,
    usage: ['sticker'],
  }),
  pack({ room_id: THEIRS, display_name: 'Blobs', partial: true }),
]

/** The page for these accounts, on a server that keeps what is switched. */
async function page({
  accounts = [[ALICE, '@alice:hs']],
  packs = PACKS,
  unavailable = [],
  rooms = ROOMS,
  capability = true,
  partial = false,
}: {
  accounts?: Array<[string, string]>
  packs?: ImagePack[]
  unavailable?: ImagePackList['unavailable']
  rooms?: ReturnType<typeof room>[]
  capability?: boolean | null
  partial?: boolean
} = {}) {
  const served: {
    rooms: typeof rooms
    packs: ImagePack[]
    unavailable: ImagePackList['unavailable']
    /** Who made each room, or `null` for a server that fails to say. */
    creators: Record<string, string> | null
  } = {
    rooms,
    packs,
    unavailable,
    creators: { [MINE]: '@alice:hs', [THEIRS]: '@blob:hs' },
  }
  const reads: string[] = []
  const writes: unknown[] = []
  const left: string[] = []
  server.use(
    http.get(`${V1}/capabilities`, () =>
      capability === null
        ? new HttpResponse(null, { status: 503 })
        : HttpResponse.json({ data: { image_pack_management: capability } }),
    ),
    http.get(`${V1}/accounts`, () =>
      HttpResponse.json({
        data: accounts.map(([account_id, user_id]) => ({
          account_id,
          user_id,
          state: 'active',
          sync_state: 'live',
        })),
      }),
    ),
    http.get(
      `${V1}/accounts/:account/rooms/:room/metadata`,
      ({ params: { room } }) =>
        served.creators === null
          ? new HttpResponse(null, { status: 503 })
          : HttpResponse.json({
              data: {
                creation: {
                  status: 'available',
                  invalid_fields: [],
                  sender: served.creators[String(room)] ?? null,
                },
              },
            }),
    ),
    http.get(
      `${V1}/accounts/:account/users/:user/profile`,
      ({ params: { user } }) =>
        user === '@alice:hs'
          ? HttpResponse.json({
              data: { user_id: user, display_name: 'Alice', avatar_url: null },
            })
          : HttpResponse.json(
              { error: { code: 'not_found', message: 'no profile' } },
              { status: 404 },
            ),
    ),
    http.get(`${V1}/rooms`, () => HttpResponse.json({ data: served.rooms })),
    http.get(`${V1}/accounts/:account/image-packs`, ({ params }) => {
      reads.push(String(params.account))
      return HttpResponse.json({
        data: {
          packs: params.account === ALICE ? served.packs : [],
          unavailable: params.account === ALICE ? served.unavailable : [],
          partial,
        },
      })
    }),
    http.put(
      `${V1}/accounts/:account/image-packs/enabled`,
      async ({ request }) => {
        const body = (await request.json()) as {
          room_id: string
          state_key: string
          enabled: boolean
        }
        writes.push(body)
        const named = (each: {
          room_id?: string | null
          state_key?: string | null
        }) => each.room_id === body.room_id && each.state_key === body.state_key
        served.packs = served.packs.map((each) =>
          named(each) ? { ...each, enabled: body.enabled } : each,
        )
        served.unavailable = served.unavailable.filter((each) => !named(each))
        return HttpResponse.json({ data: {} })
      },
    ),
    http.get(`${V1}/accounts/:account/rooms/:room/members`, () =>
      HttpResponse.json({
        data: [
          { user_id: '@alice:hs', membership: 'join' },
          { user_id: '@zoe:hs', membership: 'join' },
        ],
      }),
    ),
    http.post(`${V1}/accounts/:account/rooms/:room/leave`, ({ params }) => {
      left.push(String(params.room))
      served.rooms = served.rooms.filter((each) => each.room_id !== params.room)
      served.packs = served.packs.filter((each) => each.room_id !== params.room)
      return HttpResponse.json({ data: {} })
    }),
  )
  const services = testServices()
  await services.accounts.refresh()
  await services.rooms.refresh()
  const view = render(
    <ServicesContext.Provider value={services}>
      <EmojiPage />
    </ServicesContext.Provider>,
  )
  return { ...view, services, served, reads, writes, left }
}

/** What a checkbox is called, and whether it is checked. */
function boxes() {
  return screen.getAllByRole<HTMLInputElement>('checkbox').map((box) => [
    box
      .getAttribute('aria-labelledby')!
      .split(' ')
      .map((id) => document.getElementById(id)!.textContent)
      .join(' '),
    box.indeterminate ? 'some' : box.checked,
  ])
}

it('lists own packs first, then packs by room, in one column of checkboxes', async () => {
  await page()
  expect(
    await screen.findByRole('checkbox', { name: 'Use in all rooms Holiday' }),
  ).toBeTruthy()
  expect(
    screen.getAllByRole('columnheader').map((heading) => heading.textContent),
  ).toEqual(['Pack', 'Use in all rooms'])
  expect(
    screen.getAllByText('Use in all rooms', { selector: 'th' }),
  ).toHaveLength(1)
  expect(boxes()).toEqual([
    ['Use in all rooms All packs', 'some'],
    ['Use in all rooms Holiday', true],
    // Rooms are in order of title, not of room ID.
    ['Use in all rooms Blobs', false],
    ['Use in all rooms Cat emoji', false],
  ])
  expect(screen.getByText('1 image · Emoji')).toBeTruthy()
  expect(
    screen.getByText(
      '2 images · Emoji and stickers · Some of it could not be read',
    ),
  ).toBeTruthy()
})

it('checks every pack at once, and unchecks them at once', async () => {
  const { writes } = await page()
  const all = await screen.findByRole<HTMLInputElement>('checkbox', {
    name: 'Use in all rooms All packs',
  })
  fireEvent.click(all)
  // All of them show what was asked for before the writes are answered.
  expect(boxes().map(([, checked]) => checked)).toEqual([
    true,
    true,
    true,
    true,
  ])
  await waitFor(() =>
    expect(all.getAttribute('aria-disabled')).not.toBe('true'),
  )
  // Holiday was on already, so it is not written again.
  expect(writes).toEqual([
    { room_id: CATS, state_key: 'b', enabled: true },
    { room_id: THEIRS, state_key: '', enabled: true },
  ])
  fireEvent.click(all)
  await waitFor(() => expect(writes).toHaveLength(5))
  await waitFor(() =>
    expect(all.getAttribute('aria-disabled')).not.toBe('true'),
  )
  expect(boxes().every(([, checked]) => checked === false)).toBe(true)
})

it('says so at the end of the list when checking every pack stops short', async () => {
  await page()
  const all = await screen.findByRole<HTMLInputElement>('checkbox', {
    name: 'Use in all rooms All packs',
  })
  server.use(
    http.put(`${V1}/accounts/:account/image-packs/enabled`, () =>
      HttpResponse.json(
        { error: { code: 'bad_request', message: 'too many enabled packs' } },
        { status: 400 },
      ),
    ),
  )
  fireEvent.click(all)
  expect(
    await screen.findByText(
      'Not every pack could be changed. The one that failed says why.',
    ),
  ).toBeTruthy()
  expect(
    screen.getAllByText('Could not change this pack: too many enabled packs'),
  ).toHaveLength(1)
  expect(all.indeterminate).toBe(true)
  expect(all.checked).toBe(false)
})

it('shows the old personal pack without a checkbox', async () => {
  await page({ packs: [PACKS[0]], rooms: [] })
  expect(await screen.findByText('Personal pack')).toBeTruthy()
  expect(screen.getByText(/cannot be changed here/)).toBeTruthy()
  expect(screen.getByText('Always')).toBeTruthy()
  expect(screen.queryByRole('checkbox')).toBeNull()
})

it('checks one pack for every room', async () => {
  const { writes } = await page()
  const toggle = await screen.findByRole<HTMLInputElement>('checkbox', {
    name: 'Use in all rooms Cat emoji',
  })
  fireEvent.click(toggle)
  expect(toggle.checked).toBe(true)
  await waitFor(() =>
    expect(writes).toEqual([{ room_id: CATS, state_key: 'b', enabled: true }]),
  )
  await waitFor(() =>
    expect(toggle.getAttribute('aria-disabled')).not.toBe('true'),
  )
  expect(toggle.checked).toBe(true)
})

it('puts the checkbox back and says why when the change is refused', async () => {
  await page()
  const toggle = await screen.findByRole<HTMLInputElement>('checkbox', {
    name: 'Use in all rooms Cat emoji',
  })
  server.use(
    http.put(`${V1}/accounts/:account/image-packs/enabled`, () =>
      HttpResponse.json(
        { error: { code: 'bad_request', message: 'too many enabled packs' } },
        { status: 400 },
      ),
    ),
  )
  fireEvent.click(toggle)
  expect((await screen.findByRole('alert')).textContent).toBe(
    'Could not change this pack: too many enabled packs',
  )
  expect(toggle.checked).toBe(false)
})

it("leaves someone else's pack room, and offers no way to leave one's own", async () => {
  const { left } = await page()
  fireEvent.click(
    await screen.findByRole('button', { name: 'Leave Blob packs' }),
  )
  expect(
    screen.queryByRole('button', { name: /^Leave (My emoji|Cat lovers)/ }),
  ).toBeNull()
  const dialog = screen.getByRole('dialog', { name: 'Leave Blob packs' })
  const confirm = within(dialog).getByRole('button', { name: 'Leave room' })
  await waitFor(() =>
    expect(confirm.getAttribute('aria-disabled')).not.toBe('true'),
  )
  fireEvent.click(confirm)
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  expect(left).toEqual([THEIRS])
  await waitFor(() => expect(screen.queryByText('Blob packs')).toBeNull())
  // The button that had the focus is gone with its room.
  await waitFor(() =>
    expect(document.activeElement).toBe(
      screen.getByRole('group', { name: 'Packs for @alice:hs' }),
    ),
  )
})

it('lists a pack room with no packs, which can be left nowhere else', async () => {
  await page({ packs: [], rooms: [ROOMS[0], ROOMS[2]] })
  expect(
    await screen.findByText('No packs were found in this room.'),
  ).toBeTruthy()
  expect(screen.getByRole('button', { name: 'Leave Blob packs' })).toBeTruthy()
  expect(screen.queryByText('Cat lovers')).toBeNull()
})

it("never offers to leave the account's own pack room once its packs are gone", async () => {
  const { served, services } = await page()
  expect(
    await screen.findByRole('button', { name: 'Leave Blob packs' }),
  ).toBeTruthy()
  served.packs = []
  services.imagePacks.refresh(ALICE)
  // The other room is still listed, which shows that both were checked.
  expect(
    await screen.findByText('No packs were found in this room.'),
  ).toBeTruthy()
  expect(screen.getAllByRole('button', { name: /^Leave/ })).toHaveLength(1)
  expect(screen.queryByText('My emoji and stickers')).toBeNull()
})

it('offers to leave an empty pack room only when it knows who made it', async () => {
  const { served } = await page({ packs: [], rooms: [ROOMS[2]] })
  served.creators = null
  // Not the button that asks again what the server supports.
  const again = within(
    await screen.findByText(/could not check who made it/),
  ).getByRole('button', { name: 'Check again' })
  expect(screen.queryByRole('button', { name: /^Leave/ })).toBeNull()
  served.creators = { [THEIRS]: '@blob:hs' }
  fireEvent.click(again)
  expect(
    await screen.findByRole('button', { name: 'Leave Blob packs' }),
  ).toBeTruthy()
})

it('takes no pack room for empty when the list of packs is cut short', async () => {
  await page({ packs: [PACKS[1]], partial: true })
  expect(
    await screen.findByText('There are more packs than are listed here.'),
  ).toBeTruthy()
  // Time enough to have asked who made the rooms.
  await new Promise((resolve) => setTimeout(resolve, 50))
  expect(screen.queryByText('No packs were found in this room.')).toBeNull()
  expect(screen.queryByRole('button', { name: /^Leave/ })).toBeNull()
})

it('says when the accounts are loading or could not be loaded, and retries', async () => {
  let fail = true
  server.use(
    http.get(`${V1}/capabilities`, () =>
      HttpResponse.json({ data: { image_pack_management: true } }),
    ),
    http.get(`${V1}/accounts`, () =>
      fail
        ? HttpResponse.json(
            { error: { code: 'internal', message: 'database is down' } },
            { status: 500 },
          )
        : HttpResponse.json({ data: [] }),
    ),
  )
  const services = testServices()
  render(
    <ServicesContext.Provider value={services}>
      <EmojiPage />
    </ServicesContext.Provider>,
  )
  expect(await screen.findByText('Loading accounts…')).toBeTruthy()
  await services.accounts.refresh()
  expect(
    await screen.findByText('Could not load the accounts: database is down'),
  ).toBeTruthy()
  fail = false
  fireEvent.click(screen.getByRole('button', { name: 'Retry' }))
  expect(await screen.findByText(/No signed-in Matrix accounts/)).toBeTruthy()
})

it('removes an enabled pack that is gone, without calling it in use', async () => {
  const { writes } = await page({
    packs: [],
    rooms: [ROOMS[0]],
    unavailable: [
      { room_id: CATS, state_key: 'old', joined: true },
      { room_id: '!left:hs', state_key: '', joined: false },
    ],
  })
  expect(await screen.findByText(/It was deleted, or/)).toBeTruthy()
  expect(screen.getByText('You are not in that room.')).toBeTruthy()
  expect(screen.queryByRole('checkbox')).toBeNull()
  const remove = screen.getByRole('button', {
    name: 'Remove a pack from Cat lovers',
  })
  remove.focus()
  fireEvent.click(remove)
  await waitFor(() => expect(remove.isConnected).toBe(false))
  expect(writes).toEqual([{ room_id: CATS, state_key: 'old', enabled: false }])
  expect(screen.getAllByRole('button', { name: /^Remove/ })).toHaveLength(1)
  await waitFor(() =>
    expect(document.activeElement).toBe(
      screen.getByRole('group', { name: 'Packs for @alice:hs' }),
    ),
  )
})

it('names several accounts only, and opens and closes each on its own', async () => {
  const { reads } = await page({
    accounts: [
      [ALICE, '@alice:hs'],
      [BOB, '@bob:hs'],
    ],
  })
  // Bob has no display name to show.
  const alice = await screen.findByRole('button', { name: 'Alice @alice:hs' })
  const bob = screen.getByRole('button', { name: '@bob:hs' })
  expect(alice.getAttribute('aria-expanded')).toBe('false')
  expect(screen.queryByRole('table')).toBeNull()
  // A closed account costs no request for its packs.
  expect(reads).toEqual([])

  fireEvent.click(alice)
  expect(alice.getAttribute('aria-expanded')).toBe('true')
  expect(await screen.findByRole('table')).toBeTruthy()
  expect(bob.getAttribute('aria-expanded')).toBe('false')
  expect(reads).toEqual([ALICE])

  fireEvent.click(alice)
  expect(alice.getAttribute('aria-expanded')).toBe('false')
  expect(screen.queryByRole('table')).toBeNull()
  fireEvent.click(alice)
  // Opened again, it has its packs already.
  expect(screen.getByRole('table')).toBeTruthy()
  expect(reads).toEqual([ALICE])
})

it('shows the packs of a single account without a name to open', async () => {
  await page()
  expect(await screen.findByRole('table')).toBeTruthy()
  expect(screen.queryByRole('button', { name: /@alice:hs/ })).toBeNull()
})

it('reads no packs from a server that cannot manage them', async () => {
  const { reads } = await page({ capability: false })
  expect(
    await screen.findByText(/This Axon server cannot manage packs/),
  ).toBeTruthy()
  expect(reads).toEqual([])
})

it('asks again when the server has not said what it supports', async () => {
  const { reads } = await page({ capability: null })
  const again = screen.getByRole('button', { name: 'Check again' })
  await new Promise((resolve) => setTimeout(resolve, 20))
  server.use(
    http.get(`${V1}/capabilities`, () =>
      HttpResponse.json({ data: { image_pack_management: true } }),
    ),
  )
  expect(reads).toEqual([])
  fireEvent.click(again)
  expect(await screen.findByText('Personal pack')).toBeTruthy()
})
