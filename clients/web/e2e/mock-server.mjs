// A dependency-free mock axon backend for the M-W6 e2e lane (ADR 0061): it
// serves the built app and enough of `/v1` — plus a real `/v1/ws` — that two
// browser tabs can see each other's messages live. A POST to `.../send`
// broadcasts a `timeline.event` frame to every connected socket, which is
// exactly how the real server drives live delivery.
import { execFileSync } from 'node:child_process'
import { createServer } from 'node:http'
import { cpSync, mkdtempSync, rmSync } from 'node:fs'
import { readFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { createHash, randomUUID } from 'node:crypto'
import { extname, join, normalize } from 'node:path'
import { fileURLToPath } from 'node:url'
import { SEED_IMAGE_ROOT_OFFSET_MS } from './fixture-times.mjs'

const PORT = Number(process.env.PORT ?? 4599)
const BUILT_DIST = fileURLToPath(new URL('../dist', import.meta.url))

/**
 * Serving under a base path, as a deployment behind `[server] base_path` does
 * (ADR 0144): `AXON_E2E_BASE_PATH=/axon` relocates a scratch copy of `dist/`
 * with `scripts/relocate-web.sh` (the script a static host runs), and strips
 * the prefix from each request by whole segments, the server's rule, so the
 * prefixed and unprefixed forms both reach the same handler. Unset, nothing
 * moves.
 */
const BASE_PATH = process.env.AXON_E2E_BASE_PATH ?? ''
const DIST = BASE_PATH === '' ? BUILT_DIST : relocatedDist(BASE_PATH)
const STRIP = BASE_PATH.replace(/\/+$/, '')

function relocatedDist(base) {
  const copy = mkdtempSync(join(process.env.TMPDIR ?? tmpdir(), 'axon-e2e-'))
  cpSync(BUILT_DIST, copy, { recursive: true })
  execFileSync(
    'sh',
    [
      fileURLToPath(new URL('../scripts/relocate-web.sh', import.meta.url)),
      copy,
      base,
    ],
    { stdio: 'inherit' },
  )
  const cleanup = () => rmSync(copy, { recursive: true, force: true })
  process.on('exit', cleanup)
  for (const signal of ['SIGINT', 'SIGTERM']) {
    process.on(signal, () => process.exit(0))
  }
  return copy
}

/** `raw` (a request target) with the base removed, if it is under it. */
function stripBasePath(raw) {
  if (STRIP === '' || !raw.startsWith(STRIP)) return raw
  const rest = raw.slice(STRIP.length)
  if (rest === '') return '/'
  if (rest.startsWith('/')) return rest
  if (rest.startsWith('?')) return `/${rest}`
  return raw
}

const ACCOUNT_ID = '11111111-1111-4111-8111-111111111111'
const USER_ID = '@me:hs'
const ROOM_ID = '!room:hs'
const INSTANCE_ACCOUNT_ID = '00000000-0000-0000-0000-000000000000'

/**
 * A second account, and rooms that stress the sidebar rather than the socket:
 * a long name to truncate, and an unnamed room whose title falls back to its
 * room id. With one account the row never shows a user id, and the room-name
 * truncation bug this fixture exists to catch could not reproduce at all.
 *
 * `E2E Room` keeps the newest activity, so recent-first sorting leaves it the
 * first row and the specs that reach for `a.room-link` still land on it.
 */
const ACCOUNT_ID_2 = '22222222-2222-4222-8222-222222222222'
const USER_ID_2 = '@other:hs'
const LONG_ROOM_ID = '!vQZGkFhTnLxWpRdCmYbA:hs'

/** A discovered summary as the hierarchy and `/discovery` report one. */
function discoveredSummary(roomId, name, source = 'hierarchy') {
  const n = Number(roomId.match(/\d+/)?.[0] ?? 0)
  return {
    status: 'available',
    source,
    observed_at: 1_700_000_000_000,
    expires_at: Date.now() + 6 * 3_600_000,
    withheld: [],
    name,
    topic: `Topic for ${name}, long enough to wrap on a phone-width panel`,
    canonical_alias: `#discovered-${n}:e2e.test`,
    num_joined_members: 3 + n,
    join_rule: 'public',
    encryption: null,
    room_version: '11',
  }
}

/** Space One's children: 1 joined, 118 named by the directory, 1 not looked up. */
const SPACE_ONE_HIERARCHY = [
  {
    room_id: ROOM_ID,
    name: 'E2E Room',
    room_type: null,
    suggested: false,
    via: ['hs'],
    parent_room_id: '!space-one:hs',
    joined: true,
    discovered: null,
  },
  ...Array.from({ length: 118 }, (_, i) => {
    const roomId = `!discovered-${i + 1}:e2e.test`
    return {
      room_id: roomId,
      name: null,
      room_type: null,
      suggested: false,
      via: ['e2e.test'],
      parent_room_id: '!space-one:hs',
      joined: false,
      discovered: discoveredSummary(roomId, `Discovered room ${i + 1}`),
    }
  }),
  {
    room_id: '!not-looked-up:e2e.test',
    name: null,
    room_type: null,
    suggested: false,
    via: ['e2e.test'],
    parent_room_id: '!space-one:hs',
    joined: false,
    discovered: null,
  },
]
const QR_FLOW_ID = '33333333-3333-4333-8333-333333333333'
const QR_BINARY_BASE64 = Buffer.from([0, 1, 2, 3, 127, 128, 254, 255])
  .toString('base64')
  .replace(/=+$/, '')
let qrFlow = null
let browserFlowSeq = 0
/** The newest browser sign-in, and the one it replaced, if any. */
let browserFlow = null
let replacedBrowserFlow = null
function browserFlowById(flowId) {
  return [browserFlow, replacedBrowserFlow].find(
    (flow) => flow !== null && flow.flow_id === flowId,
  )
}
function isOpenBrowserFlow(flow) {
  return (
    flow !== null &&
    (flow.stage === 'starting' || flow.stage === 'waiting_for_authorization')
  )
}
let submittedQrBase64 = null

function account(id, userId) {
  return {
    account_id: id,
    user_id: userId,
    homeserver_url: 'https://hs',
    device_id: 'DEVICE',
    state: 'active',
    verified: true,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
}

/** Events the reconcile GET (`/events/:id`) can look up after a send. */
const events = new Map()
/** Staged uploads, by `upload_id`, awaiting the `send-media` that claims them. */
const uploads = new Map()
const messageReceipts = new Map()
const confirmedMedia = new Map()
/**
 * Resumes the staging requests held by `/__e2e/upload-hold?enabled=true`, or
 * `null` when it is off. A held request is read up to `UPLOAD_HOLD_BYTES` and
 * then no further, so the browser's upload stops partway, as on a dead link,
 * once the socket buffers are full.
 */
let heldUploads = null
const UPLOAD_HOLD_BYTES = 1024 * 1024
/**
 * The room's history, oldest first, as the timeline GET returns it. A send
 * appends here as well as broadcasting, so a client that missed the frame (it
 * was disconnected) still finds the event when it refetches the head — which
 * is exactly what gap-fill on reconnect does.
 */
const timeline = []
/**
 * Two state events at the head of history, one per visibility tier (ADR 0083):
 * a join, which the default `important` tier renders as a notice, and a topic
 * change, which only `all` shows. Neither is an `m.room.message`, so neither is
 * ever a reply, edit or `ArrowUp` target.
 */
timeline.push({
  account_id: ACCOUNT_ID,
  event_id: '$seed-member:hs',
  room_id: ROOM_ID,
  sender: USER_ID,
  state_key: USER_ID,
  origin_ts: Date.now() - 86_400_000,
  arrival_order: Date.now() - 86_400_000,
  type: 'm.room.member',
  content: { membership: 'join' },
  prev_content: null,
  body: null,
  relates_to: null,
  redacted: false,
  redaction_event_id: null,
  sender_trust: null,
  edited: false,
  edit_count: 0,
  latest_edit_ts: null,
  reactions: null,
})
timeline.push({
  account_id: ACCOUNT_ID,
  event_id: '$seed-topic:hs',
  room_id: ROOM_ID,
  sender: USER_ID,
  state_key: '',
  origin_ts: Date.now() - 86_390_000,
  arrival_order: Date.now() - 86_390_000,
  type: 'm.room.topic',
  content: { topic: 'seeded topic' },
  prev_content: null,
  body: null,
  relates_to: null,
  redacted: false,
  redaction_event_id: null,
  sender_trust: null,
  edited: false,
  edit_count: 0,
  latest_edit_ts: null,
  reactions: null,
})
/**
 * A 1×1 PNG the media proxy serves for `mxc://hs/e2eimg`, and an image event
 * that references it — so the media spec can prove the fetch → Bearer → blob →
 * object-URL → render path in a real browser. Sent by a *different* user so it
 * is never an edit or `ArrowUp` target in the messaging specs.
 */
const PNG_1PX = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABAQAAAAA3bvkkAAAACklEQVQI12NoAAAAggCB3UNq9AAAAABJRU5ErkJggg==',
  'base64',
)
/**
 * A run of four images from one sender, seconds apart, so the timeline has a
 * gallery to render (ADR 0081). The third is deliberately encrypted with no
 * sender thumbnail and a size large enough to exhaust the run's byte budget
 * on its own, which is the case that must render a click-to-load tile rather
 * than pull a full-size object to draw a 320px square.
 */
const GALLERY_BASE = Date.now() - 1_800_000
// Two encrypted: the first exhausts the run budget, so the second defers.
for (const [index, encrypted] of [false, true, true, false].entries()) {
  const id = `$gallery-${index}:hs`
  timeline.push({
    account_id: ACCOUNT_ID,
    event_id: id,
    room_id: ROOM_ID,
    sender: '@carol:hs',
    state_key: null,
    origin_ts: GALLERY_BASE + index * 4_000,
    arrival_order: GALLERY_BASE + index * 4_000,
    type: 'm.room.message',
    content: {
      msgtype: 'm.image',
      body: `gallery-${index}.png`,
      ...(encrypted
        ? { file: { url: `mxc://hs/gallery${index}` } }
        : { url: `mxc://hs/gallery${index}` }),
      info: {
        mimetype: 'image/png',
        // Over the eager threshold, and encrypted, so it must defer.
        // Over GALLERY_EAGER_BYTES by itself, so everything after it defers.
        size: encrypted ? 9 * 1024 * 1024 : PNG_1PX.length,
      },
    },
    body: `gallery-${index}.png`,
    relates_to: null,
    redacted: false,
    redaction_event_id: null,
    sender_trust: null,
    edited: false,
    edit_count: 0,
    latest_edit_ts: null,
    reactions: null,
  })
}

/**
 * Two more images so the lightbox has a sequence to page across (ADR 0081).
 * Deliberately spaced far apart in time *and* across senders so the gallery
 * grouping added later cannot merge them into one row and invalidate the
 * specs that count `.media-figure` rows.
 */
for (const [id, mxc, sender, agoMs] of [
  ['$seed-image-a:hs', 'mxc://hs/e2eimg-a', '@carol:hs', 7_200_000],
  ['$seed-image-b:hs', 'mxc://hs/e2eimg-b', '@bob:hs', 5_400_000],
]) {
  timeline.push({
    account_id: ACCOUNT_ID,
    event_id: id,
    room_id: ROOM_ID,
    sender,
    state_key: null,
    origin_ts: Date.now() - agoMs,
    arrival_order: Date.now() - agoMs,
    type: 'm.room.message',
    content: {
      msgtype: 'm.image',
      body: `${id.slice(1).split(':')[0]}.png`,
      url: mxc,
      info: { mimetype: 'image/png', w: 640, h: 480, size: PNG_1PX.length },
    },
    body: `${id.slice(1).split(':')[0]}.png`,
    relates_to: null,
    redacted: false,
    redaction_event_id: null,
    sender_trust: null,
    edited: false,
    edit_count: 0,
    latest_edit_ts: null,
    reactions: null,
  })
}
timeline.push({
  account_id: ACCOUNT_ID,
  event_id: '$seed-image:hs',
  room_id: ROOM_ID,
  sender: '@bob:hs',
  state_key: null,
  origin_ts: Date.now() - SEED_IMAGE_ROOT_OFFSET_MS,
  arrival_order: Date.now() - SEED_IMAGE_ROOT_OFFSET_MS,
  type: 'm.room.message',
  content: {
    msgtype: 'm.image',
    body: 'sunrise.png',
    url: 'mxc://hs/e2eimg',
    info: { mimetype: 'image/png', w: 640, h: 480, size: PNG_1PX.length },
  },
  body: 'sunrise.png',
  relates_to: null,
  redacted: false,
  redaction_event_id: null,
  sender_trust: null,
  edited: false,
  edit_count: 0,
  latest_edit_ts: null,
  reactions: null,
})

/** Opt-in own image for the narrow lightbox-toolbar layout regression. */
const LIGHTBOX_OWN_IMAGE = {
  account_id: ACCOUNT_ID,
  event_id: '$seed-image-own:hs',
  room_id: ROOM_ID,
  sender: USER_ID,
  state_key: null,
  origin_ts: Date.now() - 2_400_000,
  arrival_order: Date.now() - 2_400_000,
  type: 'm.room.message',
  content: {
    msgtype: 'm.image',
    body: 'own-image.png',
    url: 'mxc://hs/e2eimg-own',
    info: { mimetype: 'image/png', w: 640, h: 480, size: PNG_1PX.length },
  },
  body: 'own-image.png',
  relates_to: null,
  redacted: false,
  redaction_event_id: null,
  sender_trust: null,
  edited: false,
  edit_count: 0,
  latest_edit_ts: null,
  reactions: null,
}
/**
 * How much of `timeline` is seeded fixture rather than test-sent traffic.
 *
 * Sends append to `timeline`, and this one process serves *every* project in a
 * cross-browser run, so a spec that pages history forward to the present finds
 * it longer for each engine than the last — which is why one such spec passes
 * alone and fails as the second project. `/__e2e/reset-timeline` truncates back
 * to here, so a spec that plants its own fixtures starts from the same history
 * whichever engine is running it.
 */
const SEEDED_TIMELINE_LENGTH = timeline.length

let lightboxOwnImage = false
/**
 * A second room of this account with a history of its own, keyed by room id.
 * Every other room falls back to `timeline`, which is what the rest of the
 * specs assume — this exists so a room *switch* is observable at all: without
 * distinct content, room A and room B render identically and a test cannot
 * tell whether a re-entered room painted its own slice (ADR 0085 phase 1).
 */
const SECOND_ROOM_ID = '!long:hs'
const roomHistories = new Map([
  [
    SECOND_ROOM_ID,
    [
      {
        account_id: ACCOUNT_ID,
        event_id: '$seed-second:hs',
        room_id: SECOND_ROOM_ID,
        sender: '@bob:hs',
        state_key: null,
        origin_ts: Date.now() - 7_200_000,
        arrival_order: Date.now() - 7_200_000,
        type: 'm.room.message',
        content: { msgtype: 'm.text', body: 'only in the second room' },
        body: 'only in the second room',
        relates_to: null,
        redacted: false,
        redaction_event_id: null,
        sender_trust: null,
        edited: false,
        edit_count: 0,
        latest_edit_ts: null,
        reactions: null,
      },
    ],
  ],
])

/** Connected `/v1/ws` sockets. */
const sockets = new Set()
/**
 * While `Date.now()` is below this, `/v1/ws` upgrades are refused. Lets a test
 * hold a client in `reconnecting` long enough to miss a broadcast, so the
 * reconnect must gap-fill rather than race the frame.
 */
let blockUpgradesUntil = 0
/** Synthetic rooms `/v1/rooms` appends; set via `/__e2e/bulk-rooms`. */
let bulkRooms = 0
/**
 * Room tags written by `PUT /v1/accounts/…/rooms/…/tags/{tag}` (ADR 0103).
 * Keyed `${accountId}\0${roomId}` so a pin survives the room-list refresh that
 * follows a tag write. The windowing spec posts `/__e2e/bulk-rooms` in
 * `afterEach`, which clears this map — a pin must not leak into the next file
 * and float a different room to the top of an unrelated list.
 */
const roomTags = new Map()

function tagsFor(accountId, roomId) {
  const tags = roomTags.get(`${accountId}\0${roomId}`)
  return tags === undefined || tags.length === 0 ? undefined : tags
}

function attachTags(room) {
  const tags = tagsFor(room.account_id, room.room_id)
  return tags === undefined ? room : { ...room, tags }
}

function setRoomTag(accountId, roomId, tag, order) {
  const key = `${accountId}\0${roomId}`
  const tags = (roomTags.get(key) ?? []).filter((entry) => entry.name !== tag)
  const next = { name: tag }
  if (typeof order === 'number') {
    next.order = order
  }
  tags.push(next)
  roomTags.set(key, tags)
}

function removeRoomTag(accountId, roomId, tag) {
  const key = `${accountId}\0${roomId}`
  const tags = (roomTags.get(key) ?? []).filter((entry) => entry.name !== tag)
  if (tags.length === 0) {
    roomTags.delete(key)
    return
  }
  roomTags.set(key, tags)
}
/**
 * Synthetic message events the timeline GET prepends to its fixtures; set via
 * `/__e2e/bulk-timeline`. Zero by default so every other spec sees the small
 * seeded history. The perf lane sets this high to mount a long, un-windowed
 * timeline whose teardown-on-back is the transition cost under study.
 */
let bulkTimeline = 0
/**
 * How long the timeline GET sits on its answer, set via
 * `/__e2e/timeline-delay?hold=<name>`. Zero by default. A spec that needs to
 * prove content painted *before* the network answered has to be able to hold
 * the answer open — with a fast mock there is no window to observe.
 *
 * The request names a hold; it never supplies a duration. Every value here is
 * a literal, so nothing flows from a request parameter into a timer: an
 * unbounded sleep driven by request input is a hang waiting to happen (a
 * mistyped `ms=300000` would stall the lane until Playwright's timeout), and
 * CodeQL flags the shape — `js/resource-exhaustion` — whether or not the
 * caller is a test. Clamping the value was not enough for the query, and this
 * reads better in a spec anyway.
 */
const timelineHoldMs = (name) => {
  switch (name) {
    case 'held':
      return 3000
    case 'slow':
      return 1000
    case 'typical':
      return 300
    case 'brief':
      return 100
    default:
      return 0
  }
}
let timelineDelayMs = 0
/**
 * Whether `ROOM_ID`'s timeline GET stalls mid-body, set via
 * `/__e2e/timeline-stall?enabled=true`. The headers and the first bytes of
 * the body go out, and then nothing more — the shape of a stalled HTTP/3
 * stream on a phone, where the response started and never finished. That is
 * a different failure from `timeline-delay`, which holds the *headers*: WebKit
 * aborts a request still waiting for headers, but not a body that stalled
 * after them, so only this reaches the client's own body deadline
 * (`fetchWithinDeadline` in `src/api/client.ts`).
 *
 * One room, not every timeline. The mock speaks HTTP/1.1, where each stalled
 * response holds a connection. Stall every room's preview as well and the
 * browser's six-per-host pool fills, so the room's own request then hangs
 * waiting for *headers* — which every engine aborts. The spec would pass
 * without the fix.
 *
 * Every held response is kept, so that turning the stall off releases its
 * connection rather than leaving it to the next spec.
 *
 * The stall also turns itself off after `TIMELINE_STALL_EXPIRY_MS`, so that no
 * spec's `afterEach` is load-bearing for every spec after it. A worker that
 * crashes or is killed mid-test never runs its `afterEach`, and a stall left
 * on would make the next spec that opens `ROOM_ID` hang with no failing
 * assertion anywhere near the cause (review on #487). The expiry is longer
 * than the one spec that sets the stall needs: the 20 s request deadline plus
 * its slack.
 */
const TIMELINE_STALL_EXPIRY_MS = 50_000
let timelineStall = false
let timelineStallExpiry = null
const stalledResponses = new Set()

function setTimelineStall(enabled) {
  timelineStall = enabled
  clearTimeout(timelineStallExpiry)
  timelineStallExpiry = null
  if (enabled) {
    timelineStallExpiry = setTimeout(
      () => setTimelineStall(false),
      TIMELINE_STALL_EXPIRY_MS,
    )
    // Never the reason the mock outlives its run.
    timelineStallExpiry.unref()
    return
  }
  for (const held of stalledResponses) {
    held.destroy()
  }
  stalledResponses.clear()
}
/**
 * How long the room-list GET sits on its answer, set via
 * `/__e2e/rooms-delay?hold=<name>`. Same literal-only holds as the timeline's,
 * and for the same two reasons: a spec that proves the *cached* room list
 * painted before the network answered (ADR 0085 phase 2) needs a window in
 * which to observe it, and a duration taken from request input is the
 * `js/resource-exhaustion` shape CodeQL rejects.
 */
let roomsDelayMs = 0
/**
 * Whether the room-list GET fails outright, set via `/__e2e/rooms-fail`. The
 * app shell is still served — which is exactly the shape of "offline" that a
 * client with no service worker can be tested against: the bundle is loaded,
 * the API is not reachable. A radios-off reload cannot reach the document at
 * all, so it tests nothing about the cache.
 */
let roomsFail = false
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

/**
 * `n` text messages, oldest first, older than the seeded history, so the GET
 * can return `[...synthTimeline(n), ...timeline]` and the client mounts a row
 * per event. IDs and timestamps are deterministic for stable assertions.
 */
function synthTimeline(n) {
  const base = Date.now() - 7 * 86_400_000
  return Array.from({ length: n }, (_, i) => ({
    account_id: ACCOUNT_ID,
    event_id: `$bulk-${i}:hs`,
    room_id: ROOM_ID,
    sender: i % 2 === 0 ? USER_ID : '@bob:hs',
    state_key: null,
    origin_ts: base + i * 1000,
    arrival_order: base + i * 1000,
    type: 'm.room.message',
    content: { msgtype: 'm.text', body: `Bulk message ${i}` },
    body: `Bulk message ${i}`,
    relates_to: null,
    redacted: false,
    redaction_event_id: null,
    sender_trust: null,
    edited: false,
    edit_count: 0,
    latest_edit_ts: null,
    reactions: null,
  }))
}
/**
 * The bridged room's history `SECOND_ROOM_ID` serves instead of its seed, or
 * null. Set via `/__e2e/bridge-noise?enabled=true`, and built once there, so
 * every read in a test sees the same timestamps even across a UTC midnight:
 * a long run of renames a
 * bridge bot sent (state events, hidden by default), then a few messages.
 * Unlike every other fixture it pages by cursor, `limit` at a time, because
 * the failure it reproduces (#1491) lives in the cursor chain: automatic
 * scroll-back crossing hidden history until the retained-slice trim dropped
 * the newest rows. The spec that sets this must reset it.
 */
let bridgeNoise = null
/**
 * Thirty daily bursts of 60 renames a minute apart, then the room's only
 * messages two days after the last burst. Bursts are the production shape
 * (the corten bridge renames in runs), and the day-long quiet between them
 * is what a forward walk from a trimmed tail has to cross.
 */
const BRIDGE_NOISE_DAYS = 30
const BRIDGE_NOISE_PER_DAY = 60
const BRIDGE_NOISE_MESSAGES = 10
function bridgeNoiseHistory(now) {
  const DAY = 86_400_000
  const MINUTE = 60_000
  // Midnight-aligned, so the bursts and the messages keep their spacing.
  const start = Math.floor(now / DAY) * DAY - 34 * DAY
  const row = (id, ts, fields) => ({
    account_id: ACCOUNT_ID,
    event_id: id,
    room_id: SECOND_ROOM_ID,
    origin_ts: ts,
    arrival_order: ts,
    relates_to: null,
    redacted: false,
    redaction_event_id: null,
    sender_trust: null,
    edited: false,
    edit_count: 0,
    latest_edit_ts: null,
    reactions: null,
    ...fields,
  })
  const renames = []
  for (let day = 0; day < BRIDGE_NOISE_DAYS; day += 1) {
    for (let i = 0; i < BRIDGE_NOISE_PER_DAY; i += 1) {
      const n = day * BRIDGE_NOISE_PER_DAY + i
      renames.push(
        row(
          `$bridge-rename-${n}:hs`,
          start + day * DAY + 20 * 60 * MINUTE + i * MINUTE,
          {
            sender: '@bridgebot:hs',
            state_key: '',
            type: 'm.room.name',
            content: {
              name: n % 2 === 0 ? 'Bridged contact' : 'Bridged Contact',
            },
            body: null,
          },
        ),
      )
    }
  }
  const messagesAt = start + (BRIDGE_NOISE_DAYS + 1) * DAY + 12 * 60 * MINUTE
  const messages = Array.from({ length: BRIDGE_NOISE_MESSAGES }, (_, i) =>
    row(`$bridge-message-${i}:hs`, messagesAt + i * MINUTE, {
      sender: '@bob:hs',
      state_key: null,
      type: 'm.room.message',
      content: { msgtype: 'm.text', body: `Bridged message ${i}` },
      body: `Bridged message ${i}`,
    }),
  )
  // Oldest first, as `timeline` is.
  return [...renames, ...messages]
}
/**
 * Room settings written through M19d (`PUT .../name`, `.../topic`,
 * `.../avatar`). `/v1/rooms` reads these back, so a spec can assert the whole
 * round trip rather than just that a request was sent. `power_levels` below
 * decides whether the client offers the edit affordance at all.
 */
const roomSettings = { name: null, topic: null, avatarUrl: null }

/** This account's own level in `ROOM_ID`; `/__e2e/power-level` demotes it. */
let ownPowerLevel = 100

/** `/v1/search` answers 503 while set (the search-disabled server state);
 *  toggled via `/__e2e/search-503` and reset by the spec that sets it. */
let searchDisabled = false

/** Axon-instance preference persisted by the mock across browser tabs. */
let messageGesturePreference = null

/** In-memory SAS flows, keyed by `${accountId}\0${flowId}`. Isolated via
 *  `/__e2e/verify-reset` so other specs keep an empty list. */
const verifyFlows = new Map()
/** Optional device-list override per account id. */
const verifyDevices = new Map()
const SAS_EMOJI = [
  { symbol: '🐶', description: 'Dog' },
  { symbol: '🐱', description: 'Cat' },
  { symbol: '🦁', description: 'Lion' },
  { symbol: '🐴', description: 'Horse' },
  { symbol: '🦄', description: 'Unicorn' },
  { symbol: '🐷', description: 'Pig' },
  { symbol: '🐘', description: 'Elephant' },
]

function defaultDevices(accountId) {
  const userId = accountId === ACCOUNT_ID_2 ? USER_ID_2 : USER_ID
  return {
    user_id: userId,
    devices: [
      {
        device_id: 'DEVICE',
        display_name: 'Axon',
        algorithms: ['m.megolm.v1.aes-sha2'],
        is_verified: true,
        is_cross_signed_by_owner: true,
        local_trust_state: 'verified',
      },
    ],
  }
}

function resetVerifyState() {
  verifyFlows.clear()
  verifyDevices.clear()
}

/** Manifest `/version.json` reports instead of `dist/`'s; `null` = the real one.
 *  Set via `/__e2e/version` to stage a deploy without rebuilding (ADR 0087). */
let versionOverride = null

const MIME = {
  '.html': 'text/html',
  '.js': 'text/javascript',
  '.mjs': 'text/javascript',
  '.css': 'text/css',
  '.svg': 'image/svg+xml',
  '.json': 'application/json',
  '.ico': 'image/x-icon',
  '.woff2': 'font/woff2',
  '.png': 'image/png',
}

/**
 * Parse a request body, treating anything that is not JSON as empty.
 *
 * Every one of these parses runs inside a `req.on('end')` callback, which is
 * not inside any promise chain: a throw there is an *uncaught exception*, and
 * Node answers that by exiting the process. The mock then vanishes mid-run —
 * the request in flight at that instant reports `socket hang up` and every
 * later one gets ECONNREFUSED, which is how one truncated body turns into a
 * red lane with no failing assertion anywhere near the cause. A body only
 * arrives truncated when a page is torn down mid-POST, so it is rare, and the
 * spec it lands on is whichever happened to be talking at the time.
 *
 * Empty rather than a 400 on purpose: the only clients are the app and the
 * specs, so a body this server cannot read is a torn-down request, not a
 * contract to enforce.
 */
function parseJsonBody(raw) {
  try {
    return JSON.parse(raw || '{}')
  } catch {
    return {}
  }
}

const json = (res, body, status = 200) => {
  res.writeHead(status, { 'content-type': 'application/json' })
  res.end(JSON.stringify(body))
}

function makeEvent(body, eventId) {
  return {
    account_id: ACCOUNT_ID,
    event_id: eventId,
    room_id: ROOM_ID,
    sender: USER_ID,
    state_key: null,
    origin_ts: Date.now(),
    arrival_order: Date.now(),
    type: 'm.room.message',
    content: { msgtype: 'm.text', body },
    body,
    relates_to: null,
    redacted: false,
    redaction_event_id: null,
    sender_trust: null,
    edited: false,
    edit_count: 0,
    latest_edit_ts: null,
    reactions: null,
  }
}

/** Send one unmasked text frame to every connected socket. */
function broadcast(frame) {
  const payload = Buffer.from(JSON.stringify(frame))
  const len = payload.length
  let header
  if (len < 126) {
    header = Buffer.from([0x81, len])
  } else if (len < 65536) {
    header = Buffer.alloc(4)
    header[0] = 0x81
    header[1] = 126
    header.writeUInt16BE(len, 2)
  } else {
    header = Buffer.alloc(10)
    header[0] = 0x81
    header[1] = 127
    header.writeBigUInt64BE(BigInt(len), 2)
  }
  const buf = Buffer.concat([header, payload])
  for (const socket of sockets) {
    try {
      socket.write(buf)
    } catch {
      sockets.delete(socket)
    }
  }
}

async function serveStatic(res, pathname) {
  // SPA: anything without a file extension routes to index.html.
  const rel =
    pathname === '/' || extname(pathname) === '' ? '/index.html' : pathname
  const file = normalize(join(DIST, rel))
  if (!file.startsWith(DIST)) {
    res.writeHead(403).end()
    return
  }
  try {
    const data = await readFile(file)
    res.writeHead(200, {
      'content-type': MIME[extname(file)] ?? 'application/octet-stream',
    })
    res.end(data)
  } catch {
    res.writeHead(404).end('not found')
  }
}

async function handleApi(req, res, url) {
  const { pathname } = url
  const method = req.method

  if (method === 'POST' && pathname === '/v1/oauth/token') {
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      const form = new URLSearchParams(raw)
      if (form.get('grant_type') !== 'authorization_code') {
        return json(
          res,
          {
            error: 'unsupported_grant_type',
            error_description: 'mock server only supports authorization_code',
          },
          400,
        )
      }
      return json(res, {
        access_token: 'e2e-oauth-access',
        token_type: 'Bearer',
        expires_in: 3600,
        refresh_token: 'e2e-oauth-refresh',
      })
    })
    return
  }

  if (method === 'GET' && pathname === '/v1/accounts') {
    return json(res, {
      data: [account(ACCOUNT_ID, USER_ID), account(ACCOUNT_ID_2, USER_ID_2)],
    })
  }

  if (method === 'GET' && pathname === '/v1/preferences/message_gestures') {
    return messageGesturePreference === null
      ? json(
          res,
          {
            error: {
              code: 'not_found',
              message: 'preference not found',
            },
          },
          404,
        )
      : json(res, {
          data: {
            key: 'message_gestures',
            value: messageGesturePreference,
            updated_at: new Date().toISOString(),
          },
        })
  }
  if (method === 'PUT' && pathname === '/v1/preferences/message_gestures') {
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      const request = parseJsonBody(raw)
      messageGesturePreference = request.value
      broadcast({
        type: 'preferences.changed',
        account_id: INSTANCE_ACCOUNT_ID,
        payload: {
          key: 'message_gestures',
          value: request.value,
          device_id: request.device_id,
        },
      })
      json(res, { data: { updated_at: new Date().toISOString() } })
    })
    return
  }
  if (method === 'GET' && /\/users\/[^/]+\/profile$/.test(pathname)) {
    const userId = decodeURIComponent(pathname.split('/').at(-2))
    return json(res, {
      data: {
        user_id: userId,
        display_name: userId === USER_ID ? 'Me' : 'Other',
        avatar_url: null,
      },
    })
  }
  if (method === 'POST' && pathname === '/v1/accounts/login/qr') {
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      const request = parseJsonBody(raw)
      qrFlow = {
        flow_id: QR_FLOW_ID,
        expected_user_id: request.expected_user_id,
        presentation: request.presentation,
        stage: request.presentation === 'display' ? 'qr_ready' : 'starting',
        ...(request.presentation === 'display'
          ? { qr_code_data: QR_BINARY_BASE64 }
          : {}),
      }
      json(res, { data: qrFlow }, 201)
    })
    return
  }
  if (method === 'GET' && pathname === `/v1/accounts/login/qr/${QR_FLOW_ID}`) {
    return qrFlow === null
      ? json(
          res,
          { error: { code: 'not_found', message: 'unknown QR flow' } },
          404,
        )
      : json(res, { data: qrFlow })
  }
  if (
    method === 'POST' &&
    pathname === `/v1/accounts/login/qr/${QR_FLOW_ID}/scan`
  ) {
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      const request = parseJsonBody(raw)
      submittedQrBase64 = request.qr_code_data
      qrFlow = {
        flow_id: QR_FLOW_ID,
        expected_user_id: qrFlow?.expected_user_id ?? USER_ID,
        presentation: 'scan',
        stage: 'check_code_to_display',
        check_code: '42',
      }
      json(res, { data: qrFlow })
    })
    return
  }
  if (
    method === 'POST' &&
    pathname === `/v1/accounts/login/qr/${QR_FLOW_ID}/check-code`
  ) {
    qrFlow = {
      flow_id: QR_FLOW_ID,
      expected_user_id: qrFlow?.expected_user_id ?? USER_ID,
      presentation: 'display',
      stage: 'waiting_for_authorization',
      authorization_user_code: 'ABCD-EFGH',
      verification_uri: 'https://auth.example/device',
    }
    return json(res, { data: qrFlow })
  }
  if (
    method === 'DELETE' &&
    pathname === `/v1/accounts/login/qr/${QR_FLOW_ID}`
  ) {
    qrFlow = null
    res.writeHead(204).end()
    return
  }
  if (method === 'POST' && pathname === '/v1/accounts/login/browser') {
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      const request = parseJsonBody(raw)
      // As Axon does: a new sign-in replaces an unapproved one for the same
      // user, which then reads as cancelled with the reason.
      replacedBrowserFlow =
        isOpenBrowserFlow(browserFlow) &&
        browserFlow.expected_user_id === request.expected_user_id
          ? {
              flow_id: browserFlow.flow_id,
              expected_user_id: browserFlow.expected_user_id,
              stage: 'cancelled',
              cancel_reason: 'replaced',
            }
          : null
      browserFlowSeq += 1
      // A bare link, as some authorization servers return: the page has to
      // show the code because the link does not carry it.
      browserFlow = {
        flow_id: `44444444-4444-4444-8444-${String(browserFlowSeq).padStart(12, '0')}`,
        expected_user_id: request.expected_user_id,
        stage: 'waiting_for_authorization',
        verification_uri: 'https://auth.example/link',
        user_code: 'WXYZ-1234',
      }
      json(res, { data: browserFlow }, 201)
    })
    return
  }
  const browserFlowPath = pathname.match(
    /^\/v1\/accounts\/login\/browser\/([^/]+)$/,
  )
  if (method === 'GET' && browserFlowPath !== null) {
    const found = browserFlowById(browserFlowPath[1])
    return found === undefined
      ? json(
          res,
          { error: { code: 'not_found', message: 'unknown flow' } },
          404,
        )
      : json(res, { data: found })
  }
  if (method === 'DELETE' && browserFlowPath !== null) {
    // As Axon does: the request always succeeds, but it only cancels a flow
    // that is not already being finished, and the flow stays readable.
    if (
      browserFlow !== null &&
      browserFlow.flow_id === browserFlowPath[1] &&
      isOpenBrowserFlow(browserFlow)
    ) {
      browserFlow = {
        flow_id: browserFlow.flow_id,
        expected_user_id: browserFlow.expected_user_id,
        stage: 'cancelled',
      }
    }
    res.writeHead(204).end()
    return
  }
  // A current server: edits keep, remove and add link previews (ADR 0132 § 8).
  if (method === 'GET' && pathname === '/v1/capabilities') {
    return json(res, {
      data: { edit_url_previews: true, message_send_receipts: true },
    })
  }
  if (method === 'GET' && pathname === '/v1/status') {
    return json(res, {
      data: { backfill: { paused: false, free_bytes: 0, accounts: [] } },
    })
  }
  if (method === 'GET' && /\/accounts\/[^/]+\/devices$/.test(pathname)) {
    const accountId = pathname.split('/')[3]
    const override = verifyDevices.get(accountId)
    return json(res, {
      data: override ?? defaultDevices(accountId),
    })
  }
  if (method === 'GET' && /\/accounts\/[^/]+\/verify$/.test(pathname)) {
    const accountId = pathname.split('/')[3]
    const flows = [...verifyFlows.values()].filter(
      (flow) => flow.account_id === accountId,
    )
    return json(res, { data: flows.map((flow) => flow.dto) })
  }
  if (method === 'GET' && /\/accounts\/[^/]+\/verify\/[^/]+$/.test(pathname)) {
    const flowId = decodeURIComponent(pathname.split('/').pop())
    const accountId = pathname.split('/')[3]
    const flow = verifyFlows.get(`${accountId}\0${flowId}`)
    if (flow === undefined) {
      return json(
        res,
        { error: { code: 'not_found', message: 'no such flow' } },
        404,
      )
    }
    return json(res, { data: flow.dto })
  }
  if (method === 'POST' && /\/accounts\/[^/]+\/verify$/.test(pathname)) {
    const accountId = pathname.split('/')[3]
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      const body = parseJsonBody(raw)
      const flowId = `flow-${randomUUID()}`
      const dto = {
        flow_id: flowId,
        user_id:
          body.user_id ?? (accountId === ACCOUNT_ID_2 ? USER_ID_2 : USER_ID),
        device_id: body.device_id ?? null,
        stage: 'requested',
        emoji: null,
        decimals: null,
        cancel_reason: null,
        needs_accept: false,
      }
      verifyFlows.set(`${accountId}\0${flowId}`, { account_id: accountId, dto })
      json(res, { data: { flow_id: flowId } })
    })
    return
  }
  if (
    method === 'POST' &&
    /\/accounts\/[^/]+\/verify\/[^/]+\/accept$/.test(pathname)
  ) {
    const flowId = decodeURIComponent(pathname.split('/').at(-2))
    const accountId = pathname.split('/')[3]
    const flow = verifyFlows.get(`${accountId}\0${flowId}`)
    if (flow === undefined) {
      return json(
        res,
        { error: { code: 'not_found', message: 'no such flow' } },
        404,
      )
    }
    flow.dto.stage = 'ready'
    flow.dto.needs_accept = false
    broadcast({
      type: 'verification.requested',
      account_id: accountId,
      payload: {
        flow_id: flowId,
        user_id: flow.dto.user_id,
        device_id: flow.dto.device_id,
        needs_accept: false,
      },
    })
    res.writeHead(204).end()
    return
  }
  if (
    method === 'POST' &&
    /\/accounts\/[^/]+\/verify\/[^/]+\/confirm$/.test(pathname)
  ) {
    const flowId = decodeURIComponent(pathname.split('/').at(-2))
    const accountId = pathname.split('/')[3]
    const flow = verifyFlows.get(`${accountId}\0${flowId}`)
    if (flow === undefined) {
      return json(
        res,
        { error: { code: 'not_found', message: 'no such flow' } },
        404,
      )
    }
    flow.dto.stage = 'confirmed'
    res.writeHead(204).end()
    return
  }
  if (
    method === 'POST' &&
    /\/accounts\/[^/]+\/verify\/[^/]+\/cancel$/.test(pathname)
  ) {
    const flowId = decodeURIComponent(pathname.split('/').at(-2))
    const accountId = pathname.split('/')[3]
    const flow = verifyFlows.get(`${accountId}\0${flowId}`)
    if (flow !== undefined) {
      flow.dto.stage = 'cancelled'
      flow.dto.cancel_reason = 'user cancelled'
    }
    res.writeHead(204).end()
    return
  }
  if (method === 'GET' && pathname === '/v1/invites') {
    return json(res, { data: [] })
  }
  if (method === 'GET' && pathname === '/v1/rooms') {
    if (roomsDelayMs > 0) {
      await sleep(roomsDelayMs)
    }
    if (roomsFail) {
      return json(
        res,
        { error: { code: 'unavailable', message: 'room list unavailable' } },
        503,
      )
    }
    const now = Date.now()
    // Synthetic filler for the windowing lane: enough rooms that only a slice
    // of them can be in the DOM. Appended with older activity than the three
    // fixtures, so recent-first sorting leaves those at the top and every other
    // spec still finds `E2E Room` on the first row.
    const filler = Array.from({ length: bulkRooms }, (_, i) => ({
      account_id: ACCOUNT_ID,
      account_user_id: USER_ID,
      room_id: `!bulk${i}:hs`,
      name: `Bulk Room ${String(i).padStart(4, '0')}`,
      last_activity_ts: now - 30 * 86_400_000 - i * 1000,
    }))
    return json(res, {
      data: [
        {
          account_id: ACCOUNT_ID,
          account_user_id: USER_ID,
          room_id: ROOM_ID,
          name: roomSettings.name ?? 'E2E Room',
          topic: roomSettings.topic ?? undefined,
          avatar_url: roomSettings.avatarUrl ?? undefined,
          last_activity_ts: now,
        },
        {
          account_id: ACCOUNT_ID,
          account_user_id: USER_ID,
          room_id: '!space-one:hs',
          name: 'E2E Space One',
          room_type: 'm.space',
          last_activity_ts: now - 1_000,
        },
        {
          account_id: ACCOUNT_ID,
          account_user_id: USER_ID,
          room_id: '!space-two:hs',
          name: 'E2E Space Two',
          room_type: 'm.space',
          last_activity_ts: now - 2_000,
        },
        {
          account_id: ACCOUNT_ID,
          account_user_id: USER_ID,
          room_id: '!long:hs',
          name: 'A Room With A Name Far Too Long For The Sidebar',
          last_activity_ts: now - 3_600_000,
        },
        {
          // No name and no alias: the title falls back to this room id, which
          // is longer than any sidebar and must ellipsize rather than clip.
          account_id: ACCOUNT_ID_2,
          account_user_id: USER_ID_2,
          room_id: LONG_ROOM_ID,
          last_activity_ts: now - 8 * 86_400_000,
        },
        ...filler,
      ].map(attachTags),
    })
  }
  if (method === 'GET' && /\/spaces\/graph$/.test(pathname)) {
    return json(res, {
      data: {
        links: [
          {
            parent_room_id: '!space-one:hs',
            child_room_id: ROOM_ID,
            source: 'child',
            canonical: false,
            origin_ts: 0,
          },
        ],
      },
    })
  }
  if (method === 'GET' && /\/spaces\/discovered$/.test(pathname)) {
    return json(res, { data: { memberships: [] } })
  }
  if (method === 'GET' && /\/space\/parents$/.test(pathname)) {
    return json(res, { data: [] })
  }
  // The paged hierarchy behind Room Information's children (ADR 0133 decision
  // 6). Space One is large enough to page: the joined seeded room first, then
  // unjoined rooms the space directory has named, then one it has not looked
  // up yet, so every display-precedence branch renders. Cursors are the
  // offset after the page; `limit` is honoured.
  if (method === 'GET' && /\/space\/hierarchy$/.test(pathname)) {
    const spaceId = decodeURIComponent(pathname.split('/').at(-3))
    const children = spaceId === '!space-one:hs' ? SPACE_ONE_HIERARCHY : []
    const cursor = url.searchParams.get('cursor')
    const from = cursor === null ? 0 : Number(cursor.slice('at-'.length))
    const limit = Number(url.searchParams.get('limit') ?? 100)
    const page = children.slice(from, from + limit)
    const end = from + page.length
    return json(res, {
      data: {
        room_id: spaceId,
        children: page,
        total_children: children.length,
        next_cursor: end < children.length ? `at-${end}` : null,
        discovery: {
          state: 'idle',
          support: 'supported',
          outcome: 'complete',
          failure: null,
          next_attempt_at: null,
          completed_at: 1_700_000_000_000,
          expires_at: Date.now() + 6 * 3_600_000,
          started_at: 1_700_000_000_000,
          page_limit: 50,
          pages: 3,
          rooms_cached: children.length - 2,
        },
      },
    })
  }
  // One unjoined room's summary (decision 8): whatever the hierarchy row for
  // it says, refreshed from the room-summary endpoint.
  if (method === 'GET' && /\/rooms\/[^/]+\/discovery$/.test(pathname)) {
    const roomId = decodeURIComponent(pathname.split('/').at(-2))
    const row = SPACE_ONE_HIERARCHY.find((child) => child.room_id === roomId)
    const eligible = row !== undefined && !row.joined
    return json(res, {
      data: {
        room_id: roomId,
        eligible,
        support: 'supported',
        refresh: { state: 'idle' },
        discovered: eligible
          ? discoveredSummary(
              roomId,
              row.discovered?.name ?? 'Unnamed room',
              'summary',
            )
          : null,
      },
    })
  }
  // The Room Information panel's state reads (ADR 0084). Unhandled, each one
  // rendered its section as "Could not load this section." in every run, so
  // nothing could assert on the panel and its three stray alerts made an
  // unscoped alert lookup ambiguous. The values describe the seeded room as
  // the rest of the fixture does: encrypted, invite-only, nothing pinned, and
  // neither tombstoned nor upgraded.
  if (method === 'GET' && /\/rooms\/[^/]+\/info$/.test(pathname)) {
    return json(res, {
      data: {
        encryption_algorithm: 'm.megolm.v1.aes-sha2',
        join_rule: 'invite',
        history_visibility: 'shared',
        guest_access: 'forbidden',
        member_counts: {
          joined: 2,
          invited: 1,
          observed_at: 1_700_000_000_000,
        },
      },
    })
  }
  // The typed detail reads behind Room Information (ADR 0133). Every snapshot
  // is cached except server ACL, whose absence the homeserver has confirmed,
  // so the panel shows real values and one spec default — never "Unknown".
  if (method === 'GET' && /\/rooms\/[^/]+\/metadata$/.test(pathname)) {
    const cached = (content) => ({
      status: 'available',
      content,
      invalid_fields: [],
      event_id: '$state',
      sender: '@alice:e2e.test',
      origin_ts: 1_700_000_000_000,
      redacted: null,
      absence_confirmed_at: null,
      absence_check: null,
    })
    return json(res, {
      data: {
        aliases: cached({
          alias: '#e2e:e2e.test',
          alt_aliases: ['#e2e-alt:e2e.test'],
        }),
        creation: cached({ room_version: '11', creator: null }),
        encryption: cached({ algorithm: 'm.megolm.v1.aes-sha2' }),
        guest_access: cached({ guest_access: 'forbidden' }),
        history_visibility: cached({ history_visibility: 'shared' }),
        join_rules: cached({ join_rule: 'invite' }),
        power_levels: {
          status: 'unknown',
          invalid_fields: [],
          absence_confirmed_at: null,
          absence_check: { state: 'idle' },
        },
        server_acl: {
          status: 'unknown',
          invalid_fields: [],
          absence_confirmed_at: 1_700_000_000_000,
          absence_check: { state: 'idle' },
        },
      },
    })
  }
  if (
    method === 'GET' &&
    /\/rooms\/[^/]+\/homeserver_details$/.test(pathname)
  ) {
    const fresh = {
      fetched_at: Date.now(),
      expires_at: Date.now() + 15 * 60_000,
      refresh: { state: 'idle' },
    }
    return json(res, {
      data: {
        local_aliases: {
          status: 'available',
          aliases: ['#e2e-local:e2e.test'],
          ...fresh,
        },
        directory_visibility: {
          status: 'available',
          visibility: 'private',
          ...fresh,
        },
      },
    })
  }
  if (method === 'GET' && /\/rooms\/[^/]+\/pinned$/.test(pathname)) {
    return json(res, { data: [] })
  }
  // Settings → Notifications' Matrix account notifications (ADR 0145 § 5). A
  // write is echoed without being kept, for the reason given for the room modes
  // below, so a setting it does not name comes back as it started.
  if (/^\/v1\/accounts\/[^/]+\/notification-settings$/.test(pathname)) {
    const both = (mode) => ({ encrypted: mode, unencrypted: mode })
    if (method === 'GET') {
      return json(res, {
        data: {
          defaults: { group: both('all'), one_to_one: both('all') },
          all_disabled: false,
          keywords: [],
        },
      })
    }
    if (method === 'PUT') {
      let raw = ''
      req.on('data', (chunk) => {
        raw += chunk
      })
      req.on('end', () => {
        const body = parseJsonBody(raw)
        const { group, one_to_one } = body.defaults ?? {}
        json(res, {
          data: {
            all_disabled: body.all_disabled ?? false,
            keywords: body.add_keyword === undefined ? [] : [body.add_keyword],
            defaults: {
              group: { ...both('all'), ...group },
              one_to_one: { ...both('all'), ...one_to_one },
            },
          },
        })
      })
      return
    }
  }
  // Room Information's Notifications section (ADR 0145 § 5). Every room is on
  // the default, and a write is echoed without being kept: this mock is one
  // process shared by every spec, and a kept mode would leak between them.
  if (/\/rooms\/[^/]+\/notification-mode$/.test(pathname)) {
    if (method === 'GET') {
      return json(res, { data: { mode: 'default', effective_mode: 'all' } })
    }
    if (method === 'PUT') {
      let raw = ''
      req.on('data', (chunk) => {
        raw += chunk
      })
      req.on('end', () => {
        const mode = parseJsonBody(raw).mode ?? 'default'
        json(res, {
          data: { mode, effective_mode: mode === 'default' ? 'all' : mode },
        })
      })
      return
    }
  }
  if (method === 'GET' && /\/rooms\/[^/]+\/upgrade$/.test(pathname)) {
    return json(res, { data: { tombstoned_to: null, upgraded_from: null } })
  }
  if (method === 'GET' && /\/rooms\/[^/]+\/members\/page$/.test(pathname)) {
    return json(res, {
      data: {
        members: [],
        next_cursor: null,
        total: 0,
        complete: true,
        roles: 'resolved',
        snapshot: { status: 'available', refresh: { state: 'idle' } },
      },
    })
  }
  if (method === 'GET' && /\/rooms\/[^/]+\/members$/.test(pathname)) {
    return json(res, { data: [] })
  }
  if (method === 'GET' && /\/rooms\/[^/]+\/threads$/.test(pathname)) {
    return json(res, { data: [] })
  }
  // The thread panel's own page. No seeded event has replies, so every thread
  // a spec opens (`?thread=%24root` is the usual one) is empty; unhandled, the
  // panel showed "unexpected server response" instead.
  if (
    method === 'GET' &&
    /\/rooms\/[^/]+\/threads\/[^/]+\/timeline$/.test(pathname)
  ) {
    return json(res, { data: { events: [], next_cursor: null } })
  }
  if (method === 'GET' && /\/rooms\/[^/]+\/timeline$/.test(pathname)) {
    if (timelineDelayMs > 0) {
      await sleep(timelineDelayMs)
    }
    // `at_ts` follows the real endpoint (the page at or before the timestamp,
    // newest-first, `limit`-sized) so jumps and forward paging are honest;
    // the un-jumped read keeps returning everything, as the other specs'
    // fixtures assume.
    const roomId = decodeURIComponent(pathname.split('/').at(-2))
    if (bridgeNoise !== null && roomId === SECOND_ROOM_ID) {
      // Newest first, `limit` at a time; the cursor is the offset from the
      // newest end, and `at_ts` bounds the page from above.
      const limit = Number(url.searchParams.get('limit') ?? 50)
      const atTs = url.searchParams.get('at_ts')
      const cursor = url.searchParams.get('cursor')
      let pool = [...bridgeNoise].reverse()
      if (atTs !== null) {
        pool = pool.filter((event) => event.origin_ts <= Number(atTs))
      }
      const from = cursor === null ? 0 : Number(cursor.slice('noise-'.length))
      const end = from + limit
      return json(res, {
        data: {
          events: pool.slice(from, end),
          next_cursor:
            atTs === null && end < pool.length ? `noise-${end}` : null,
        },
      })
    }
    if (timelineStall && roomId === ROOM_ID) {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.write('{"data":{"events":[')
      stalledResponses.add(res)
      res.on('close', () => stalledResponses.delete(res))
      return
    }
    const seeded = roomHistories.get(roomId) ?? timeline
    const withOwnImage =
      roomId === ROOM_ID && lightboxOwnImage
        ? [...seeded, LIGHTBOX_OWN_IMAGE]
        : seeded
    const history =
      bulkTimeline > 0
        ? [...synthTimeline(bulkTimeline), ...withOwnImage]
        : withOwnImage
    const atTs = url.searchParams.get('at_ts')
    if (atTs !== null) {
      const limit = Number(url.searchParams.get('limit') ?? 50)
      const pool = [...history]
        .sort((a, b) => b.origin_ts - a.origin_ts)
        .filter((event) => event.origin_ts <= Number(atTs))
      return json(res, {
        data: { events: pool.slice(0, limit), next_cursor: null },
      })
    }
    return json(res, { data: { events: history, next_cursor: null } })
  }
  // The media proxy: raw image bytes behind the bearer guard, mirroring the
  // real route's headers so the client's fetch → blob path is exercised.
  if (
    method === 'GET' &&
    /^\/v1\/media\/[^/]+\/[^/]+\/[^/]+(?:\/thumbnail)?$/.test(pathname)
  ) {
    res.writeHead(200, {
      'content-type': 'image/png',
      etag: '"e2eimg"',
      'accept-ranges': 'bytes',
      'x-content-type-options': 'nosniff',
    })
    res.end(PNG_1PX)
    return
  }
  if (method === 'GET' && /\/devices\/[^/]+\/state\/[^/]+$/.test(pathname)) {
    const namespace = pathname.split('/').pop()
    return json(res, { data: { namespace, entries: {} } })
  }
  if (method === 'PUT' && /\/devices\/[^/]+\/state\/[^/]+$/.test(pathname)) {
    return json(res, { data: { updated_at: new Date().toISOString() } })
  }
  // Outbound read receipt (ADR 0067): accepted, nothing to echo back.
  if (method === 'POST' && /\/rooms\/[^/]+\/read$/.test(pathname)) {
    return json(res, { data: {} })
  }
  // Outbound typing notice (ADR 0068 M19a). Echo it to every tab as an
  // ephemeral passthrough attributed to a *peer* user, so another tab renders
  // the indicator — a tab filters its own user id out of its own view, so
  // echoing the sender's id would show nothing.
  if (method === 'PUT' && /\/rooms\/[^/]+\/typing$/.test(pathname)) {
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      const typing = parseJsonBody(raw).typing === true
      broadcast({
        type: 'ephemeral.passthrough',
        account_id: ACCOUNT_ID,
        payload: {
          room_id: ROOM_ID,
          event_type: 'm.typing',
          content: { user_ids: typing ? [USER_ID_2] : [] },
        },
      })
      json(res, { data: {} })
    })
    return
  }
  if (
    method === 'POST' &&
    /\/rooms\/[^/]+\/events\/[^/]+\/reactions$/.test(pathname)
  ) {
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      const key = parseJsonBody(raw).key
      const eventId = decodeURIComponent(pathname.split('/').at(-2))
      const event = events.get(eventId)
      if (event === undefined || typeof key !== 'string') {
        return json(res, { error: 'not_found' }, 404)
      }
      const reactionId = `$reaction-${randomUUID()}:hs`
      event.reactions = {
        ...(event.reactions ?? {}),
        [key]: {
          count: 1,
          me: true,
          senders: [USER_ID],
          my_event_ids: [reactionId],
        },
      }
      json(res, { data: { event_id: reactionId } })
    })
    return
  }
  if (method === 'GET' && /\/events\/[^/]+$/.test(pathname)) {
    const id = decodeURIComponent(pathname.split('/').pop())
    const event = events.get(id)
    return event
      ? json(res, { data: event })
      : json(res, { error: 'not_found' }, 404)
  }
  // Room settings (ADR 0068 M19d). `power_levels` is a read the client makes
  // on every Room Information open, to decide whether to offer editing.
  if (method === 'GET' && /\/rooms\/[^/]+\/power_levels$/.test(pathname)) {
    return json(res, {
      data: {
        ban: 50,
        invite: 0,
        kick: 50,
        redact: 50,
        events_default: 0,
        state_default: 50,
        users_default: 0,
        users: { [USER_ID]: ownPowerLevel },
      },
    })
  }
  if (method === 'PUT' && /\/rooms\/[^/]+\/(name|topic)$/.test(pathname)) {
    const field = pathname.endsWith('/name') ? 'name' : 'topic'
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      const request = parseJsonBody(raw)
      // An empty string is the documented clear signal, not a no-op.
      roomSettings[field] = request[field] === '' ? null : request[field]
      json(res, { data: {} })
    })
    return
  }
  if (method === 'PUT' && /\/rooms\/[^/]+\/avatar$/.test(pathname)) {
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      const request = parseJsonBody(raw)
      const staged = uploads.get(request.upload_id)
      if (staged === undefined) {
        return json(
          res,
          { error: { code: 'not_found', message: 'unknown upload' } },
          404,
        )
      }
      // The real server refuses an upload with no declared image type; a
      // client that validates first should never reach this.
      if (!(staged.contentType ?? '').startsWith('image/')) {
        return json(
          res,
          {
            error: {
              code: 'bad_request',
              message: 'image uploads must have an image/* content type',
            },
          },
          400,
        )
      }
      roomSettings.avatarUrl = `mxc://hs/${request.upload_id}`
      json(res, { data: {} })
    })
    return
  }
  if (method === 'DELETE' && /\/rooms\/[^/]+\/avatar$/.test(pathname)) {
    roomSettings.avatarUrl = null
    return json(res, { data: {} })
  }

  // The two-step media send (ADR 0059/0065): stage raw bytes, then claim the
  // staged id. Staging records what actually arrived — the query metadata, the
  // content type, and the byte count — so the spec can assert a real browser
  // put the file's bytes on the wire, which jsdom cannot prove.
  if (method === 'POST' && /\/media\/uploads$/.test(pathname)) {
    const chunks = []
    const held = heldUploads
    let received = 0
    req.on('data', (chunk) => {
      chunks.push(chunk)
      received += chunk.length
      if (held !== null && !held.released && received >= UPLOAD_HOLD_BYTES) {
        req.pause()
        held.requests.push(req)
      }
    })
    req.on('end', () => {
      const bytes = Buffer.concat(chunks)
      const uploadId = randomUUID()
      uploads.set(uploadId, {
        kind: url.searchParams.get('kind'),
        filename: url.searchParams.get('filename'),
        contentType: req.headers['content-type'] ?? null,
        bytes,
      })
      json(res, {
        data: {
          upload_id: uploadId,
          kind: url.searchParams.get('kind'),
          filename: url.searchParams.get('filename'),
          content_type: req.headers['content-type'] ?? null,
          size_bytes: bytes.length,
          expires_at: new Date(Date.now() + 3_600_000).toISOString(),
        },
      })
    })
    return
  }
  const mediaReceipt = pathname.match(
    /^(.*\/rooms\/[^/]+)\/send-media\/status\/([^/]+)$/,
  )
  if (method === 'GET' && mediaReceipt) {
    const eventId = confirmedMedia.get(`${mediaReceipt[1]}/${mediaReceipt[2]}`)
    return eventId === undefined
      ? json(res, { error: { code: 'send_outcome_unconfirmed' } }, 409)
      : json(res, { data: { event_id: eventId } })
  }
  if (method === 'POST' && /\/rooms\/[^/]+\/send-media$/.test(pathname)) {
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      const request = parseJsonBody(raw)
      const staged = uploads.get(request.upload_id)
      if (staged === undefined) {
        return json(
          res,
          { error: { code: 'not_found', message: 'unknown upload' } },
          404,
        )
      }
      // The real server uses the caption as the body, falling back to the
      // staged filename — the rule the client's local echo mirrors.
      const body = request.caption ?? staged.filename
      const eventId = `$${createHash('sha1')
        .update(body + Date.now())
        .digest('hex')
        .slice(0, 16)}:hs`
      const event = makeEvent(body, eventId)
      event.content = {
        msgtype: staged.kind === 'image' ? 'm.image' : 'm.file',
        body,
        filename: staged.filename,
        url: 'mxc://hs/e2eimg',
        info: {
          mimetype: staged.contentType,
          size: staged.bytes.length,
        },
      }
      events.set(eventId, event)
      if (request.txn_id !== undefined)
        confirmedMedia.set(
          `${pathname.slice(0, -'/send-media'.length)}/${request.txn_id}`,
          eventId,
        )
      // Deliberately *not* pushed onto `timeline`, unlike a text send. The
      // server outlives a single spec file (`reuseExistingServer`), so a sent
      // image appended to the seeded history would still be there for every
      // later spec — and `media.spec.ts`, which asserts on the seeded image,
      // would be reading this one. The live broadcast plus the `/events/:id`
      // lookup is all this lane needs; it never reloads.
      broadcast({
        type: 'timeline.event',
        account_id: ACCOUNT_ID,
        payload: event,
      })
      json(res, { data: { event_id: eventId } })
    })
    return
  }
  const isReceipt = /\/rooms\/[^/]+\/send-status\/[^/]+$/.test(pathname)
  if (method === 'GET' && isReceipt) {
    const receipt = messageReceipts.get(pathname)
    return receipt === undefined
      ? json(res, { error: { code: 'message_send_not_found' } }, 404)
      : json(res, { data: { event_id: receipt.eventId } })
  }
  if (
    method === 'POST' &&
    (isReceipt || /\/rooms\/[^/]+\/send$/.test(pathname))
  ) {
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      const request = parseJsonBody(raw)
      const message = isReceipt ? request.message : request
      if (
        !message ||
        (isReceipt && !['text', 'sticker'].includes(request.kind))
      )
        return json(res, { error: { code: 'bad_request' } }, 400)
      const previous = isReceipt ? messageReceipts.get(pathname) : undefined
      if (previous !== undefined)
        return previous.request === JSON.stringify(request)
          ? json(res, { data: { event_id: previous.eventId } })
          : json(res, { error: { code: 'conflict' } }, 409)
      const body = (message.body ?? '').toString()
      const eventId = `$${createHash('sha1')
        .update(body + Date.now())
        .digest('hex')
        .slice(0, 16)}:hs`
      const event = makeEvent(body, eventId)
      if (request.kind === 'sticker') {
        event.type = 'm.sticker'
        event.content = { body, url: message.url, info: message.info }
      }
      if (message.thread_root || message.reply_to) {
        event.relates_to = {
          ...(message.thread_root && {
            rel_type: 'm.thread',
            event_id: message.thread_root,
          }),
          ...(message.reply_to && {
            'm.in_reply_to': { event_id: message.reply_to },
          }),
        }
      }
      events.set(eventId, event)
      timeline.push(event)
      if (isReceipt)
        messageReceipts.set(pathname, {
          eventId,
          request: JSON.stringify(request),
        })
      // A disconnected tab misses the live broadcast and reads the receipt later.
      broadcast({
        type: 'timeline.event',
        account_id: ACCOUNT_ID,
        payload: event,
      })
      json(res, { data: { event_id: eventId } })
    })
    return
  }
  // Search over everything in the room history (ADR 0039's semantics, small):
  // AND'd case-insensitive term match on `body`, the narrowing filters, and
  // an offset cursor — enough for the M-W10 overlay's paging and deep links.
  if (method === 'GET' && pathname === '/v1/search') {
    if (searchDisabled) {
      return json(
        res,
        { error: { code: 'unavailable', message: 'search is disabled' } },
        503,
      )
    }
    const q = url.searchParams.get('q') ?? ''
    const roomId = url.searchParams.get('room_id')
    const accountId = url.searchParams.get('account_id')
    const sender = url.searchParams.get('sender')?.toLowerCase()
    const from = Number(url.searchParams.get('from') ?? NaN)
    const to = Number(url.searchParams.get('to') ?? NaN)
    const limit = Number(url.searchParams.get('limit') ?? 50)
    const offset = Number(url.searchParams.get('cursor') ?? 0)
    const terms = q.toLowerCase().split(/\s+/).filter(Boolean)
    const matches = timeline.filter(
      (event) =>
        typeof event.body === 'string' &&
        terms.every((term) => event.body.toLowerCase().includes(term)) &&
        (roomId === null || event.room_id === roomId) &&
        (accountId === null || event.account_id === accountId) &&
        (sender === undefined || event.sender.toLowerCase().includes(sender)) &&
        (Number.isNaN(from) || event.origin_ts >= from) &&
        (Number.isNaN(to) || event.origin_ts <= to),
    )
    const sort = url.searchParams.get('sort') ?? 'relevance'
    if (sort === 'newest' || sort === 'oldest') {
      const direction = sort === 'newest' ? -1 : 1
      // Mock scores are equal; use an explicit secondary key across pages.
      matches.sort(
        (a, b) =>
          direction * (a.origin_ts - b.origin_ts) ||
          (a.event_id < b.event_id ? -1 : a.event_id > b.event_id ? 1 : 0),
      )
    }
    const page = matches.slice(offset, offset + limit)
    return json(res, {
      data: {
        results: page.map((event) => ({ event, score: 1 })),
        total: matches.length,
        next_cursor:
          offset + limit < matches.length ? String(offset + limit) : null,
      },
    })
  }
  // Favourite pins (ADR 0103). A 404 here is not a quiet miss: the client
  // writes the tag optimistically and rolls it back when the response is not
  // ok, so the room-list separator never stays. Echoing the tag on the next
  // `/v1/rooms` keeps a refresh from undoing the same pin.
  const tagRoute = pathname.match(
    /^\/v1\/accounts\/([^/]+)\/rooms\/([^/]+)\/tags\/([^/]+)$/,
  )
  if (tagRoute !== null && (method === 'PUT' || method === 'DELETE')) {
    // Decoded like every other room route: the client encodes the `:` in a
    // room id, and `/v1/rooms` looks the tags up by the plain id.
    const [accountId, roomId, tag] = tagRoute.slice(1).map(decodeURIComponent)
    if (method === 'DELETE') {
      removeRoomTag(accountId, roomId, tag)
      return json(res, { data: { updated_at: new Date().toISOString() } })
    }
    let raw = ''
    req.on('data', (chunk) => {
      raw += chunk
    })
    req.on('end', () => {
      const request = parseJsonBody(raw)
      setRoomTag(accountId, roomId, tag, request.order)
      json(res, { data: { updated_at: new Date().toISOString() } })
    })
    return
  }
  return json(res, { error: 'unhandled' }, 404)
}

const server = createServer((req, res) => {
  req.url = stripBasePath(req.url)
  const url = new URL(req.url, `http://${req.headers.host}`)
  // Test-only control surface, deliberately outside `/v1` so it can never be
  // mistaken for app API. Killing every socket without a close frame is the
  // rude disconnect a client must survive: the tab should show `Reconnecting…`
  // and heal by backoff + gap-fill.
  // How many synthetic rooms `/v1/rooms` pads its fixtures with. Zero by
  // default, so every other spec sees the three it always has.
  if (req.method === 'POST' && url.pathname === '/__e2e/bulk-rooms') {
    bulkRooms = Number(url.searchParams.get('count') ?? 0)
    roomTags.clear()
    return json(res, { data: { bulk_rooms: bulkRooms } })
  }
  if (
    req.method === 'POST' &&
    url.pathname === '/__e2e/reset-message-gestures'
  ) {
    messageGesturePreference = null
    return json(res, { data: { reset: true } })
  }
  // Drop everything tests have sent, keeping the seeded fixture. A spec whose
  // assertions depend on how much history sits after its own sends calls this
  // once up front, so a cross-browser run does not hand the second engine the
  // first engine's traffic. See `SEEDED_TIMELINE_LENGTH`.
  //
  // Opt-in, and deliberately so: the only caller is `search.spec.ts`'s
  // `beforeAll`, because it is the only spec asserting on history *depth* rather
  // than on the presence of its own nonce'd messages. Every other spec is
  // indifferent to accumulated traffic, and resetting globally would break the
  // specs that deliberately send and then look for what they sent. If a second
  // spec ever starts counting history length, it should call this too — and if a
  // third does, that is the point to promote it to a shared fixture rather than
  // let each spec remember.
  // What the client actually wrote, and a lever to demote it. Mirrors
  // `/__e2e/uploads`: the unit tests cannot prove a real browser round trip.
  if (req.method === 'GET' && url.pathname === '/__e2e/room-settings') {
    return json(res, { data: roomSettings })
  }
  if (req.method === 'POST' && url.pathname === '/__e2e/power-level') {
    ownPowerLevel = Number(url.searchParams.get('level') ?? 100)
    roomSettings.name = null
    roomSettings.topic = null
    roomSettings.avatarUrl = null
    return json(res, { data: { ownPowerLevel } })
  }
  if (req.method === 'POST' && url.pathname === '/__e2e/reset-timeline') {
    const dropped = timeline.length - SEEDED_TIMELINE_LENGTH
    timeline.length = SEEDED_TIMELINE_LENGTH
    return json(res, { data: { dropped } })
  }
  // Whether the second room serves the bridged, cursor-paged history; see
  // `bridgeNoise`. The spec that sets this must reset it.
  if (req.method === 'POST' && url.pathname === '/__e2e/bridge-noise') {
    bridgeNoise =
      url.searchParams.get('enabled') === 'true'
        ? bridgeNoiseHistory(Date.now())
        : null
    return json(res, { data: { bridge_noise: bridgeNoise !== null } })
  }
  // How many synthetic message events the timeline GET prepends. Zero by
  // default; the perf lane raises it to mount a long, un-windowed timeline.
  if (req.method === 'POST' && url.pathname === '/__e2e/bulk-timeline') {
    bulkTimeline = Number(url.searchParams.get('count') ?? 0)
    return json(res, { data: { bulk_timeline: bulkTimeline } })
  }
  // How long the timeline GET holds its answer: `?hold=brief|typical|slow|held`,
  // anything else meaning no hold. The spec that sets this must reset it, since
  // the mock is one process shared by every spec.
  // Whether the room-list GET fails, so a spec can prove cached rows survive a
  // refresh that does not land. The spec that sets this must reset it.
  if (req.method === 'POST' && url.pathname === '/__e2e/rooms-fail') {
    roomsFail = url.searchParams.get('fail') === 'true'
    return json(res, { data: { rooms_fail: roomsFail } })
  }
  // How long the room-list GET holds its answer; see `/__e2e/timeline-delay`.
  if (req.method === 'POST' && url.pathname === '/__e2e/rooms-delay') {
    roomsDelayMs = timelineHoldMs(url.searchParams.get('hold'))
    return json(res, { data: { rooms_delay_ms: roomsDelayMs } })
  }
  if (req.method === 'POST' && url.pathname === '/__e2e/timeline-stall') {
    setTimelineStall(url.searchParams.get('enabled') === 'true')
    return json(res, { data: { timeline_stall: timelineStall } })
  }
  if (req.method === 'POST' && url.pathname === '/__e2e/timeline-delay') {
    timelineDelayMs = timelineHoldMs(url.searchParams.get('hold'))
    return json(res, { data: { timeline_delay_ms: timelineDelayMs } })
  }
  // Adds one current-user image only for the narrow-toolbar regression. The
  // reset keeps this shared mock from perturbing unrelated specs.
  if (req.method === 'POST' && url.pathname === '/__e2e/lightbox-own-image') {
    lightboxOwnImage = url.searchParams.get('enabled') === 'true'
    return json(res, { data: { lightbox_own_image: lightboxOwnImage } })
  }
  if (req.method === 'POST' && url.pathname === '/__e2e/upload-hold') {
    if (heldUploads !== null) {
      heldUploads.released = true
      for (const request of heldUploads.requests) request.resume()
    }
    heldUploads =
      url.searchParams.get('enabled') === 'true'
        ? { released: false, requests: [] }
        : null
    return json(res, { ok: true })
  }
  // What the browser actually staged. The unit tests cannot assert the upload's
  // *bytes* — under jsdom a `File` is not undici's `Blob`, so the body never
  // survives the hop — so the real browser proves it here instead.
  if (req.method === 'GET' && url.pathname === '/__e2e/uploads') {
    return json(res, {
      data: [...uploads.values()].map((upload) => ({
        kind: upload.kind,
        filename: upload.filename,
        content_type: upload.contentType,
        size_bytes: upload.bytes.length,
        // A digest, not the bytes: media is binary, and any text encoding of it
        // would be lossy — an equal digest is exact byte identity.
        sha1: createHash('sha1').update(upload.bytes).digest('hex'),
      })),
    })
  }
  // The newest staged upload with this filename, as its raw bytes, for a
  // spec that must look at them: a video poster that is solid black has the
  // right size and type, and only its pixels give it away. A route capture
  // cannot stand in, because Playwright's WebKit exposes no Blob body.
  if (req.method === 'GET' && url.pathname === '/__e2e/upload-bytes') {
    const name = url.searchParams.get('filename')
    const upload = [...uploads.values()]
      .filter((u) => u.filename === name)
      .at(-1)
    if (upload === undefined) return json(res, { error: 'no such upload' }, 404)
    res.writeHead(200, {
      'content-type': upload.contentType ?? 'application/octet-stream',
    })
    res.end(upload.bytes)
    return
  }
  if (req.method === 'GET' && url.pathname === '/__e2e/qr-submission') {
    return json(res, {
      data: {
        expected: QR_BINARY_BASE64,
        submitted: submittedQrBase64,
      },
    })
  }
  // Stands in for the user approving at the authorization server, which no
  // spec can reach: moves the open browser sign-in to the stage named.
  if (req.method === 'POST' && url.pathname === '/__e2e/browser-sign-in') {
    const stage = url.searchParams.get('stage')
    if (stage === null) {
      browserFlow = null
      replacedBrowserFlow = null
    } else if (browserFlow !== null) {
      browserFlow = {
        flow_id: browserFlow.flow_id,
        expected_user_id: browserFlow.expected_user_id,
        stage,
        ...(stage === 'done' ? { account_id: ACCOUNT_ID } : {}),
        ...(stage === 'failed'
          ? { error_code: url.searchParams.get('error_code') }
          : {}),
      }
    }
    return json(res, { data: browserFlow })
  }
  if (req.method === 'POST' && url.pathname === '/__e2e/search-503') {
    searchDisabled = url.searchParams.get('disabled') === 'true'
    return json(res, { data: { search_disabled: searchDisabled } })
  }
  // What build the origin claims to serve. Unset (the default), `/version.json`
  // comes from `dist/` like any other file, so every other spec sees the build
  // it is actually running and no spec is surprised by a reload. Setting it is
  // how a spec stages a deploy without rebuilding (ADR 0087). The spec that
  // sets it must reset it — the mock is one process shared by every spec.
  if (req.method === 'POST' && url.pathname === '/__e2e/version') {
    const version = url.searchParams.get('version')
    versionOverride =
      version === null || version === ''
        ? null
        : {
            release: url.searchParams.get('release') ?? '0.0.0-e2e',
            version,
            builtAt: new Date(0).toISOString(),
          }
    return json(res, { data: { version: versionOverride } })
  }
  if (req.method === 'GET' && url.pathname === '/version.json') {
    if (versionOverride === null) {
      return void serveStatic(res, url.pathname)
    }
    res.writeHead(200, {
      'content-type': 'application/json',
      'cache-control': 'no-store',
    })
    return res.end(JSON.stringify(versionOverride))
  }
  if (req.method === 'POST' && url.pathname === '/__e2e/verify-reset') {
    resetVerifyState()
    return json(res, { data: { reset: true } })
  }
  if (req.method === 'POST' && url.pathname === '/__e2e/verify-devices') {
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      const body = parseJsonBody(raw)
      verifyDevices.set(body.account_id, {
        user_id: body.user_id ?? USER_ID,
        devices: body.devices ?? [],
      })
      json(res, { data: { ok: true } })
    })
    return
  }
  if (req.method === 'POST' && url.pathname === '/__e2e/push-verification') {
    let raw = ''
    req.on('data', (chunk) => (raw += chunk))
    req.on('end', () => {
      const body = parseJsonBody(raw)
      const accountId = body.account_id ?? ACCOUNT_ID
      const flowId = body.flow_id ?? `flow-${randomUUID()}`
      const kind = body.kind ?? 'requested'
      const userId = body.user_id ?? USER_ID
      // An explicit null is a cross-user flow, which names no device.
      const deviceId = body.device_id === undefined ? 'ELEMENT' : body.device_id
      const type =
        kind === 'sas'
          ? 'verification.sas'
          : kind === 'done'
            ? 'verification.done'
            : kind === 'cancelled'
              ? 'verification.cancelled'
              : 'verification.requested'
      const dto = {
        flow_id: flowId,
        user_id: userId,
        device_id: deviceId,
        stage:
          kind === 'sas'
            ? 'keys_exchanged'
            : kind === 'done'
              ? 'done'
              : kind === 'cancelled'
                ? 'cancelled'
                : 'requested',
        emoji: kind === 'sas' ? SAS_EMOJI : null,
        decimals: kind === 'sas' ? [1, 2, 3] : null,
        cancel_reason:
          kind === 'cancelled' ? (body.reason ?? 'cancelled') : null,
        needs_accept: kind === 'requested',
      }
      verifyFlows.set(`${accountId}\0${flowId}`, { account_id: accountId, dto })
      const payload = {
        flow_id: flowId,
        user_id: userId,
        device_id: deviceId,
      }
      if (kind === 'requested') {
        payload.needs_accept = true
      }
      if (kind === 'sas') {
        payload.emoji = SAS_EMOJI
        payload.decimals = [1, 2, 3]
      }
      if (kind === 'cancelled') {
        payload.reason = dto.cancel_reason
      }
      broadcast({ type, account_id: accountId, payload })
      json(res, { data: { flow_id: flowId, type } })
    })
    return
  }
  if (req.method === 'POST' && url.pathname === '/__e2e/drop-sockets') {
    const blockMs = Number(url.searchParams.get('block_ms') ?? 0)
    blockUpgradesUntil = Date.now() + blockMs
    for (const socket of sockets) {
      socket.destroy()
    }
    sockets.clear()
    return json(res, { data: { dropped: true, block_ms: blockMs } })
  }
  if (req.method === 'GET' && url.pathname === '/__e2e/socket-open') {
    const probe = url.searchParams.get('probe')
    const open =
      probe !== null &&
      [...sockets].some((socket) => socketProbeIds.get(socket) === probe)
    return json(res, { data: { open } })
  }
  if (url.pathname.startsWith('/v1/')) {
    // Same failure mode one layer up: an `async` handler's rejection is an
    // unhandled rejection, which Node also answers by exiting.
    void handleApi(req, res, url).catch((error) => {
      console.error('mock backend: handleApi failed', error)
      if (!res.headersSent) {
        json(
          res,
          { error: { code: 'mock_failure', message: String(error) } },
          500,
        )
      }
    })
  } else {
    void serveStatic(res, url.pathname)
  }
})

// WebSocket upgrade: RFC 6455 handshake echoing the benign `axon` subprotocol
// (the #238 contract) and registering the socket for broadcast. The app sends
// data over REST, so the only client frame consumed here is Close.
const WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11'
const WS_CLOSE_FRAME = Buffer.from([0x88, 0x00])
const MAX_CLIENT_FRAME_PAYLOAD_BYTES = 125
const MAX_CLIENT_BUFFER_BYTES = 2 * (14 + MAX_CLIENT_FRAME_PAYLOAD_BYTES)
const socketProbeIds = new WeakMap()

function clientFrameLength(buffer) {
  if (buffer.length < 2) return null

  const shortLength = buffer[1] & 0x7f
  let headerLength = 2
  let payloadLength = shortLength
  if (shortLength === 126) {
    if (buffer.length < 4) return null
    headerLength = 4
    payloadLength = buffer.readUInt16BE(2)
  } else if (shortLength === 127) {
    if (buffer.length < 10) return null
    const wideLength = buffer.readBigUInt64BE(2)
    if (wideLength > BigInt(MAX_CLIENT_FRAME_PAYLOAD_BYTES)) return -1
    headerLength = 10
    payloadLength = Number(wideLength)
  }

  const masked = (buffer[1] & 0x80) !== 0
  if (!masked || payloadLength > MAX_CLIENT_FRAME_PAYLOAD_BYTES) return -1
  return headerLength + 4 + payloadLength
}

server.on('upgrade', (req, socket) => {
  req.url = stripBasePath(req.url)
  if (Date.now() < blockUpgradesUntil) {
    socket.destroy()
    return
  }
  const key = req.headers['sec-websocket-key']
  const accept = createHash('sha1')
    .update(key + WS_GUID)
    .digest('base64')
  const offered = (req.headers['sec-websocket-protocol'] ?? '')
    .split(',')
    .map((s) => s.trim())
  const lines = [
    'HTTP/1.1 101 Switching Protocols',
    'Upgrade: websocket',
    'Connection: Upgrade',
    `Sec-WebSocket-Accept: ${accept}`,
  ]
  if (offered.includes('axon')) {
    lines.push('Sec-WebSocket-Protocol: axon')
  }
  socket.write(lines.join('\r\n') + '\r\n\r\n')
  sockets.add(socket)
  const probe = new URL(req.url ?? '/', 'http://localhost').searchParams.get(
    'probe',
  )
  if (probe !== null) socketProbeIds.set(socket, probe)

  let clientBuffer = Buffer.alloc(0)
  socket.on('data', (data) => {
    // The app never sends data over the live bus, but the browser does send a
    // Close frame when a page or context is torn down. Complete that handshake
    // so Firefox can release the connection immediately instead of retaining
    // each test's half-closed socket until its network timeout.
    if (clientBuffer.length + data.length > MAX_CLIENT_BUFFER_BYTES) {
      sockets.delete(socket)
      socket.destroy()
      return
    }
    clientBuffer = Buffer.concat([clientBuffer, data])
    while (clientBuffer.length > 0) {
      const frameLength = clientFrameLength(clientBuffer)
      if (frameLength === null) return
      if (frameLength < 0) {
        sockets.delete(socket)
        socket.destroy()
        return
      }
      if (clientBuffer.length < frameLength) return

      const opcode = clientBuffer[0] & 0x0f
      clientBuffer = clientBuffer.subarray(frameLength)
      if (opcode === 0x08) {
        sockets.delete(socket)
        socket.end(WS_CLOSE_FRAME)
        return
      }
    }
  })
  socket.on('close', () => {
    sockets.delete(socket)
  })
  socket.on('error', () => {
    sockets.delete(socket)
  })
})

// Last resort. Staying up with a logged error beats exiting: a mock that
// disappears takes the rest of the lane with it and reports the failure
// against whichever spec was unlucky, while a logged one names itself in the
// webServer output.
process.on('uncaughtException', (error) => {
  console.error('mock backend: uncaught exception', error)
})
process.on('unhandledRejection', (error) => {
  console.error('mock backend: unhandled rejection', error)
})

/**
 * Refuse a `dist/` built to talk to some other server (#286). Such a bundle
 * never calls this mock: every spec then times out waiting for a socket that
 * never connects, and only the browser console says why. The build records
 * its `VITE_AXON_SERVER_URL` in `version.json` as `apiBase`. A same-origin
 * base (the default, `null`) is fine, and so is one that resolves to this
 * mock. An older `dist/` without the field cannot be checked, so it is served
 * as before.
 */
async function assertDistTargetsThisMock() {
  const origin = `http://127.0.0.1:${PORT}`
  let apiBase
  try {
    ;({ apiBase } = JSON.parse(
      await readFile(join(DIST, 'version.json'), 'utf8'),
    ))
  } catch {
    return
  }
  if (typeof apiBase !== 'string') {
    return
  }
  let target
  try {
    target = new URL(apiBase, origin).origin
  } catch {
    target = null
  }
  if (target === origin) {
    return
  }
  console.error(
    `mock backend: dist/ was built with VITE_AXON_SERVER_URL=${apiBase}, so ` +
      'the app would call that server instead of this mock. Rebuild without ' +
      'it: `pnpm build` (unset the variable, and check .env files).',
  )
  process.exit(1)
}

await assertDistTargetsThisMock()

server.listen(PORT, '127.0.0.1', () => {
  console.log(
    `mock axon backend on http://127.0.0.1:${PORT}${BASE_PATH === '' ? '' : ` under ${BASE_PATH}`}`,
  )
})
