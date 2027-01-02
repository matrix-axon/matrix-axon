import { useEffect, useId, useRef, useState } from 'preact/hooks'
import { LeaveRoomPrompt } from '../../components/leave-room'
import { RoomAvatar, roomAvatarColor } from '../../components/RoomAvatar'
import { useServices } from '../../services'
import {
  EMPTY_IMAGE_PACKS,
  packKey,
  type ImagePack,
  type ImagePackRef,
  type ImagePackUsage,
} from '../../stores/image-packs'
import {
  isPackRoom,
  roomKey,
  roomTitle,
  type RoomDto,
} from '../../stores/room-list'
import { readAccountProfile } from './accounts/AccountProfileEditor'

/**
 * Settings → Emoji & stickers (ADR 0156 § 7): each account's image packs, and
 * which of them every room offers. The tabs and the menu leave the page out
 * when the server cannot manage packs, but its path still opens.
 */
export function EmojiPage() {
  const { capabilities } = useServices()
  const supported = capabilities.imagePackManagement.value
  // Asks only when the answer is not known, as after a request that failed.
  useEffect(() => capabilities.refresh(), [capabilities])
  return (
    <section class="panel">
      <h2>Emoji and sticker packs</h2>
      {supported === true ? (
        <Packs />
      ) : supported === false ? (
        <p class="muted">
          This Axon server cannot manage packs. Update it to use this page.
        </p>
      ) : (
        <>
          <p class="muted">Checking what this Axon server supports…</p>
          <button
            type="button"
            class="ghost"
            onClick={() => capabilities.refresh()}
          >
            Check again
          </button>
        </>
      )}
    </section>
  )
}

function Packs() {
  const { accounts, imagePacks } = useServices()
  const active = accounts.accounts.value.filter(
    (account) => account.state === 'active',
  )
  const several = active.length > 1
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(new Set())
  // Every account opened so far: one that is closed again keeps its packs, so
  // opening it once more does not load them anew.
  const [opened, setOpened] = useState<ReadonlySet<string>>(new Set())
  const toggle = (accountId: string) => {
    setOpened((current) => new Set(current).add(accountId))
    setExpanded((current) => {
      const next = new Set(current)
      if (!next.delete(accountId)) next.add(accountId)
      return next
    })
  }

  const ids = active
    .map((account) => account.account_id)
    .filter((accountId) => !several || opened.has(accountId))
    .join(' ')
  useEffect(() => {
    imagePacks.show(ids === '' ? [] : ids.split(' '))
  }, [imagePacks, ids])
  // Leaving the page stops showing the accounts, so returning reads again.
  useEffect(() => () => imagePacks.show([]), [imagePacks])

  if (active.length === 0) {
    if (accounts.loading.value) return <p class="muted">Loading accounts…</p>
    return accounts.error.value === null ? (
      <p class="muted">
        No signed-in Matrix accounts. Sign in to one under Accounts.
      </p>
    ) : (
      <div role="alert">
        <p class="error">Could not load the accounts: {accounts.error.value}</p>
        <button
          type="button"
          class="ghost"
          onClick={() => void accounts.refresh()}
        >
          Retry
        </button>
      </div>
    )
  }

  return (
    <>
      <p class="muted">
        A pack is offered in the room that holds it. Check it under{' '}
        <strong>Use in all rooms</strong> to have it everywhere. This is saved
        to your Matrix account, so it applies on all devices and in other Matrix
        apps that support packs.
      </p>
      {several
        ? active.map((account) => (
            <AccountSection
              key={account.account_id}
              accountId={account.account_id}
              userId={account.user_id}
              expanded={expanded.has(account.account_id)}
              opened={opened.has(account.account_id)}
              onToggle={() => toggle(account.account_id)}
            />
          ))
        : active.map((account) => (
            <AccountPacks
              key={account.account_id}
              accountId={account.account_id}
              userId={account.user_id}
              heading="h3"
            />
          ))}
    </>
  )
}

/** One of several accounts: its name, which opens and closes its packs. */
function AccountSection({
  accountId,
  userId,
  expanded,
  opened,
  onToggle,
}: {
  accountId: string
  userId: string
  expanded: boolean
  /** Whether it has been expanded before, and so has packs to keep. */
  opened: boolean
  onToggle: () => void
}) {
  const { api } = useServices()
  const id = useId()
  const [displayName, setDisplayName] = useState('')
  useEffect(() => {
    const controller = new AbortController()
    void readAccountProfile(api, accountId, userId, controller.signal).then(
      (profile) => {
        if (!controller.signal.aborted) {
          setDisplayName(profile.display_name?.trim() ?? '')
        }
      },
      () => {
        // The Matrix ID names the account well enough.
      },
    )
    return () => controller.abort()
  }, [api, accountId, userId])
  const named = displayName !== '' && displayName !== userId

  return (
    <div class="image-packs-account">
      <h3>
        <button
          type="button"
          class="account-section-toggle"
          aria-expanded={expanded}
          aria-controls={id}
          onClick={onToggle}
        >
          <span class="image-packs-account-name">
            {named && <bdi>{displayName}</bdi>}{' '}
            <bdi class={named ? 'muted' : undefined}>{userId}</bdi>
          </span>
          <span aria-hidden="true" />
        </button>
      </h3>
      <div id={id} hidden={!expanded}>
        {opened && (
          <AccountPacks accountId={accountId} userId={userId} heading="h4" />
        )}
      </div>
    </div>
  )
}

/**
 * Who made each of these rooms, or `null` where that could not be read. A
 * listed pack says whether its room is the account's own, but the account's
 * own room is still there when its last pack is not. The answer never changes,
 * so each room is asked for once.
 */
function useRoomCreators(
  accountId: string,
  roomIds: readonly string[],
): { creators: ReadonlyMap<string, string | null>; retry: () => void } {
  const { api } = useServices()
  const [creators, setCreators] = useState<ReadonlyMap<string, string | null>>(
    new Map(),
  )
  const wanted = roomIds.filter((roomId) => !creators.has(roomId)).join(' ')
  useEffect(() => {
    if (wanted === '') return
    const controller = new AbortController()
    const read = async (roomId: string) => {
      let creator: string | null = null
      try {
        const { data } = await api.GET(
          '/v1/accounts/{account_id}/rooms/{room_id}/metadata',
          {
            params: { path: { account_id: accountId, room_id: roomId } },
            signal: controller.signal,
          },
        )
        creator = data?.data.creation.sender ?? null
      } catch {
        // The page says that it does not know, and offers to ask again.
      }
      return [roomId, creator] as const
    }
    void Promise.all(wanted.split(' ').map(read)).then((answers) => {
      if (controller.signal.aborted) return
      setCreators((current) => new Map([...current, ...answers]))
    })
    return () => controller.abort()
  }, [api, accountId, wanted])
  return {
    creators,
    retry: () =>
      setCreators(
        (current) =>
          new Map([...current].filter(([, creator]) => creator !== null)),
      ),
  }
}

/** A room and the packs it holds. A room that only holds packs may have none. */
interface PackRoom {
  roomId: string
  title: string
  room: RoomDto | undefined
  packs: ImagePack[]
  /** Whether it is known to be someone else's, and so can be left from here. */
  othersRoom: boolean
}

function AccountPacks({
  accountId,
  userId,
  heading: Heading,
}: {
  accountId: string
  userId: string
  heading: 'h3' | 'h4'
}) {
  const { imagePacks, rooms } = useServices()
  const columnId = useId()
  const group = useRef<HTMLDivElement>(null)
  const [leaving, setLeaving] = useState<PackRoom | null>(null)
  const [allFailed, setAllFailed] = useState(false)
  // Bumped when a row that had the focus may be gone, so the focus can be put
  // back near where it was and not at the top of the document.
  const [removals, setRemovals] = useState(0)
  useEffect(() => {
    if (removals > 0 && document.activeElement === document.body) {
      group.current?.focus({ preventScroll: true })
    }
  }, [removals])

  const { value, error, saving, failures } =
    imagePacks.state.value.get(accountId) ?? EMPTY_IMAGE_PACKS
  const joined = new Map(
    rooms.rooms.value
      .filter((room) => room.account_id === accountId)
      .map((room) => [room.room_id, room]),
  )
  const titles = rooms.titles.value
  const titleOf = (roomId: string) => {
    const room = joined.get(roomId)
    return room === undefined
      ? (titles.get(roomKey({ account_id: accountId, room_id: roomId })) ??
          roomId)
      : roomTitle(room, titles)
  }

  const mine: ImagePack[] = []
  const byRoom = new Map<string, PackRoom>()
  const roomOf = (roomId: string) => {
    let entry = byRoom.get(roomId)
    if (entry === undefined) {
      entry = {
        roomId,
        title: titleOf(roomId),
        room: joined.get(roomId),
        packs: [],
        othersRoom: true,
      }
      byRoom.set(roomId, entry)
    }
    return entry
  }
  const ownRooms = new Set<string>()
  for (const pack of value?.packs ?? []) {
    if (pack.room_id == null) {
      mine.push(pack)
    } else if (pack.own) {
      mine.push(pack)
      ownRooms.add(pack.room_id)
    } else {
      roomOf(pack.room_id).packs.push(pack)
    }
  }
  // Axon hides these rooms everywhere else, so one with no packs is listed
  // too: this is the only place to leave it. The account's own is not, which
  // no pack says here, so its creator does. Until the list is in, all of them
  // would look empty, as would one whose packs were cut off a partial list.
  const emptyRooms = (
    value === null || value.partial ? [] : [...joined.values()]
  )
    .filter(
      (room) =>
        isPackRoom(room) &&
        !ownRooms.has(room.room_id) &&
        !byRoom.has(room.room_id),
    )
    .map((room) => room.room_id)
  const { creators, retry } = useRoomCreators(accountId, emptyRooms)
  for (const roomId of emptyRooms) {
    const creator = creators.get(roomId)
    if (creator === undefined || creator === userId) continue
    roomOf(roomId).othersRoom = creator !== null
  }
  const shared = [...byRoom.values()].sort((a, b) =>
    a.title.localeCompare(b.title),
  )
  const unavailable = value?.unavailable ?? []

  /** Every pack with a checkbox, and whether it is or is about to be checked. */
  const choices = (value?.packs ?? []).flatMap((pack) => {
    const ref = packRef(pack)
    return ref === null
      ? []
      : [{ ref, checked: saving.get(refKey(ref)) ?? pack.enabled }]
  })
  const checkedCount = choices.filter((choice) => choice.checked).length
  const set = async (packs: readonly ImagePackRef[], enabled: boolean) => {
    setAllFailed(false)
    const worked = await imagePacks.setEnabled(accountId, packs, enabled)
    if (!worked && packs.length > 1) setAllFailed(true)
  }
  const rowsOf = (packs: readonly ImagePack[], room: PackRoom | null) =>
    packs.map((pack) => {
      const ref = packRef(pack)
      const key = ref && refKey(ref)
      return (
        <PackRow
          key={key ?? 'personal'}
          accountId={accountId}
          pack={pack}
          roomTitle={
            room?.title ?? (pack.room_id == null ? null : titleOf(pack.room_id))
          }
          roomAvatar={room?.room?.avatar_url ?? null}
          columnId={columnId}
          pending={key === null ? undefined : saving.get(key)}
          failure={key === null ? undefined : failures.get(key)?.message}
          onChange={(enabled) => ref !== null && void set([ref], enabled)}
        />
      )
    })

  return (
    <div
      ref={group}
      class="image-packs"
      role="group"
      aria-label={`Packs for ${userId}`}
      tabIndex={-1}
    >
      {value === null && error === null && <p class="muted">Loading…</p>}
      {error !== null && (
        <div role="alert">
          <p class="error">
            {value === null
              ? 'Could not load the packs'
              : 'Could not refresh the packs'}
            : {error}
          </p>
          <button
            type="button"
            class="ghost"
            onClick={() => imagePacks.refresh(accountId)}
          >
            Retry
          </button>
        </div>
      )}
      {value !== null && mine.length === 0 && shared.length === 0 && (
        <p class="muted">
          No packs yet. Packs in the rooms you join are listed here.
        </p>
      )}
      {mine.length + shared.length > 0 && (
        <table class="image-pack-table">
          <thead>
            <tr>
              <th scope="col">Pack</th>
              <th scope="col" id={columnId}>
                Use in all rooms
              </th>
            </tr>
          </thead>
          {choices.length > 1 && (
            <tbody>
              <tr>
                <th scope="row" id={`${columnId}-all`}>
                  All packs
                </th>
                <td>
                  <PackCheckbox
                    labelledBy={`${columnId} ${columnId}-all`}
                    checked={
                      checkedCount === 0
                        ? false
                        : checkedCount === choices.length || null
                    }
                    saving={saving.size > 0}
                    onChange={(enabled) =>
                      void set(
                        choices
                          .filter((choice) => choice.checked !== enabled)
                          .map((choice) => choice.ref),
                        enabled,
                      )
                    }
                  />
                </td>
              </tr>
            </tbody>
          )}
          {mine.length > 0 && (
            <tbody>
              <tr class="image-pack-group">
                <th scope="rowgroup" colSpan={2}>
                  My packs
                </th>
              </tr>
              {rowsOf(mine, null)}
            </tbody>
          )}
          {shared.map((entry) => (
            <tbody key={entry.roomId}>
              <tr class="image-pack-group">
                <th scope="rowgroup" colSpan={2}>
                  <div>
                    <span>
                      From <bdi>{entry.title}</bdi>
                    </span>
                    {entry.othersRoom &&
                      entry.room !== undefined &&
                      isPackRoom(entry.room) && (
                        <button
                          type="button"
                          class="ghost"
                          aria-label={`Leave ${entry.title}`}
                          onClick={() => setLeaving(entry)}
                        >
                          Leave
                        </button>
                      )}
                  </div>
                </th>
              </tr>
              {entry.packs.length === 0 ? (
                <tr>
                  <td colSpan={2} class="muted">
                    No packs were found in this room.
                    {!entry.othersRoom && (
                      <>
                        {' '}
                        Axon could not check who made it, so it cannot be left
                        here yet.{' '}
                        <button type="button" class="ghost" onClick={retry}>
                          Check again
                        </button>
                      </>
                    )}
                  </td>
                </tr>
              ) : (
                rowsOf(entry.packs, entry)
              )}
            </tbody>
          ))}
        </table>
      )}
      {value?.partial === true && (
        <p class="muted">There are more packs than are listed here.</p>
      )}
      {/* Always rendered, so
          a screen reader hears the text appear. */}
      <p class="image-packs-status muted" role="status">
        {saving.size > 0 && 'Saving…'}
      </p>
      {allFailed && (
        <p class="error" role="alert">
          Not every pack could be changed. The one that failed says why.
        </p>
      )}
      {unavailable.length > 0 && (
        <>
          <Heading>Packs that are gone</Heading>
          <p class="muted">
            You used these in all rooms, and they can no longer be used. They
            stay on your account's list until you remove them.
          </p>
          <ul class="image-packs-gone">
            {unavailable.map((pack) => {
              const ref = { roomId: pack.room_id, stateKey: pack.state_key }
              const key = refKey(ref)
              const title = titleOf(pack.room_id)
              const failure = failures.get(key)?.message
              return (
                <li key={key}>
                  <div class="image-pack-text">
                    <span>
                      A pack from <bdi>{title}</bdi>
                    </span>
                    <span class="muted">
                      {pack.joined
                        ? 'It was deleted, or has not synced yet.'
                        : 'You are not in that room.'}
                    </span>
                    {failure !== undefined && (
                      <p class="error" role="alert">
                        {failure}
                      </p>
                    )}
                  </div>
                  <button
                    type="button"
                    class="ghost"
                    aria-label={`Remove a pack from ${title}`}
                    aria-disabled={saving.has(key)}
                    onClick={() => {
                      void set([ref], false).then(() =>
                        setRemovals((count) => count + 1),
                      )
                    }}
                  >
                    Remove
                  </button>
                </li>
              )
            })}
          </ul>
        </>
      )}
      {leaving?.room !== undefined && (
        <LeaveRoomPrompt
          key={leaving.roomId}
          room={leaving.room}
          title={leaving.title}
          onClose={(left) => {
            setLeaving(null)
            if (!left) return
            imagePacks.refresh(accountId)
            setRemovals((count) => count + 1)
          }}
        />
      )}
    </div>
  )
}

/** How a write names the pack, or `null` for the legacy personal one. */
function packRef(pack: ImagePack): ImagePackRef | null {
  return pack.room_id == null || pack.state_key == null
    ? null
    : { roomId: pack.room_id, stateKey: pack.state_key }
}

function refKey({ roomId, stateKey }: ImagePackRef): string {
  return packKey(roomId, stateKey)
}

function usageLabel(usage: readonly ImagePackUsage[]): string {
  const emoji = usage.includes('emoticon')
  const stickers = usage.includes('sticker')
  if (emoji === stickers) return 'Emoji and stickers'
  return emoji ? 'Emoji' : 'Stickers'
}

/**
 * One pack. Its name is not the checkbox's label, so that pressing the name
 * is free to open the pack in the editor (ADR 0156 § 7).
 */
function PackRow({
  accountId,
  pack,
  roomTitle,
  roomAvatar,
  columnId,
  pending,
  failure,
  onChange,
}: {
  accountId: string
  pack: ImagePack
  /** `null` for the legacy personal pack, which is in no room. */
  roomTitle: string | null
  /** Shown for a pack with no picture of its own. */
  roomAvatar: string | null
  /** The heading over the checkboxes, which names them with the pack. */
  columnId: string
  /** What a write still out asks for. */
  pending: boolean | undefined
  /** Why the last change failed. */
  failure: string | undefined
  onChange: (enabled: boolean) => void
}) {
  const id = useId()
  const ref = packRef(pack)
  const name = pack.display_name?.trim() || roomTitle || 'Personal pack'
  const count =
    pack.image_count === 1
      ? '1 image'
      : `${pack.image_count.toLocaleString()} images`
  return (
    <tr>
      <th scope="row">
        <div class="image-pack">
          <RoomAvatar
            accountId={accountId}
            mxcUrl={pack.avatar_url ?? roomAvatar}
            title={name}
            color={roomAvatarColor(
              `${accountId}/${ref === null ? 'personal' : refKey(ref)}`,
            )}
          />
          <div class="image-pack-text">
            <bdi id={`${id}-name`} class="image-pack-name">
              {name}
            </bdi>
            <span id={`${id}-detail`} class="muted">
              {count} · {usageLabel(pack.usage)}
              {pack.partial && ' · Some of it could not be read'}
            </span>
            {ref === null && (
              <span class="muted">
                From an older Matrix app. It cannot be changed here.
              </span>
            )}
            {failure !== undefined && (
              <p class="error" role="alert">
                {failure}
              </p>
            )}
          </div>
        </div>
      </th>
      <td>
        {ref === null ? (
          <span class="muted">Always</span>
        ) : (
          <PackCheckbox
            labelledBy={`${columnId} ${id}-name`}
            describedBy={`${id}-detail`}
            checked={pending ?? pack.enabled}
            saving={pending !== undefined}
            onChange={onChange}
          />
        )}
      </td>
    </tr>
  )
}

function PackCheckbox({
  labelledBy,
  describedBy,
  checked,
  saving,
  onChange,
}: {
  labelledBy: string
  describedBy?: string
  /** `null` when some packs are checked and some are not. */
  checked: boolean | null
  saving: boolean
  onChange: (checked: boolean) => void
}) {
  return (
    // The label only makes the target larger than the box.
    <label class="image-pack-check">
      <input
        type="checkbox"
        ref={(input) => {
          if (input !== null) input.indeterminate = checked === null
        }}
        checked={checked === true}
        // Not `disabled`, which would drop the focus while it saves.
        aria-disabled={saving}
        aria-labelledby={labelledBy}
        aria-describedby={describedBy}
        onClick={(event) => {
          if (saving) event.preventDefault()
        }}
        onChange={(event) => onChange(event.currentTarget.checked)}
      />
    </label>
  )
}
