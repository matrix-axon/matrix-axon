# Custom emoji discovery

Axon exposes the account's personal pack, the packs the user enabled in every room, the current room's packs, and joined canonical ancestor spaces' packs through:

```text
GET /v1/accounts/{account_id}/rooms/{room_id}/emoji-packs
```

This is a read of the sync cache, requiring an active account and positive joined membership in the addressed room.
It includes stable `m.room.image_pack` state, legacy `im.ponies.room_emotes` state, and the legacy `im.ponies.user_emotes` personal account-data pack.
The personal pack comes first, followed by enabled packs, current-room packs and then canonical ancestors from nearest to furthest.
Enabled packs follow room ID and then state key, by codepoint.
Within the current room and each ancestor, packs follow deterministic event-type/state-key order.
A pack that qualifies more than once appears only the first time, so the current room's own pack appears among the enabled ones when the user has enabled it.
Each pack's `source` says why it is offered: `personal`, `enabled`, `room` or `space`.
`enabled` is true for packs in the enabled list, and false for the personal pack, which is offered everywhere without being listed.
`attribution` is the pack's own credit line, as untrusted plain text of at most 1,024 bytes.
A stable room tuple supersedes the legacy tuple with the same state key, even when the stable tuple has been cleared or redacted.
Pack identity is its source type, room ID, and state key; shortcode collisions across packs are preserved.
Missing pack display names or avatars remain null; a client may fall back to the source room's name/avatar or a personal-pack label.
Canonical inheritance follows [MSC2545](https://github.com/matrix-org/matrix-spec-proposals/blob/main/proposals/2545-emotes.md#space-image-packs) and the [Matrix parent relationship validation rules](https://spec.matrix.org/latest/client-server-api/#mspaceparent-relationships).
Each inherited room must be a positively joined space with a non-redacted canonical parent claim and a nonempty string `via` list.
The claim must have a valid reciprocal child link, or its sender must have cached joined membership and current permission to send `m.space.child` in the parent.
Unverifiable claims are omitted; discovery does not perform homeserver requests to fill missing membership evidence.
If several locally valid canonical parents exist, the lexicographically lowest room ID wins.
Traversal stops at 16 ancestors or a cycle and marks the response partial if that prevents further traversal.
An ancestor appears once, preserving its own source room ID and pack identities.
All inherited packs share the existing pack and image budgets with personal and current-room packs.
[Managing packs](#managing-packs) covers creating, editing and enabling them.

### Enabled packs

A user enables a room's pack everywhere through global account data ([ADR 0156](adr/0156-image-pack-management.md) section 3).
Axon reads `m.image_pack.rooms` if the account has it, even when it enables nothing, and otherwise the legacy `im.ponies.emote_rooms`.
Both map `rooms` to room IDs, then state keys, then an object.
At most 256 entries are examined, in room-ID and state-key order; more than that marks the result partial.
An entry whose value is not an object enables nothing, and neither does a room with no state keys.
Packs in rooms the user is not joined to are skipped without marking the result partial.
The list names no event type, so the stable-over-legacy rule above decides which pack it means.

The integration tests cover personal and room packs together, standalone legacy room packs, and stable room packs at different state keys.
They exercise empty and named state keys, multiple packs in one room, identical shortcodes with different images across packs, missing optional metadata, and pack-level versus per-image usage.
Mixed emoji/sticker packs retain independent usage flags; each picker selects its own usage.
PNG and GIF preview fixtures exercise safe MIME detection independently of declared image metadata.
Separate cases cover stable-over-legacy replacement, clears and redaction, account and room isolation, membership departure, and resource limits.

An example response is:

```json
{
  "data": {
    "packs": [
      {
        "room_id": null,
        "event_type": "im.ponies.user_emotes",
        "state_key": null,
        "event_id": null,
        "display_name": "Personal emoji",
        "avatar_url": null,
        "images": [
          {
            "shortcode": "allthethings",
            "url": "mxc://example.org/custom-image",
            "body": "All the things"
          }
        ],
        "partial": false
      }
    ],
    "partial": false
  }
}
```

By default only emoticon-capable images are included.
Use `?usage=sticker` to select sticker-capable images instead, including sticker-only entries.
Each image exposes independent `emoticon` and `sticker` booleans and optional bounded `info` metadata.
Mixed-use images appear in both modes; the default response stays compatible with existing reaction pickers.
Per-image `usage`, when present, overrides the pack's usage; absent or empty usage permits both emoticons and stickers.
Malformed image entries are skipped without losing valid siblings.
An empty object clears a pack without marking it partial.
A pack with no `images` key, which Cinny writes before adding any, is empty in the same way; an `images` value that is not an object is invalid.
Within one pack, names that collide after trimming retain the first usable entry in deterministic source-key order and mark the pack partial.
Shortcodes and descriptions are untrusted plain text and must never be interpreted as HTML.
Images and pack avatars must be structurally valid MXC URIs of at most 2,048 UTF-8 bytes.
Names are bounded to 100 UTF-8 bytes before trimming, with C0/C1 controls rejected, matching reaction display-name validation.
Display names and descriptions are capped at 256 and 1,024 bytes respectively.

Each source is capped at 128 KiB of stored JSONB or rendered JSON in PostgreSQL before transfer and JSON decoding.
The size result is computed once per candidate; checking rendered size as well prevents compressed oversized JSON from bypassing the limit.
At most 66 source candidates are examined from one database snapshot, and at most 64 nonempty room packs and one personal pack are exposed, with at most 512 entries examined per pack and 1,000 images returned overall.
Enabled packs count toward the 64.
These three limits are not spent in the order packs are returned in.
They go to the personal pack, the current room, enabled packs and then spaces, so enabled packs never push out the current room's own, but can push out a space's.
The top-level or per-pack `partial` flag reports skipped invalid/oversized content or truncation, including the source-candidate scan limit.
Cleared packs and packs without images for the requested usage do not consume the returned-pack budget.
Spending the image budget only reports truncation when a later examined source actually has images for that usage.
The last pack to receive images is marked partial if they were truncated; packs after it in that spending order are omitted.
Membership authorization, relationship validation, ancestor traversal, and pack discovery use one database statement snapshot.
An empty result does not prove absence upstream while initial sync is incomplete.
Consumers should re-read when opening the picker and after reconnecting.

A client that caches packs drops all of an account's cached packs on any of these frames, since a pack in one room may be enabled in every other:

| Frame                  | When                                                                                                                        |
| ---------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| `room_details.changed` | `sources` names `image_packs`: a pack in one of the account's rooms was stored, replaced, cleared or redacted               |
| `room_details.changed` | `sources` names `space_graph`: the account joined or left a room, or a space link or the evidence for one changed           |
| `account_data.changed` | `event_type` is `m.image_pack.rooms`, `im.ponies.emote_rooms` or `im.ponies.user_emotes`: the enabled list or personal pack |

The homeserver does not send a pack again when it is redacted.
The [redaction repair worker](room-metadata.md) applies the stored redaction to the pack, usually within seconds, and then announces it.

The SDK UI room list does not request image-pack state and does not expose configuration to add required state.
Axon therefore runs one additional state-only Simplified Sliding Sync connection per active account run, requesting both room-pack types with all state keys in batches of 100 rooms and no timeline events.
The transport uses raw SDK HTTP requests, disables SDK retries, and projects only allowlisted pack and hierarchy state through the shared state persistence helper.
It never submits a response to SDK sync processing, so summary fields, recency, pagination tokens, timelines, and extensions cannot overwrite the primary connection's SDK state.
The connection also requests parent/child links, creation and power-level state, and the local user's membership so inherited packs hydrate after restart.
Since [ADR 0126](adr/0126-room-detail-acquisition-and-coverage.md) it also carries guest-access and server-ACL state for [room metadata](room-metadata.md#sync-coverage-and-remaining-acquisition), as connection `axon-state`.
It does not request whole member lists; one-way claims without cached sender membership remain unverifiable.
The projection retains existing timestamp guards and redaction/departure handling.
A cleared pack, or one the SDK cannot parse, is persisted as it is, since this connection is the only one that delivers it.
Space parent and child clears with `{}` are persisted unchanged; an absent `via` removes the relationship.
The account run owns, cancels, and joins this worker before restart, preventing duplicate workers and retained SDK clients.
Each long poll has a 30-second server wait and 90-second client/outer deadline.
Successful polls are paced at least one second apart; failures retry with exponential backoff from two to 60 seconds without interrupting message sync.
Transient failures retain the sync position; only an unknown-position response resets it.
ADR 0124 records the transport decision.
Each poll is a long-poll to the ADR 0122 homeserver load gate: it waits while the gate's breaker is open, holds no slot while polling, and leaves a held slot when it times out.
The connection starts fresh after restart, so existing packs hydrate without a manual re-sync or historical-event backfill.
Personal pack updates use the existing generic account-data sync path.
Structured sync diagnostics are available through the normal tracing configuration; no separate developer-mode switch is required.
See the targeted DEBUG configuration below.

Picker images can be fetched through the existing authenticated original and thumbnail media routes before they have ever been used as reactions.
Current account-scoped emoji and sticker packs authorize these previews; removed or redacted room packs, departed rooms, invalid entries, and another account's packs do not.
Preview authorization examines matching packs in keyset pages of at most 66 candidates until a usable image/avatar matches or the candidates are exhausted.
A ten-second overall deadline bounds the scan; expiration is an operational error rather than a false 404.
Attachment lookups still take precedence, preserving encrypted attachment descriptors.
Pack MIME declarations are not trusted: only PNG, JPEG, GIF, and WebP signatures receive inline image MIME types; other bytes remain `application/octet-stream` with `nosniff`.
Authorization precedes conditional ETag handling for originals and thumbnails.
Media storage continues to use the existing per-object limits and globally bounded cache.

API clients can also embed an emoji image in a text message using the existing `format: "org.matrix.custom.html"` and `formatted_body` send fields.
Use an `img` with an MXC `src`, `data-mx-emoticon`, a readable `alt` such as `:wave:`, and bounded dimensions, following MSC2545.
Keep the shortcode in the plain `body` fallback.
Axon stores the first 64 distinct image references in document order from sanitized HTML bodies of at most 64 KiB.
Authorization follows the timeline's latest valid edit, excluding stray replacement content, other senders' edits, and superseded edits.
Those references continue authorizing media after a pack changes, subject to account isolation, room departure, and authorized redaction of the reference or an edit's target in the same room.
Proven redaction authority is retained, so demoting a moderator does not restore a redacted image.
The upgrade preserves preexisting same-room redactions across all event types before serving traffic.
Creation and power-level state arriving after a redaction re-evaluate its authority atomically; concurrent room writes are serialized under configured database deadlines.
Historical messages are reparsed by a paced background worker in restart-safe batches of at most 32 rows, using the isolated maintenance connection.
Each batch has a ten-second overall deadline; failures retry and committed progress survives restart.
At the pacing ceiling of roughly 32 messages per second, one million pending messages take at least 8.7 hours; parsing and database load extend that estimate.
The startup migration builds its indexes non-concurrently and preserves historical redactions before accepting traffic, so large event stores should schedule an upgrade maintenance window.
Historical content objects larger than 128 KiB are skipped with an empty projection.
Identical re-delivery also repairs a pending projection without replacing stored event content.
This does not change the standalone sticker or reaction send APIs.

To send a selection, use the existing reaction endpoint with its unchanged MXC key and optional display name:

```json
{
  "key": "mxc://example.org/custom-image",
  "shortcode": "allthethings"
}
```

The optional `shortcode` requires a valid MXC key and is written as top-level metadata in the outgoing `m.reaction` content.
The key alone determines reaction grouping and withdrawal.
Requests without `shortcode` send the MXC annotation key without a display-name field, so independently distributed clients can upgrade separately.
Receiving clients may show a generic custom-reaction label when no display name is available; omitting the name does not change grouping or withdrawal.

## Managing packs

These routes create, edit and enable packs ([ADR 0156](adr/0156-image-pack-management.md) sections 1, 2, 5 and 6).
A client uses them only when `GET /v1/capabilities` has `image_pack_management: true`.
All are under `/v1/accounts/{account_id}`:

| Route                                 | What it does                                                                        |
| ------------------------------------- | ----------------------------------------------------------------------------------- |
| `GET /image-packs`                    | Every pack the account can use, and the enabled ones that are not available         |
| `POST /image-packs`                   | Creates a pack in a room, or for the user alone                                     |
| `POST /image-packs/images`            | Uploads a staged image for a pack and returns its `url` and `info`                  |
| `PUT /image-packs/enabled`            | Offers a pack in every room, or stops                                               |
| `GET /rooms/{room_id}/image-packs`    | A room's own packs, and whether the account may add one; one pack with `?state_key` |
| `PATCH /rooms/{room_id}/image-packs`  | Edits a pack                                                                        |
| `DELETE /rooms/{room_id}/image-packs` | Clears a pack, with `?state_key`                                                    |

A pack is addressed by its room ID and state key.
The state key may be the empty string, so it is always in the query or the body and never in the path.

Lists are read from the sync cache and leave the images out; asking for one pack returns them.
There, each image's `shortcode` is its exact key in the pack, outer whitespace included, because that is how an edit names it.
`unusable_shortcodes` names the entries Axon cannot show, so that an editor can remove them.
A pack whose content cannot be read at all is still listed, as `partial` and with no images, so that it can be deleted.
`can_edit` and `can_add` come from the room's power levels as the SDK has them, and are false while the account is not connected.
`can_edit` covers every form an edit would write.
The homeserver has the last word, and a refusal is a `403`.

### Editing a pack

An edit names only what changes: text, `usage`, images to add or change, `rename`, and `remove`.
Null clears a text field, and leaving it out keeps it.
Axon reads the pack from the homeserver, applies the edit to that JSON and writes the result, one edit of a pack at a time.
So people editing different images do not undo each other, and fields Axon does not know are kept.
Another client's edit can still be lost if it lands between that read and write, since Matrix has no conditional write.

Axon writes new packs as `m.room.image_pack` only.
It edits an existing pack in the form it has: a legacy pack stays legacy, and a stable pack with a legacy copy has both written.
The stable write decides the result, and a failure to update the copy is only logged.
Changing a pack's `usage` also removes the usage that legacy packs keep on each image.

Nothing is written when an edit is refused:

| Status | Code                           | Meaning                                                                                                       |
| ------ | ------------------------------ | ------------------------------------------------------------------------------------------------------------- |
| `400`  | `bad_request`                  | A shortcode is not 1 to 100 ASCII letters, digits, `-` or `_`, or a URL, name or description is not valid     |
| `409`  | `image_pack_shortcode_taken`   | `shortcodes` lists names that already have another image, or more than one; send `replace: true` to take them |
| `409`  | `image_pack_shortcode_missing` | `shortcodes` lists names to rename that the pack no longer has                                                |
| `413`  | `image_pack_too_large`         | The pack would have more than 512 images, or its content would be over 60 KiB                                 |

A pack that another client made larger can still be edited, as long as the edit does not add images or make it larger.
Matrix limits an event to 64 KiB, so a pack with long names or descriptions can reach that before 512 images.

Images are uploaded first, by staging each with `POST /media/uploads` and then calling `POST /image-packs/images`.
Axon accepts PNG, JPEG, GIF and WebP by their bytes, whatever type was declared, up to 10 MiB and 16,384 pixels a side, and reads the dimensions itself.
It checks that the file is complete and decodes it, or the first frame of an animation, and refuses one that takes more than 64 MiB decoded, which is about 22 megapixels.
They are not encrypted, because everyone who can see the pack has to be able to load them.

Deleting a pack stops enabling it for this account and then writes `{}`, since Matrix cannot remove a state event.
A pack with a legacy copy needs permission for both, and the copy is cleared first.
If either write fails, so does the request, and the pack is still listed and can be deleted again.

### The user's own packs

A pack created without a `room_id` is the user's own.
All of them are in one private, unencrypted room of type `com.beeper.image_pack`, which Axon creates with the first one.
They are always enabled.
Leaving that room deletes them.

Before adding a pack, Axon asks the homeserver for the room's join rule and members.
If anyone else is joined or invited, or others could join, the pack goes to the next such room, or to a new one.
If the homeserver does not answer, the request fails, and no room is created on a guess.

`state_key` is a UUID that the client chooses and keeps when it retries.
A retry returns the pack an earlier try made, as it is now, and finishes enabling it.
One case remains: when the response to creating the room is lost and the retry comes before the new room has synced, there is a second room.

### Enabling a pack

Enabling makes the same change in `m.image_pack.rooms` and in the legacy `im.ponies.emote_rooms`, and keeps everything else each holds.
If only the legacy list exists, the stable one starts as a copy of it.
The stable write decides the result.
Axon updates its own copy and sends `account_data.changed` after each write, so a read straight afterwards has the change.
At most 256 packs can be enabled.
With that many, creating a pack that would be enabled is a `400` and nothing is written.
The one exception is another client filling the list while the pack is being created: the pack then exists without being enabled, and is listed as such.
One that is no longer available can still be disabled; `unavailable` in `GET /image-packs` lists those.
A pack that was just created is listed there too, with `joined: true`, until it has synced.

`scripts/image-pack-test.sh` tests all of this against a real Synapse ([integration testing](integration-testing.md#image-packs-adr-0156)).

## Standalone stickers

`POST /v1/accounts/{account_id}/rooms/{room_id}/send-sticker` sends an existing MXC image as a standard `m.sticker` event, without uploading it again.
The SDK send path handles room encryption; optional `reply_to` and `thread_root` fields use the same relation semantics as text and media sends.
The existing mutation deadline bounds the SDK operation.
A successful send is logged with account, room, and resulting event IDs.

```json
{
  "body": "A mountain",
  "url": "mxc://example.org/mountain",
  "info": { "w": 278, "h": 185, "mimetype": "image/png", "size": 129986 },
  "thread_root": "$optional-thread-root"
}
```

`body` must be nonblank plain text of at most 1,024 UTF-8 bytes without control characters.
`info` is optional at the Axon boundary; the outgoing Matrix event always includes an object, even when source metadata is absent.
Only `w`, `h`, `size`, `mimetype`, and `is_animated` are copied from image-pack metadata.
Dimensions must be between 1 and 16,384; declared size is at most 100 MiB; MIME metadata supports PNG, JPEG, GIF, and WebP.
Malformed pack metadata is omitted and marks its pack partial, while a usable image remains selectable.
Invalid send metadata returns 400 before calling the gateway.
Sticker-only images authorize previews under the same account, membership, redaction, and resource limits as emoji images.
Received stickers use the existing generic timeline ingestion and attachment media authorization paths.

## Troubleshooting discovery and inheritance

Temporarily add these directives to the server's normal log filter:

```text
axon_store::image_packs=debug,axon_api::routes::image_packs=debug,axon_sync::image_packs=debug
```

Open the emoji or sticker picker in the affected room, then find `image pack inheritance stopped` using its `account_id` and `room_id`.
The log records the terminal `stop_room_id`, ancestor count, and aggregate parent-link evidence from the same database snapshot as discovery.
Its `stop_reason` distinguishes:

- `no_parent_link`: the terminal room has no cached `m.space.parent` event.
- `no_canonical_parent`: parent events exist, but none declares boolean `canonical: true`.
- `invalid_parent_link`: canonical claims are redacted or lack a usable nonempty `via` list.
- `parent_not_joined`: usable canonical claims exist, but their parents are not positively joined locally.
- `parent_not_space`: joined canonical parents lack cached creation state identifying them as spaces.
- `unverifiable_parent`: a joined canonical space has neither a usable reciprocal child link nor locally verifiable sender permission.
- `cycle` or `depth_limit`: traversal reached its existing safety bounds, also reported by the response's `partial` flag.

A normal successful chain also ends with a reason, usually `no_parent_link` at the outermost space.
Check `ancestor_count` and `stop_room_id` before interpreting the reason as a problem with the original room.
When multiple claims fail at different stages, the reason identifies the furthest stage reached by any candidate; evidence counts expose the earlier exclusions.
Additional evidence queries run only while the store DEBUG diagnostic is enabled, and do not change discovery results.

`selected image pack` identifies each returned source room/event, selected image count, images filtered by emoji/sticker usage, and partial content.
It also names the pack's `source`.
`image pack discovery completed` records fetched source count, returned pack/image counts, enabled pack count, invalid source count, usage-filtered image count, partial status, and total elapsed milliseconds.
These records help distinguish missing inheritance, usage filtering, malformed packs, and response limits.

Sync DEBUG records identify worker startup/shutdown, per-room projection attempts and malformed/ignored event counts, and hydration/update/recovery progress with room/state counts, requested/next room ranges, and request/processing durations.
Unchanged successful polls do not emit progress records.
Retry warnings include the failure category, Matrix HTTP status when available, request duration, retry delay, and whether an unknown position reset the connection.
Projection attempts are not success counts: persistence failures retain the shared state-ingestion warning with account, room, and event type.
Logs do not include pack names, shortcodes, image URLs, event bodies, access tokens, or opaque sync positions.
