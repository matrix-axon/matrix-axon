# ADR 0156 — Create, import and enable image packs

**Status:** Proposed.
Builds on [ADR 0124](0124-isolated-image-pack-sync.md) (image-pack sync), [ADR 0126](0126-room-detail-acquisition-and-coverage.md) (`room_details.changed`) and [ADR 0148](0148-web-settings-subpages.md) (Settings pages).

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
- It is invite-only, unencrypted, not in the directory, and has `events_default` at 100, so nobody posts messages in it.
  Encrypting it would hide nothing: state events are never encrypted.
- Its type is `com.beeper.image_pack`, the unstable type of [MSC4476](https://github.com/matrix-org/matrix-spec-proposals/pull/4476), which proposes `m.image_pack` for rooms that only hold packs.
  A room's type cannot be changed later, so Axon keeps recognizing this one if the MSC changes.
- It is named "My emoji and stickers", with a topic saying that it holds the user's packs and that leaving it deletes them.
  Other clients show it as an ordinary room, and this is what the user sees there.

Axon stores no pointer to the room.
It is the joined room with that type which the account created, which is invite-only, and which has no other joined or invited member.
If several match, the one with the lowest room ID is used for new packs, and the packs in all of them are listed.
A room that someone else has been invited to no longer matches, so a pack made for "Just me" is never added to a shared room.

**Creating is retried safely.**
`createRoom` has no idempotency key, so a timed-out request may have made a room.
The client generates the pack's state key, a UUID, and sends the same one when it retries.
Under a per-account lock, the server looks for a pack with that key, then for the room, and only then creates one.
A retry that arrives before the first room has synced can still make a second room.
That is harmless, since both are listed, and the user can delete the duplicate pack.

**Axon hides pack rooms.**
Rooms of type `com.beeper.image_pack`, `m.image_pack` and `fi.mau.msc2545.image_pack` (gomuks) are left out of the room list, room switching, unread totals and share or forward targets.
`GET /v1/rooms` still returns them with their `room_type`, because hiding is presentation, and clients filter spaces the same way.
Settings lists them, which is also where a user leaves one that belongs to someone else.

### 3. Reading: enabled packs, in the specified order

`GET …/rooms/{room_id}/emoji-packs` adds the packs the user has enabled.
The order becomes the legacy personal pack, enabled packs, the room's own packs, then its canonical spaces from nearest to furthest.
Enabled packs are ordered by room ID and then state key.
A pack that qualifies more than once appears only the first time.

Each pack gains `source` (`personal`, `enabled`, `room` or `space`), `enabled` and `attribution`.
Packs keep their existing shape otherwise, so the web client already deployed shows enabled packs without a change.

- The enabled list is `m.image_pack.rooms` if the account has it, and otherwise the legacy `im.ponies.emote_rooms`, as in gomuks and Sable.
- At most 256 entries are read.
  An entry that is not an object, or a room with no state keys, enables nothing, as the specification says.
- Packs in rooms the user is not joined to are skipped here.

**The existing limits stay**: 64 room packs and 1,000 images, which deployed web clients also enforce.
A pack can hold about 400 images, so three enabled packs could use the whole budget and push out the current room's own.
The budget is therefore given to the personal pack first, then the current room, then enabled packs, then spaces, while the response keeps the specified order.
`partial` reports anything left out, as it does now.

**Packs without `images` are empty, not invalid.**
Cinny creates a pack this way before adding to it, and Axon currently reports the whole result as partial.

### 4. Announcing changes

- `room_details.changed` gains the source `image_packs`, sent when a pack event in the room is stored, replaced or redacted.
- `account_data.changed` also covers `m.image_pack.rooms`, `im.ponies.emote_rooms` and `im.ponies.user_emotes`.

Clients drop their cached packs for the account on either one, since a pack in one room may be enabled in all of them.
Existing clients ignore a source or type they do not know.
This also provides the invalidation asked for in [issue 825](https://github.com/matrix-axon/matrix-axon/issues/825).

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
It reads each image's dimensions itself, and refuses one over 10 MiB, a limit of its own as ADR 0143 asks of anything held in memory.
Pack images are never encrypted, even in an encrypted room, since anyone with the pack must be able to load them.

**Checks before writing:**

- Every new or renamed shortcode follows the specification's grammar.
  Existing ones that break it are left alone and can be renamed or removed.
- The resulting event fits Matrix's 64 KiB limit.
  Too large is a `413` with its own error code, `image_pack_too_large`.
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

| Where                                 | What is there                                                                               |
| ------------------------------------- | ------------------------------------------------------------------------------------------- |
| Emoji and sticker pickers             | **Create or import** and **Manage**, also when there are no packs                           |
| Settings → Emoji & stickers           | The account's own packs, then packs from its rooms, each with a **Use in all rooms** switch |
| Room Information → Emoji and stickers | The room's packs, and **Add a pack** for those who may                                      |
| Message menu                          | **Add to my stickers** on a received custom emoji or unencrypted sticker                    |

Emoji & stickers is a fifth Settings page.
ADR 0148 set four, but packs belong to an account, need room for a grid, and fit none of them.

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

Step 2 is tested against a real Synapse for concurrent edits, a retried create, and a stop between creating a pack and enabling it.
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
- Anyone who may edit an enabled pack can change what it shows.
  The specification accepts this, and the remedy is to switch the pack off.
- The homeserver, and anyone who can load its media, can see pack images.
- Not included: sharing a pack by link, opening the pack a received sticker came from ([MSC4459](https://github.com/matrix-org/matrix-spec-proposals/pull/4459)), ordering packs ([MSC4377](https://github.com/matrix-org/matrix-spec-proposals/pull/4377)), and carrying packs through a room upgrade ([MSC4433](https://github.com/matrix-org/matrix-spec-proposals/pull/4433)).
  These proposals are all still open.
