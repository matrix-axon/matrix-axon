# ADR 0156 — Create, import and enable image packs

**Status:** Accepted ([PR 1748](https://github.com/matrix-axon/matrix-axon/pull/1748)).
Tracked in [issue 1762](https://github.com/matrix-axon/matrix-axon/issues/1762).
Builds on [ADR 0124](0124-isolated-image-pack-sync.md) (image-pack sync) and [ADR 0126](0126-room-detail-acquisition-and-coverage.md) (`room_details.changed`).
Amends [ADR 0148](0148-web-settings-subpages.md), which split Settings into four pages, by adding a fifth (section 7).

## Context

Axon finds image packs, shows them in the web pickers, and sends custom emoji, custom reactions and stickers ([custom emoji](../custom-emoji.md)).
It cannot create, edit or import a pack, and it ignores packs the user has enabled from other rooms.
Someone who uses only Axon therefore sees an empty sticker picker, with nothing in it that leads anywhere.

### What the specification says now

[MSC2545](https://github.com/matrix-org/matrix-spec-proposals/blob/main/proposals/2545-emotes.md) was merged in May 2026 and is in the [client-server specification](https://spec.matrix.org/v1.19/client-server-api/#image-packs) from v1.19.
The merged text differs from the drafts most clients implemented:

- A pack is always an `m.room.image_pack` state event in a room.
  A room can have any number, each with its own state key.
- **There is no personal pack.**
  The drafts kept one in account data, as `im.ponies.user_emotes`.
  It was [removed](https://github.com/matrix-org/matrix-spec-proposals/pull/2545#discussion_r2637952407) in favor of `m.image_pack.rooms`, account data listing the room packs a user has enabled in every room.
  A client can still offer packs in user settings, by creating a room in the background.
- Usage (emoji, sticker or both) belongs to the pack.
  The drafts also allowed it on each image.
- Shortcodes match `[a-zA-Z0-9-_]+` and are at most 100 bytes.
  Clients enforce this when writing, and still show packs that break it.
- Packs are offered in this order: enabled packs, the current room's packs, then packs of its canonical spaces.

### What other clients do

Read from each project's source on 2026-12-31:

| Client                   | Reads and writes                                                                                                      | Manages packs                                  |
| ------------------------ | --------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------- |
| Cinny, FluffyChat, Nheko | Legacy `im.ponies.*` only                                                                                             | Yes; FluffyChat also imports a zip             |
| gomuks                   | Reads both. Writes stable packs, and writes the enabled list to both account-data types                               | Yes, with reordering                           |
| Sable                    | Reads both. Writes the stable pack, and the legacy one too if the room already has it. Keeps the legacy personal pack | Yes, and can save a received sticker to a pack |
| Element Web              | Renders received custom emoji                                                                                         | No pack support found                          |

### What Axon already has

- The supplementary sync connection (ADR 0124) stores both pack types, at every state key, for every joined room.
  The packs a user enables from other rooms are therefore already in the store.
- All account data is stored, including both forms of the enabled list.
  Only `m.tag` and `m.direct` changes are announced to clients.
- Pack images can be previewed through the media proxy when any joined room's pack names them.
- `direct_rooms.rs` edits a whole-value account-data event under a lock, from the homeserver's current copy, without disturbing what it does not understand.

## Decision

### 1. Write the stable format, and edit a pack where it lives

New packs are written as `m.room.image_pack` only.
Axon does not publish a legacy copy of them, so Cinny, FluffyChat and Nheko do not show packs made in Axon until they adopt the specification.
Two copies would be worse: those clients would edit the legacy one, and Axon, gomuks and Sable would ignore the edit, because the stable event wins.

A pack that already exists is edited in the form it has:

| The room has | An edit writes                          |
| ------------ | --------------------------------------- |
| Stable only  | Stable                                  |
| Legacy only  | Legacy, so the clients using it see it  |
| Both         | Stable, then the same content to legacy |

The homeserver's current state decides which case applies, not Axon's stored copy.
The third case overwrites edits made only to the legacy copy.
Axon does not show those edits today either.

The account's existing `im.ponies.user_emotes` pack stays readable and in the pickers.
Axon never writes it.
Settings shows it as read-only, with **Copy to a new pack**.

### 2. "Just me" packs share one hidden room

The first pack a user makes for themselves creates one private room for the account, and later ones are added to it under their own state keys.

- The room is created with the pack in its initial state, so there is never a room without the pack it was made for.
- It is invite-only, unencrypted, not in the directory, and has `events_default` at 100, so nobody but the account itself can post messages in it.
  Encrypting it would hide nothing: state events are never encrypted.
- Its type is `com.beeper.image_pack`, the unstable type of [MSC4476](https://github.com/matrix-org/matrix-spec-proposals/pull/4476), which proposes `m.image_pack` for rooms that only hold packs.
  A room's type cannot be changed later, so Axon keeps recognizing this one if the MSC changes.
- It is named "My emoji and stickers", with a topic saying that it holds the user's packs and that leaving it deletes them.
  Other clients show it as an ordinary room, and this is what the user sees there.

**Finding the room again.**
Axon stores the room ID that `createRoom` returns, one for each account.
The candidates are always that room first, if there is one, and then every other joined room of that type which the account created, in order of room ID.
The others matter after a reinstall, when no ID is stored, and when the stored room can no longer be used.
Pack sync already stores the creation event this needs.

Each is only a candidate, because the user may have shared or left the room from another client.
Axon's own copy cannot settle that: pack sync requests neither join rules nor other people's membership, and member counts can be unknown.
So before adding a "Just me" pack, the server reads the room's join rule and current members from the homeserver:

| The homeserver says                                   | What happens                                             |
| ----------------------------------------------------- | -------------------------------------------------------- |
| Invite-only, and nobody else is joined or invited     | The pack is added to this room                           |
| Someone else is joined or invited, or others can join | The next candidate is tried                              |
| The account is no longer in the room                  | The next candidate is tried                              |
| No answer, or an error that does not settle it        | The request fails and can be retried; nothing is written |

A new room is created only when every candidate has been ruled out, never because something is unknown.
Whichever room is used becomes the stored one.
An invitation sent from another client between that read and the write is not caught.

**Creating is retried safely.**
The client generates the pack's state key, a UUID, and sends the same one when it retries.
Under a per-account lock, the server looks for a pack with that key in the candidate rooms, then for a room to use, and only then creates one.
`createRoom` has no idempotency key, so one case remains: its response is lost, and the next create arrives before the new room has synced.
That makes a second room.
It is harmless, since the packs in both are listed, and the user can delete a duplicate pack.

**"My packs" does not depend on any of this.**
It lists the packs in every joined pack room the account created, shared or not, so a pack never disappears from it because a check is pending.

**Axon hides pack rooms.**
Rooms of type `com.beeper.image_pack`, `m.image_pack` and `fi.mau.msc2545.image_pack` (gomuks) are left out of the room list, room switching, unread totals and share or forward targets.
`GET /v1/rooms` still returns them with their `room_type`, because hiding is presentation, and clients filter spaces the same way.
Settings lists them, which is also where a user leaves one that belongs to someone else.

### 3. Reading enabled packs

`GET …/rooms/{room_id}/emoji-packs` adds the packs the user has enabled.
The legacy personal pack stays first, since the specification no longer has one to place.
The specified order follows: enabled packs, the room's own packs, then its canonical spaces from nearest to furthest.
Enabled packs are ordered by room ID and then state key.
A pack that qualifies more than once appears only the first time.

Each pack gains `source` (`personal`, `enabled`, `room` or `space`), `enabled` and `attribution`.
Packs keep their existing shape otherwise.

- The enabled list is `m.image_pack.rooms` if the account has it, and otherwise the legacy `im.ponies.emote_rooms`, as in gomuks and Sable.
- At most 256 entries are read.
  An entry that is not an object enables nothing.
  Neither does a room with no state keys, a case the specification leaves without a defined meaning.
- Packs in rooms the user is not joined to are skipped here.

**The existing limits stay, shared out in a different order from the response.**
A response holds at most one personal pack, 64 other packs and 1,000 images.
Deployed web clients read only the first 65 packs and 1,000 images, so enabled packs must fit inside these limits and not be added on top.

Filling them in response order would let enabled packs push out the current room's own.
A pack can hold about 400 images, so three enabled packs could be enough.
The server therefore chooses what to include first, and sorts it afterwards:

1. The 64 slots and the 1,000 images go to the personal pack (images only), then the current room, then enabled packs, then spaces.
2. The included packs are returned in the order above.

- Enabled packs count toward the 64.
- A pack that is both the room's own and enabled is chosen as the room's own, and returned where enabled packs go.
- The store's scan, which stops at 66 candidates, reads them in the first order too.
  Otherwise enabled packs could use up the scan before it reached the room.
- `partial` reports anything left out, as it does now.

A deployed web client therefore receives a list it reads in full.
It shows every pack of the current room that it shows today, and enabled packs in the space that is left.
A room that fills the limits by itself shows no enabled packs, and is marked partial.
Enabled packs can push out packs inherited from spaces.

**Packs without `images` are empty, not invalid.**
The specification requires `images`, but Cinny creates a pack without it before adding to it, and Axon currently marks the whole result partial.
The pickers' endpoint leaves such a pack out, as it does a cleared one, and does not mark the result partial.
The endpoints in section 5 return it with `images: []`, so that it can be filled in.

### 4. Announcing changes

- `room_details.changed` gains the source `image_packs`, sent when a pack event in one of the account's rooms is stored, replaced or redacted.
  Like `space_graph`, one frame covers the whole account when several rooms change together, and names one of them.
- `account_data.changed` also covers `m.image_pack.rooms`, `im.ponies.emote_rooms` and `im.ponies.user_emotes`.

The packs a room offers can also change when no pack does: the account joins or leaves a room with an enabled pack, or a space link changes.
The existing `room_details.changed` source `space_graph` already covers these.
It is sent for the whole account when the account's own membership of any room changes, and when a space link or the power levels that verify one do.

Clients drop all their cached packs for the account on any of the three, since a pack in one room may be enabled in all of them, and on reconnecting, since frames can be lost.
Existing clients ignore a source or type they do not know.
These are the room and pack changes that the cache in [issue 825](https://github.com/matrix-axon/matrix-axon/issues/825) has to be cleared on.

### 5. Writing

All under `/v1/accounts/{account_id}`:

| Endpoint                              | Purpose                                                                                        |
| ------------------------------------- | ---------------------------------------------------------------------------------------------- |
| `GET /image-packs`                    | Every pack the user can enable or edit, without images, and enabled packs that are unavailable |
| `POST /image-packs/images`            | Upload a staged image to the homeserver; returns its `url` and `info`                          |
| `POST /image-packs`                   | Create a pack, for the user or for a named room, and optionally enable it                      |
| `GET /rooms/{room_id}/image-packs`    | The room's packs and whether the user may add one; with `state_key`, that pack in full         |
| `PATCH /rooms/{room_id}/image-packs`  | Change one pack                                                                                |
| `DELETE /rooms/{room_id}/image-packs` | Clear one pack and stop enabling it                                                            |
| `PUT /image-packs/enabled`            | Enable or disable one pack in every room                                                       |

`GET /v1/capabilities` gains `image_pack_management`, which clients check before offering any of this.

The state key travels in the query or the body, never the path.
An empty state key is valid and common, and it would be an empty path segment.

**Edits are changes, not whole packs.**
A `PATCH` holds the images to set, the shortcodes to remove, the renames, and the pack fields to change.
The server takes a lock for the pack, reads its current content from the homeserver, applies the changes to the raw JSON and writes it back.
Two people adding different images both succeed, and fields Axon does not know are kept, such as the image order gomuks stores.
Setting or renaming to a shortcode that is already taken is a `409` naming it, unless the request says to replace it.
Matrix has no conditional write, so another client's edit can still be lost in the moment between the read and the write.

Changing a pack's usage removes the per-image `usage` left by the drafts.
Otherwise those images would keep their old usage, and the change would appear not to work.

**Images are uploaded before the pack is saved**, one request each.
Each can fail and be retried alone, and the save is a single small state event.
An image uploaded for a pack that is never saved stays on the homeserver, under its media retention policy.
The server accepts PNG, JPEG, GIF and WebP, recognized by their bytes and not by the declared type, because these are what the media proxy serves as images.
It reads each image's dimensions itself.
An image may be at most 10 MiB, a limit this ADR sets because the server holds the whole image in memory to check it.
Pack images are never encrypted, even in an encrypted room, since anyone with the pack must be able to load them.

**Checks before writing:**

- Every new or renamed shortcode follows the specification's grammar.
  Existing ones that break it are left alone and can be renamed or removed.
- The resulting event fits Matrix's 64 KiB limit.
  Too large is a `413` with its own error code, `image_pack_too_large`.
- A write that adds images leaves at most 512 in the pack, because the reader examines only the first 512 entries.
  The size limit does not ensure this: an entry with a short shortcode and only a `url` takes about 60 bytes.
  Too many is the same `413`, with a message that names this limit.
  It applies equally to creating, importing and copying a pack, which are refused and not cut short.
  A larger pack made in another client can still have images removed.
- Pack names, descriptions and URLs follow the limits already used for reading, so Axon cannot write a pack it would refuse to show.

**Deleting** writes `{}`, since a state event cannot be removed.
Axon already reads that as a cleared pack.
The pack is taken out of the enabled list first, so a failure in between leaves a visible pack and not a dangling entry.

**Permission comes from the server.**
Each pack and room reports `can_edit`, from `RoomPowerLevels::user_can_send_state` for the event types the edit would write.
The web client's own estimate cannot see per-event overrides or the creators of version 12 rooms.
The homeserver's `403` remains the authority.

### 6. Enabling

Enabling and disabling change `m.image_pack.rooms` and `im.ponies.emote_rooms`.
Each is read from the homeserver and changed on its own, under one per-account lock:

- If only the legacy list exists, the stable one starts as a copy of it, so no enabled pack is lost.
- The legacy list gets the same single change and keeps everything else, including packs enabled in Cinny that the stable list lacks.
- The stable write decides the result.
  If the legacy write then fails, it is logged.
- After each successful write, Axon updates its stored copy and sends `account_data.changed` at once, as it does for `m.tag` and `m.direct` ([ADR 0103](0103-tags-favourites-and-space-order.md)).
  A client that reads again straight after the `PUT` therefore sees the switch where the user left it, without waiting for sync.

This is not in conflict with section 1.
The enabled list only names packs, and a second copy keeps a user's choices in step between their own clients.
A pack disabled in a legacy-only client stays enabled in Axon.

matrix-sdk has `Account::set_image_pack_enabled_globally` for this, but it is not used.
It rewrites the event through a type that drops unknown fields, which would erase the pack order gomuks keeps in each entry.

A new "Just me" pack is always enabled.
Creating it and enabling it are separate requests to the homeserver, so a crash can leave it disabled.
`GET /image-packs` still lists it, with its switch off, and a retried create finishes the job.

### 7. The web client

One editor serves every entry point:

| Where                                 | What is there                                                                                          |
| ------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| Emoji and sticker pickers             | **Create or import** and **Manage**, also when there are no packs                                      |
| Settings → Emoji & stickers           | The account's own packs, then packs from its rooms, with one **Use in all rooms** column of checkboxes |
| Room Information → Emoji and stickers | The room's packs, and **Add a pack** for those who may                                                 |
| Message menu                          | **Add to my stickers** on a received custom emoji or unencrypted sticker                               |

Emoji & stickers is a fifth Settings page, which amends ADR 0148's four pages and the four links across the top of Settings.
Packs belong to an account, need room for a grid, and fit none of the existing pages.
With several accounts, the page starts with their names only, and each opens on its own.

The editor:

- takes dropped, pasted or chosen images, several at a time, or a zip archive;
- suggests a shortcode from each filename, and marks invalid or repeated ones next to the image, where they can be corrected;
- asks whether the pack is for emoji, stickers or both, and for **Just me** or **Everyone in this room**;
- publishes nothing until **Save**, and shows failed uploads with a retry;
- says that pack images are not encrypted, which the specification asks clients to tell users.

The interface never shows a state key, or the words "global" or "state event".

Zip archives are unpacked in the browser, with caps on the number of entries, the size of each and the total unpacked size, counted while unpacking and not taken from the archive's headers.
Folders and files that are not supported images are skipped and counted.
Static images larger than 512 pixels on a side are scaled down.
Animated ones are left as they are, because scaling them in the browser would keep only one frame.

**Add to my stickers** is offered only for media with a plain `mxc` URL.
A sticker sent encrypted would have to be uploaded again unencrypted, which should not happen from a menu click.

### 8. The TUI

The TUI hides pack rooms, lists packs and switches them on or off.
It cannot send custom emoji or stickers today, so creating packs there waits for that.

## Order of work

Each step is its own PR, and server steps land first.

1. Server: read enabled packs, and announce changes (sections 3 and 4).
2. Server: write and enable (sections 1, 2, 5 and 6).
3. Web: hide pack rooms.
4. TUI: hide pack rooms, list packs and switch them (section 8).
5. Web: the Settings page and switches.
6. Web: the editor, the picker buttons and Room Information.
7. Web: zip import and **Add to my stickers**.
8. Web: send custom emoji with the attributes the specification recommends.
   Axon sends `height="24"` and a `title` of `:name:`, where the specification asks for `32` and the bare shortcode.

Steps 3 and 4 come before step 6, the first that can create a pack room.
Steps 1 to 6 are the useful minimum.
Client PRs update `docs/client-parity.md` and `docs/demo-coverage.md`, and server PRs update `docs/custom-emoji.md`.

Step 1 is tested with a room that fills the pack limit, and with one that fills the image limit, while packs are enabled from elsewhere.
Step 2 is tested against a real Synapse for concurrent edits, a retried create, a second "Just me" pack made before the first room has synced, a "Just me" room shared from another client, a lost `createRoom` response for the room that replaces it, a pack at the 512-image limit, a read straight after enabling, and a stop between creating a pack and enabling it.
Before step 6 is released, packs are checked by hand in both directions with Cinny and gomuks.

## Alternatives rejected

**Keep user packs in `im.ponies.user_emotes`.**
It needs no room, and Cinny, FluffyChat, Nheko and Sable all read it.
But the specification dropped it, clients written to the specification will not read it, it holds a single pack, and it can never be shared.

**One room for each "Just me" pack.**
Sharing a pack would then only need an invitation.
But every pack would add a room to the user's other clients, for sharing that most packs never need.
A pack can be moved to a room of its own when it is shared.

**Also publish new packs in the legacy format.**
See section 1.

**Replace the whole pack on each save.**
It is simpler, but the last of two concurrent saves would discard the other, along with any field Axon does not know.

**Use the SDK's own image-pack listing.**
matrix-sdk-ui reads packs from the SDK's room store.
ADR 0124 keeps pack state out of that store, and Axon already answers this from PostgreSQL without the SDK client being connected.

## Consequences

- The API changes are additive.
- Users of Cinny, FluffyChat and Nheko do not see new packs made in Axon.
- "My emoji and stickers" appears as a room in the account's other clients, and in Axon clients older than steps 3 and 4.
  Leaving it there loses the packs, since a private room with nobody in it cannot be joined again.
  Its name and topic are the only warning.
- Inviting someone to that room from another client shares every pack already in it.
  Those packs stay under "My packs" and stay enabled, and the user can still edit them.
  Later "Just me" packs go to a new room.
- Typing a shortcode picks the first pack that has it.
  Enabled packs come before the room's own, as specified, so a shortcode in both now picks the enabled one.
- Anyone who may edit an enabled pack can change what it shows.
  The specification accepts this, and the remedy is to switch the pack off.
- The homeserver, and anyone who can load its media, can see pack images.
- Not included: sharing a pack by link, opening the pack a received sticker came from ([MSC4459](https://github.com/matrix-org/matrix-spec-proposals/pull/4459)), ordering packs ([MSC4377](https://github.com/matrix-org/matrix-spec-proposals/pull/4377)), and carrying packs through a room upgrade ([MSC4433](https://github.com/matrix-org/matrix-spec-proposals/pull/4433)).
  These proposals are all still open.
