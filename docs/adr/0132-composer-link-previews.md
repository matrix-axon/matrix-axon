# ADR 0132 — Composer link previews

**Status:** Accepted and implemented: the shell plugin in [PR 1045](https://github.com/matrix-axon/matrix-axon/pull/1045), the web composer in [PR 1070](https://github.com/matrix-axon/matrix-axon/pull/1070), edit previews (section 8, [PR 1069](https://github.com/matrix-axon/matrix-axon/pull/1069)) in [PR 1116](https://github.com/matrix-axon/matrix-axon/pull/1116) and [PR 1117](https://github.com/matrix-axon/matrix-axon/pull/1117), and the server's check against the link-identity fixture (delivery item 4) in `axon-core`. Follow-ups: [issue 1031](https://github.com/matrix-axon/matrix-axon/issues/1031), [issue 1058](https://github.com/matrix-axon/matrix-axon/issues/1058), [issue 1107](https://github.com/matrix-axon/matrix-axon/issues/1107), [issue 1131](https://github.com/matrix-axon/matrix-axon/issues/1131) and [issue 1132](https://github.com/matrix-axon/matrix-axon/issues/1132). Extends [ADR 0125](0125-ios-first-incoming-sharing.md); supersedes nothing. Amended by [ADR 0138](0138-matrix-link-previews.md) for Matrix links (§§ 1, 5, 6 and 8), and on 2026-12-17 in place for an automatic homeserver option in the browser and its default (§§ 2, 4 and 6).

## Context

[ADR 0125](0125-ios-first-incoming-sharing.md) built every part of a bundled link preview except the ordinary composer:

- The server accepts `url_previews` on `/send` and `/send-media`.
  It writes both `m.url_previews` ([MSC4095](https://github.com/matrix-org/matrix-spec-proposals/pull/4095)) and `com.beeper.linkpreviews`, and attaches a staged thumbnail, encrypted in an encrypted room ([send contract](../bundled-link-previews.md)).
- `POST /v1/accounts/{account_id}/link-previews/generate` asks the account's homeserver for a preview, through Axon.
- The web client renders received previews in rooms and threads, and never fetches a linked page to do it.
- The iOS Share Extension builds a preview on the device with a restricted HTTPS reader, and offers the homeserver as a separate, confirmed option.

The composer still sends a bare link.
Recipients then see either no card, or a card their own client builds after the fact.
Element Web, for example, asks the recipient's homeserver in unencrypted rooms, and the developer option in Element X iOS fetches the page from the recipient's device.
Either way the recipient discloses the link, or their address, without having chosen to.

A preview built by the sender and sent with the message avoids that.
It is what Signal, WhatsApp and iMessage do, and it is the model MSC4095 standardizes.

The composer is one Preact component on every platform: the browser, and the Tauri shell on macOS, Windows, Linux, iOS and Android.
What differs is whether the client can fetch a web page at all.

- **A browser cannot.**
  CORS hides another origin's response from the page, and Axon's own server does not crawl websites (ADR 0125).
- **The shell can**, but only through code it owns.
  The webview's `connect-src` is limited to the shell, and the shared transport of [ADR 0127](0127-shared-shell-http-client.md) is to be narrowed to Axon-server paths ([issue 893](https://github.com/matrix-axon/matrix-axon/issues/893)).

### No usable operating-system API

Only Apple platforms have one.
`LPMetadataProvider` (iOS 13, macOS 10.15) was the first iOS share implementation, and ADR 0125 replaced it on 2026-11-02 after a network-boundary review.
It cannot be confined to public destinations, it fetches subresources on its own, and it returns no description.
Android, Windows and Linux have no link-metadata API in the platform; every client there fetches and parses the page itself.

### Prior art

| Client                 | Who builds the preview                                    | Composer control                                                   |
| ---------------------- | --------------------------------------------------------- | ------------------------------------------------------------------ |
| Signal                 | Sender's device; HTTPS only, every redirect re-checked    | First link only; X discards it, and that link is not fetched again |
| WhatsApp, iMessage     | Sender's device; sent with the message                    | Discard                                                            |
| Telegram               | Telegram's servers                                        | Discard, choose the link, media size, above or below the text      |
| Slack, Discord         | Their servers                                             | Discard; `<link>` suppresses an embed in Discord                   |
| Element Web            | Homeserver `/preview_url`, bundled behind a labs flag     | Per-room and per-device settings; encrypted rooms off by default   |
| gomuks, Sable, Beeper  | Bundled with the message (MSC4095 or its Beeper spelling) | Sable lists "links that will be previewed" and can remove them all |
| Element X iOS (option) | Recipient's device, with `LPMetadataProvider`             | None; the pattern this ADR avoids                                  |

MSC4095 adds the rules this ADR relies on: an empty `m.url_previews` means the sender wants no previews, a preview's URL must appear in the body, a client should only generate previews for text the user wrote, and a fetch should refuse non-public addresses after resolving DNS.

## Decision

### 1. The composer authors bundled previews, up to three per message

Each distinct eligible link in the draft gets its own card, in the order the links appear, up to three.
Two links are the same link when their WHATWG URL serializations are equal: `new URL(link).href` in the composer, which is what `previewPreflight` compares, and the `url` crate's serialization on the server, which rejects a send whose previews name one destination twice.
So host case, a default port, an empty path versus `/`, and the percent-encoding the parser normalizes all collapse to one link, while a different fragment, or a trailing slash on a non-empty path, does not.
A repeated link shares the card of its first occurrence, whose exact text is the card's `matched_url`, and discarding that card discards every occurrence.
The fourth and later links get no card.
Discarding a card does not give its slot to a later link, which would surprise the user and cost another fetch.
Three is a composer limit, well inside the server and renderer cap of eight and the 32 KiB metadata budget.

A link is eligible when the existing static check accepts it (`nativePreviewLinks`, first in `incoming-share/urls.ts`): HTTPS, a public-looking DNS name with no IP literal, no credentials, no internationalized label, and no reserved suffix such as `.local`, `.onion` or `.test`.
That check moves to a shared module, because the composer and share recovery must agree on it; the web PR moved it to `clients/web/src/preview-links.ts`, beside the link identity.

> **Amended by [ADR 0138](0138-matrix-link-previews.md) § 1.** A Matrix link (matrix.to or `matrix:`) is never eligible, though it passes the static check: the recipient's client builds its card instead, from the recipient's own access.

### 2. Two sources, in a fixed order, never escalating on their own

1. **This device.**
   Available only in the shell.
2. **The homeserver**, through the existing `/link-previews/generate`.
   Used only when the user taps "Try homeserver" on a card that the device could not fill, and only if the setting allows it.
   In the browser, where there is no device source, a card starts in that state when the setting allows the homeserver.

The homeserver is never asked automatically.
ADR 0125's reason holds here: its plaintext request can enter the homeserver's logs even when the destination room is encrypted, so each disclosure is a separate, explicit choice for that link.

> **Amended 2026-12-17.** A browser user may instead choose, in the setting (§ 4), to have the homeserver asked for every link they add, with no tap.
> The disclosure above is unchanged; the choice to make it moves from each link to the setting, and the setting says so plainly.
> This follows what other browser clients do (gomuks, for one, sends the same request through its own backend, from a per-link button) and gives a browser user the same hands-off composer the shell has.
>
> - The homeserver is the source such a card asks on its own, in place of the device: the same timing as a device lookup (§ 5), so only a complete link is ever sent, and a pasted one at once.
> - It applies in encrypted rooms too, as the setting's text warns.
> - Removing a link aborts the client's wait for its card, but not the server's lookup: `/link-previews/generate` runs detached, so the homeserver still fetches the page and Axon still stages a thumbnail, which expires unused.
> - A failed card offers **Try again**, as it does after a tap.
> - A device failure still never escalates to the homeserver: this setting has no device source.

### 3. One restricted fetcher in Rust, for all five shell platforms

A new in-repo Tauri plugin, `axon-link-preview`, fetches and parses a page and its preview image.
It is a separate plugin from `axon-http`, so it neither depends on the transport's any-URL reach nor blocks narrowing it.

It shares the network and metadata rules of the Swift reader in `incoming-share/Sources/AxonIncomingShare/PreviewNetwork.swift`.

- **Hosts:** the static check above, repeated natively for the first URL and every redirect and image URL.
- **DNS:** query only the origin's A records, and require a public IPv4 address.
  An origin's AAAA records are never used, because a global IPv6 address can be an operator's NAT64 mapping of a private IPv4 service.
  On an IPv6-only network, a public IPv4 target is reached through a NAT64 prefix discovered with RFC 7050 (`ipv4only.arpa`), as `PreviewNAT64.swift` does.
  An origin with no A record fails as `public_ipv4_required`, whether the site is IPv6-only or the name does not exist ([issue 1059](https://github.com/matrix-axon/matrix-axon/issues/1059)).
  The Apple resolver cannot tell the two apart: `DNSServiceGetAddrInfo` reports a nonexistent name as `kDNSServiceErr_NoSuchRecord`, measured on macOS, in the plugin and the Swift reader alike.
  The Linux, Android and Windows backends see NXDOMAIN and fold it into the same answer, so every platform reports one kind, and the copy names both causes: no IPv4 address was found, check the link, and IPv6-only sites cannot be reached.
- **Connection:** connect only to the validated address, so a second resolution cannot rebind it.
  TLS 1.2 or later, verified against the original host name, with no certificate-related network fetches and no proxy.
- **Request:** a plain `GET` with no cookies, credentials, or auth headers, and `Accept-Encoding: identity`.
- **Redirects:** followed by hand, at most six hops, each one validated as a new request.
- **Responses:** only status 200 is used.
  Headers are capped at 32 KiB and an image at 2 MiB.
  Both readers stop at the end of the HTML head or check the first 256 KiB for a usable description or preview image reference, whichever comes first.
  If the probe finds neither a usable description nor an image reference, or a title is still open, the same response can continue until the head or response ends, the tag budget is exhausted, or the reader reaches 1 MiB.
  The continuation has a four-second budget and reserves six seconds on the shared deadline for parsing and fetching an image.
  If the connection closes exactly at the checkpoint, the collected prefix remains usable even if the response declared a longer body.
  The checkpoint probe is conservative around raw text and nested markup.
  The Rust and Swift HTML parsers can recover differently from unusual markup, including `noscript` and foreign elements.
  When that optional budget expires, the reader extracts metadata from the bytes already received and drops any unfinished title.
  The head ends at `</head` or `<body` followed by whitespace, `/` or `>`; neither reader tokenizes, so one inside a script still ends it.
  Only the bytes before the 513th `<` are parsed, which bounds the tree.
  A heavier head keeps the metadata that came before the cut instead of losing its card; on 36 measured pages none passed 292 `<`, and every preview tag came within the first 160.
- **Time:** one 25-second deadline covers the wait for a slot, the page, its redirects and its image, and the caller can cancel at any point.
  An image that misses it is unavailable, and the page's text is kept.
- **Concurrency:** at most two lookups at once across the app.

Metadata uses the same fields in the same order as the Swift reader:

- title: `og:title`, `twitter:title`, `<title>`
- description: `og:description`, `twitter:description`, meta `description`
- site name: `og:site_name`
- image: `og:image:secure_url`, `og:image`, `twitter:image`, `twitter:image:src`

Each text field is normalized as `TextShare.previewField` does: whitespace is trimmed, and a value that is empty or longer than the send contract's limit (300, 1,000 and 120 UTF-16 code units for title, description and site name) is dropped, not truncated.
The composer applies the same rule again to every card, from either source, before it can be sent, so an out-of-range field can never reach the server.

The page is parsed by html5ever into `markup5ever_rcdom`'s tree, and the plugin selects the fields from that tree itself; nothing runs scripts.
The shell's lockfile already has `html5ever` and `markup5ever` 0.39.0, so the parser is not duplicated.
This paragraph first named the [`webpage`](https://crates.io/crates/webpage) crate, and the plugin PR set it aside because it cannot follow the Swift reader's rules.
It keys `<meta>` tags in a `HashMap`, so a repeated tag's last value wins where the Swift reader takes the first.
It also trims a value before the length check, which the Swift reader makes first.
The shared fixture's metadata cases pin those rules, along with what was measured from Foundation and SwiftSoup.
Foundation's trim includes U+200B, and SwiftSoup collapses neither a no-break space nor a vertical tab inside a title.
The image is decoded with the `image` crate, whose 0.25 release is already in the lockfile, with decoder limits set before allocation.
The lockfile builds it only with its PNG and TIFF codecs, so the plugin enables JPEG, GIF and WebP decoding and JPEG encoding, which adds those codec crates.
It is scaled to at most 1200 pixels on its longest side and re-encoded as JPEG, or PNG when it has transparency, so it always fits the upload contract (2 MiB, 4,000,000 pixels).
Re-encoding also drops EXIF and other embedded metadata.
SVG and animated formats are not accepted as previews; a GIF contributes its first frame.

**Why not reuse the Swift reader on iOS?**
One composer path is simpler to reason about and to test, and the Rust plugin already has to exist for the other four platforms.
The Share Extension keeps its Swift reader, because it is a separate process with no Rust runtime.
That leaves two implementations of one boundary, which the "no duplicate code" rule exists to prevent.
So the host, address and NAT64 cases become one shared fixture that both test suites read, and a change to either implementation that disagrees with it fails a test.

### 4. Per-device setting

`linkPreviews` in the web settings store (localStorage), with these values:

- `off`: no cards, no fetches.
- `device`: build previews on this device only.
- `device+homeserver`: as `device`, plus the per-card "Try homeserver" button.
- `homeserver-auto` (added 2026-12-17): the homeserver, asked for each link without a tap (§ 2, as amended), and never the device.

A value names what the user permits; a source the platform lacks is unavailable rather than an error.
The shell offers all three values.
The browser offers two: Off, and "Homeserver, when I ask", stored as `device+homeserver`, with "on this device" shown as unavailable.
A browser card therefore starts in the "Try homeserver" state, and a stored `device` behaves as `off` there.
Stored values do not move between the browser and the shell, because each has its own origin and so its own localStorage, but this rule makes any stored value safe on either.
The default is `device` in the shell and `off` in the browser.

> **Amended 2026-12-17.** The browser offers three: Off, "Your homeserver, when you ask" (`device+homeserver`), and "Your homeserver, automatically" (`homeserver-auto`), whose text says every link is sent to the homeserver as the user writes, before sending, even in an encrypted room.
> The shell does not offer `homeserver-auto`, since its device source comes first; were one stored there, it would mean what it says, and the page would list it so that it stays visible and can be changed.
> The browser's default is now `device+homeserver`, so a browser card starts with its **Try homeserver** button, as gomuks's composer does, and nothing is disclosed until the user taps it.
> A link the user neither asks the homeserver about nor discards is no choice, so a send with no such act omits `url_previews`, as the old default did, and recipients stay free to preview (§ 6, as amended).
> The new default reaches only a browser that has never stored settings: one that has stores the value it had, usually `off`, since the whole settings object is written on any change.

The setting is per device, like Element's encrypted-room settings, because what a device can do and which network it is on differ between devices.
The settings page explains that a device lookup shows the site your address when you type a link, before you send it, and that the homeserver option discloses the link to your homeserver even in encrypted rooms.

### 5. Composer behavior

- A typed link's lookup starts about 400 ms after the link is complete, that is, followed by whitespace, not while the cursor is still inside it.
  A pasted link's lookup starts at once, as in Signal, so the site sees the user's address before the card can be discarded.
  Deferring the pasted case is tracked in [issue 1031](https://github.com/matrix-axon/matrix-axon/issues/1031).
- Once a preview is ready, its link counts as complete while the same destination stays in the draft, including after removing trailing whitespace or adding a Markdown label.
- Removing a link from the text cancels its lookup and removes its card.
- Each card shows the site's host name prominently, with the title, description and image, and an X that discards it.
  A discarded link is remembered, by link identity, for the rest of that draft: it is not looked up again and gets no new card, even if the user deletes it and types it again.
  That record only governs cards; what is sent depends on the body alone (section 6).
- Results are cached in memory for about 20 links, so retyping or moving a link does not fetch it again.
  The cache holds normalized metadata and thumbnail bytes, never an `image_upload_id` (see section 7).
- Lookups start only for links the user adds.
  A link is added when an edit makes it appear in the text, by typing, pasting, or changing an existing link.
  Links already present in a restored draft are not added: they get no card and no lookup, even after the user edits other text, until the user retypes or re-pastes them.
  Opening a room or editing unrelated words therefore never causes a fetch.
- No cards for a message with attachments, or for a message containing a spoiler, which the renderer would hide anyway.
  Edit mode has its own rules (section 8).
  The thread composer behaves the same as the room composer.

> **Amended by [ADR 0138](0138-matrix-link-previews.md) § 1.** None of this applies to a Matrix link: it gets no card and no lookup.

### 6. What is sent

> **Amended by [ADR 0138](0138-matrix-link-previews.md) § 1.** A Matrix link is not an eligible link here: the rules below are applied as if the body's Matrix links were not in it.

MSC4095 gives the field three meanings, and the composer chooses between them deliberately.
A non-empty list is the whole set of previews: recipients' clients preview those links and no others.
An empty list means the sender wants no previews.
An omitted field leaves recipients' clients free to scan the body and build their own.

The body being sent is authoritative: this is the body after composer formatting, the same one the server matches against, and only cards whose link appears in it as a complete bare link count.
The first rule that matches decides the field:

1. **Setting `off`, or a send the composer does not author previews for** (a message with attachments, or one containing a spoiler; section 5): omit the field, exactly as today.
   An edit follows section 8 instead.
2. **At least one card kept and ready** after the size check below: send those cards, in text order.
3. **The body contains any eligible link** (section 1): send `url_previews: []`.
   This covers a link whose card was discarded, is still loading or failed, a link past the third, a discarded link the user deleted and typed again, and a link from a restored draft.
4. **Otherwise** (no eligible link in the body): omit the field.

So once previews are on, an eligible link is previewed only from a card the user kept.
Omitting the field instead would let a recipient's client build a preview the sender never saw, and perhaps disclose the link to that recipient's homeserver.
The cost is that a link sent before its lookup finishes, or whose lookup failed, has no preview for anyone, as in Signal.
Links the static check rejects, such as plain `http` links, get no card and do not trigger rule 3, so a message containing only those still omits the field.

> **Amended 2026-12-17.** Where no source runs on its own, rule 3 applies only when the user acted on an eligible link in the body: tapped **Try homeserver** on its card (so the card is loading, failed or ready), or discarded it.
> Otherwise the field is omitted, as under rule 1.
> This is the browser under `device+homeserver`, now its default (§ 4, as amended); the shell under `device` or `device+homeserver`, and `homeserver-auto` anywhere, keep rule 3 as written, because there the user chose a source that asks on its own.
> A user who neither asked nor discarded made no choice, and sending `[]` would change what recipients see compared with the old default of `off`, without the user knowing.
> That covers every link without such an act: a card still offering **Try homeserver**, a link typed last and sent with nothing after it (so it never got a card, § 5), a link past the third, a link from a restored draft, and a link added in a media caption's edit, which gets no card (§ 8).
> A draft keeps its acts only while it stays open: a restored draft starts with none, so a link discarded before a room switch or a reload is sent without the marker ([issue 1544](https://github.com/matrix-axon/matrix-axon/issues/1544)). A reopen after a failed edit save keeps them, like the discards § 8 already carries.
> These differ from the shell's, where the device would have looked each one up, so `[]` there keeps the rule that a link is previewed only from a card the sender saw.
> Once the user has acted on one eligible link, rule 3 sends `[]` for the whole message, since the field cannot name links one by one; a ready card still makes rule 2 send the whole set.
> In an edit (§ 8), an added link calls for `[]` only when the user acted on it; removing one of the message's cards still does.

A lookup in progress never delays sending.

**The size check covers the whole message, not only the previews.**
The server enforces both a 32 KiB preview budget and a 40 KiB limit on the serialized content: body, formatted body, reply and thread relations, and both preview spellings.
So before any image is uploaded, the composer builds the exact request it is about to send and runs the existing `previewPreflight` on it (`incoming-share/contract.ts`, which mirrors the server and already reserves room for each encrypted image descriptor).
Image slots are checked with a placeholder upload id, since the real ids do not exist yet.
If the check fails, the composer degrades in a fixed order and re-checks after each step:

1. Drop the last card's image, then the image of the card before it, and so on.
2. Drop the last card, then the one before it, and so on.

Once every card is dropped for size, rule 3 applies and the field is `[]`.
Even `[]` can fail the check, but only when the body alone is near the limit, because the ordinary send path without the field allows a larger body.
If the user discarded none of the body's links, the field is then omitted, and the server's ordinary limits decide the send exactly as they do today.
If the user discarded one of them, omitting the field would expose that link, so the composer does not do it silently: it says the message is too long to carry its "no previews" marker, and the user either shortens it or sends it without the marker.
This is the only use of the discard record at send time, and it counts only discarded links present in the body being sent.
A preview therefore never turns a sendable draft into a rejected one, and a discarded link is never exposed without the user's choice.

A server rejection of a request that carried previews, despite the check, is a definite failure, not an unknown outcome.
These responses count as a preview rejection:

| Response                | Cause on a preview send                                                                                                   |
| ----------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| 413 `preview_too_large` | The 32 KiB preview budget                                                                                                 |
| 413 `event_too_large`   | The 40 KiB content budget, which means the client's mirror has drifted, or an explicit size rejection from the homeserver |
| 413 `payload_too_large` | A thumbnail's bytes, when the server claims the upload                                                                    |
| 400 `bad_request`       | Invalid preview metadata or image; the server has no more specific code                                                   |
| 404 `not_found`         | A thumbnail upload the server could not claim, because it expired, was consumed, or belongs to another account            |

The message stays a failed echo with its usual Retry and Discard actions, and the echo records that its previews were rejected.
Retry then sends the same text with no cards, so rule 3 sends `[]`.
Resending the same previews would only be rejected again, and omitting the field would hand the links back to recipients' clients, so Retry does neither.
If the rejected request already carried `[]` and failed for size, Retry applies the size check above to `[]`, including its question when a discarded link is in the body.
One of these codes caused by something other than the previews, such as a 404 for the room, loses the cards on Retry too; that Retry fails for the same reason anyway, so only the cards are lost.
Any other failure, such as a 5xx, a timeout or an unknown outcome, keeps the cards, and Retry uploads their thumbnails again as section 7 describes.
Nothing is retried automatically.

### 7. Thumbnails are bytes until the moment of sending

A staged upload handle is owned by the account, expires on the server's schedule rather than the draft's, and is consumed when a send succeeds.
A handle kept in a cache or a draft can therefore be gone by the time it is used, and the whole send then fails with 404 when the server claims it.
So a card holds its thumbnail as bytes, and a handle exists only for the length of one send attempt:

- **Device result:** the plugin returns the re-encoded bytes.
- **Homeserver result:** the composer immediately reads the generated thumbnail with `GET /v1/accounts/{account_id}/media/uploads/{upload_id}/preview`, the same retrieval share recovery uses ([Durable thumbnail recovery](../bundled-link-previews.md#durable-thumbnail-recovery)), keeps the bytes, and forgets the handle, leaving that staged upload to expire.
  If the read fails (404, 413, 400 or 503), the card keeps its text and visibly loses its image.
  The page is never regenerated to recover an image.
- **Each send attempt** uploads the kept cards' bytes through the existing media upload, in parallel, and uses the new ids in that one request.
  The bytes travel in the send options, not the ids, so the timeline's Retry on a failed echo uploads them again, the way a failed media send already re-uploads its retained `File`.
  If one upload fails, that card is sent without an image.
  If the parent send fails, its staged uploads are left to expire.

Because Retry rebuilds the uploads, a handle that was consumed or has expired is never sent.
Whether to retry a send whose outcome is unknown stays the user's choice, as it is for every send today.

### 8. Editing a message with previews

_Added 2026-11-12; revised 2026-11-13 and 2026-11-16 after review._

> **Amended by [ADR 0138](0138-matrix-link-previews.md) § 1.** A Matrix link is not an eligible link here either: the rules below are applied as if the body's Matrix links were not in it.
> A current entry whose matched link is a Matrix link is left out, as an entry that fails the checks below is.
> Until this section, saving any edit erased the message's cards.
> The server builds the replacement's `m.new_content` from the new text alone, and the store shows an edited message from its latest `m.new_content` (`TIMELINE_SELECT` in `axon-store`), so the cards disappeared for Axon readers, and for every client that applies edits.
> There was also no way to remove one card and keep the rest.
> MSC4095 says nothing about edits, `m.new_content`, or reusing a preview's image in another event, so the rules below are Axon's.

**Where an edit's previews go.**
In `m.new_content`, which is what the store and edit-aware clients show.
Whenever `m.new_content` carries the field, the top-level fallback carries `m.url_previews: []` and the `com.beeper.linkpreviews: []` alias, so a client that shows the `* ` fallback does not build a preview the sender never chose.
The 40 KiB content check covers the whole replacement event, which carries the body twice.

**The message's current previews.**
Carry-forward and `keep` entries (below) start from the message as it stands: the store's copy with its latest edit applied.
If the store does not have the message yet, the server uses the original event, which it already fetches to check that the account wrote it.
Either copy can be out of date, and carry-forward then brings back cards a later edit removed, with no signal:

- A store that has the message but not its latest edit gives that edit's previous previews.
  Every Axon client reads the same store, so this lasts only for the sync delay after an edit, from any client, and the next edit corrects it.
- The original event can be more than one edit behind.
  Since an Axon client edits only messages it has shown from the store, this case is rare, but nothing bounds how far behind it is.
  Reading the homeserver's latest edit instead is [#1107](https://github.com/matrix-axon/matrix-axon/issues/1107), for the server PR.

The field is read as the timeline reads it:

- `m.url_previews`, when present, is authoritative, even when it is empty or malformed; a value that is not a list counts as `[]`.
- Otherwise `com.beeper.linkpreviews`, converted to the standard spelling (`matched_url` to `matrix:matched_url`, `beeper:image:encryption` to `matrix:image:encrypted`).
- Neither present: the message has no preview field.

A current entry is used only if it passes the checks a new entry does: a matched link within the send limits, title, description and site name within theirs, an image that is a well-formed `mxc://` URI or an encrypted-file object of the shape the server writes, and only the keys the server itself writes.
An entry that fails is left out, as if the message did not have it.
So are the entries past the eighth, the most a send may carry, in the order the message lists them; a message with more came from another client.
The message still has a preview field when every entry is left out, so carry-forward and `keep` then send `[]`, never no field, and the message keeps its "no previews" marker.
Whether its media still exists is not checked: a card whose image is gone renders without it, as it does today.
Both spellings are written back, as on a send.

**The edit request.**
`PUT /v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}` gains `url_previews`, with the meanings it has on a send and one more entry form:

- **Omitted or null: carry forward.**
  If the message has no preview field, neither does the replacement.
  Otherwise the replacement keeps, in order, the current entries whose matched link is still a complete bare link in the new body, copied with their images.
  If none remain, it sends `[]`, so a message that opted out stays opted out.
  If the new formatted body contains a spoiler, it sends `[]` instead of any carried entries.
  Carried entries go through the size check too, degrading as the composer does with the message's cards: whole entries, last first, then `[]`, then no field.
  So an omitted field never makes an edit too large to send.
  This is what the TUI, and any client that does not know about the field, gets.
- **`[]`:** no previews.
- **A list:** the whole set, at most eight entries as on a send.
  Each entry is either a new preview, in the send shape, with an optional `image_upload_id` uploaded for this attempt, or `{"matched_url": …, "keep": true}`.
  A kept entry copies the message's current entry for that link, image included, without uploading anything.
  As on a send, every entry's link must be a complete bare link in the new body.
  A kept link whose current entry fails the checks above is left out, as carry-forward leaves it out, and a list left with no entries is sent as `[]`.
  A kept link with no current entry at all, because another device's edit removed it, is `409 previews_changed`, and nothing is sent.

Copying an image reference into the replacement discloses nothing new: the room, the sender and the media are the same as in the event being replaced.
A kept plaintext thumbnail in a room that has turned on encryption since stays plaintext, since it was readable already.
A removed card's thumbnail is not deleted from the homeserver.
It goes on being referenced by the event history, as an image removed by an edit is, until the message is redacted.

**Telling the client.**
A server with this section answers `GET /v1/capabilities` with `{"edit_url_previews": true}`.
An older server has no such route, and its `404` means no.
The web client asks when it starts, and shows edit-mode cards only when the answer is yes.
Otherwise edit mode shows none and the edit sends no `url_previews`, as before this section, and when the message has cards it says that saving the edit may remove them.
A `404` is kept for the session.
Any other failure, such as a network error, a timeout or a 5xx, is not kept: edit mode opened before an answer, or after a failure, counts as no, and opening edit mode asks again.
So an older server never receives an edit from a composer that promised to keep the cards, and a server with this section that answered late still carries the cards forward, because the edit omitted the field.

**The edit composer.**

- Opening edit mode shows the message's current cards, each with its X: the entries the server would use, read and checked as above, so a card the server would leave out is never shown and then lost on save.
  They appear under any setting, because removing a card fetches nothing.
- Links that the edit adds follow section 5 under the setting, as in a new message, with lookups and new cards.
  New cards can be added only while the edit has fewer than three cards in total, counting the message's.
  A message that already has three or more, sent by another client for example, shows them all, up to the eight above, and gets no new ones; none are dropped for the three-card count.
  Links already in the message are not added, so opening edit mode never fetches anything.
- Deleting a link from the text hides its card, whether it is new or was already on the message.
  Typing or pasting it back in the same edit brings back the message's card without a lookup, unless the user discarded it with its X.
  A card discarded with its X is remembered for the rest of the edit, as a discard is in a new message (section 5).
- Editing a media caption shows its current cards for removal, and adds no new ones, as a send with attachments adds none.
- A message containing a spoiler shows no cards.

**What an edit sends.**
A message card counts as _removed_ when it was on the message as edit mode opened and is not sent with the edit: the user discarded it with its X, its link is no longer in the text, or the size check dropped it.
The first rule that matches decides the field:

1. **The new text contains a spoiler:** `[]` if the message has a preview field now, otherwise omit the field.
   Omitting matches section 6's rule 1 for a send: a message that never had previews gets none authored for a spoiler, and recipients' clients decide as they do today.
   Sending `[]` for a message that has a field is what the server's carry-forward would do anyway; the composer sends it explicitly so the spoiler does not depend on carry-forward, and the message keeps its "no previews" marker.
2. **Every card the message opened with is kept, none is new, and they all fit:** omit the field, and the server carries them forward.
   The result is the same when nothing changed elsewhere, and when another device changed the previews meanwhile, the server carries forward what the message has now instead of answering `409 previews_changed`, so a plain text edit never meets that conflict.
   When the kept cards do not all fit, rule 3 decides, so the size check and the marker question below still apply.
3. **At least one card kept and ready**, kept from the message or new, after the size check: send those cards, in text order, the kept ones as `keep` entries.
4. **A message card was removed, or, with previews on, the edit added an eligible link:** send `[]`.
   An added link counts whether or not its card survived: a link pasted into a message that had no preview field, and then discarded, gives `[]`, as it would in a new message.
5. **Otherwise:** omit the field, and the server carries the message's previews forward.

Rule 5 covers only edits that leave the message's cards and links alone: a message sent with previews off, or before previews existed, does not gain a `[]` from an edit to unrelated text.

The size check is section 6's, applied to the replacement's shape.
It degrades in this order: new cards' images, last first; then new cards, last first; then message cards, last first.
A message card's image is not dropped on its own, because a kept entry is copied whole.
A card dropped for size counts as removed, so rule 4 sends `[]` rather than leaving the server to carry the dropped cards forward.
If even `[]` does not fit, the edit can only omit the field.
When the message has a preview field now, or a discarded link is in the body, the composer first asks the question section 6 asks, since the message would lose its marker.
Omitting the field is then safe to send, because the server's carry-forward degrades to fit, ending with no field.
This holds as an invariant, and the server PR tests it: any carried list is at least as large as `[]`, so when `[]` does not fit, no carried entry fits either, and a card the user discarded is never sent again.

A failed edit has no echo: the composer reopens edit mode with the text, as it does today, and now with its cards too.
New cards' thumbnails are still bytes and are uploaded again on the next save.
After a preview rejection (section 6's table), edit mode reopens without the new cards, says that the server refused them, and keeps the message's cards.
After `409 previews_changed`, the composer reloads the message and reopens edit mode with the user's text, new cards and discards.
The message's cards are now those it currently has, and the composer says that its previews changed on another device.
Nothing is retried automatically.
An edit that carries previews uses the same 70-second client deadline as a send that does.

## Consequences

- Every platform shares one composer flow, and the shell's five platforms share one fetcher.
  Only the browser lacks a device source, and it can still use the homeserver per link, or for every link if the user chooses.
- Typing a link in the shell contacts that site from the user's device, as in Signal and WhatsApp.
  The setting can turn it off, and nothing is fetched until the user writes a link.
- Recipients see what the sender's device saw.
  Bundled metadata is the sender's claim, which is why the card leads with the link's real host name.
- The shell gains five crates, settled in the plugin PR.
  No RustSec advisory names any of them, so `deny.toml`, which holds only advisory exceptions, needs no entry, and CI's advisories job checks the shell's lockfile on every pull request.
  All five are MIT or MIT/Apache-2.0, inside `build/about-desktop.toml`'s accepted list, and are recorded in `THIRDPARTY.md`:
  - `markup5ever_rcdom` 0.39, and the `xml5ever` 0.39 it depends on; `html5ever` 0.39 was already present.
    Not `webpage` (section 3).
  - `gif` 0.14 with `color_quant`, and `image-webp` 0.2, for the `image` crate's GIF and WebP codecs.
    Its JPEG codec, `zune-jpeg`, was already present.
  - No resolver crate.
    The origin must be asked for A records only, and `ipv4only.arpa` for AAAA only, on all five platforms, which `ToSocketAddrs` cannot promise and `getaddrinfo` with `AF_INET` only hints at.
    So each platform is asked for a record type, not for addresses with a family hint:
    - macOS and iOS: `DNSServiceGetAddrInfo` with `kDNSServiceProtocol_IPv4` or `_IPv6`, as the Swift reader calls it.
    - Android 10 and later: `android_res_nquery` with `ns_t_a` or `ns_t_aaaa`.
      Android 7 to 9 have no typed query in the NDK, so device previews there fail as unavailable.
    - Windows: `DnsQuery_W` with `DNS_TYPE_A` or `DNS_TYPE_AAAA`.
    - Linux: a single-question DNS client in the plugin, sending to the servers in `/etc/resolv.conf`.
      `hickory-resolver` was set aside: on Android and iOS it would bypass Private DNS, VPN resolvers and encrypted-DNS profiles, and it would have to find nameservers those platforms do not expose.
      The tests prove the rule for the resolver logic every backend shares, on every platform, and for the Linux client on the wire, against a DNS server on the loopback that records each question.
      What the Apple, Android and Windows calls send is checked by packet capture, with the steps in `clients/web/src-tauri/axon-link-preview/README.md`.
  - No TLS crate: `rustls` 0.23 with the ring provider, `tokio-rustls` and `webpki-roots` were already present, and rustls takes the server name separately from the socket.
- Two implementations of the fetch boundary exist, held together by a shared fixture.
- Once the server change (Delivery item 5) is deployed, an edit keeps a message's cards unless the editor removes them (section 8), in every client, because the server carries them forward.
  Until then, an edit from any client, the web client included, still erases them.
  The TUI cannot remove or add a card in an edit.
- The TUI remains a gap in `docs/client-parity.md`.
- Telegram-style controls (media size, card above the text) are not included.

## Delivery

1. This ADR.
2. **Shell:** the `axon-link-preview` plugin, its capability, the shared boundary fixture (also read by the Swift tests), and an optional `Platform.linkPreview(url, signal)` binding that the browser leaves undefined.
3. **Web:** the setting, the composer cards, and the send wiring.
   The send wiring includes the timeline store's per-attempt thumbnail uploads, carried as bytes in the send options, and the failed echo's record that its previews were rejected.
   It adds a fixture of link-identity cases (host case, default ports, empty paths, fragments, trailing slashes, percent-encoding), each with the expected `new URL(...).href`, checked by the web tests.
   This PR also updates `docs/bundled-link-previews.md` and `docs/client-parity.md`.
4. **Server:** a test in `axon-core` that reads the same link-identity fixture and checks it against the `url` crate, so a difference between the two parsers fails a test instead of a send.
   Internationalized host names cannot differ, because the static check in section 1 rejects them.
5. **Server:** the edit request's `url_previews`, carry-forward, `keep` entries, the replacement's placement of previews, and `GET /v1/capabilities` (section 8), with their tests, the OpenAPI schema, and `docs/bundled-link-previews.md`.
6. **Web:** the edit composer's cards and the edit send rules (section 8), stacked on 3.
   It shows edit-mode cards only when the server reports `edit_url_previews`, so it can ship before 5 is deployed.

The shell and web PRs are in the `clients/web` silo, the fixture test and the edit request are in the server silo, and each carries its own tests.
