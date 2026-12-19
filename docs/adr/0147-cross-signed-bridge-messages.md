# ADR 0147 — Accept messages encrypted by cross-signed bridge devices

**Status** — Design accepted.
Production activation requires the work listed below.

## Context

[ADR 0136](0136-exclude-insecure-devices-msc4153.md) enables two policies together when an account opts in to **Exclude insecure devices**.
The send policy shares keys only with cross-signed devices.
Bridge operators can meet this requirement by enabling the bridge's self-signing option where available.
Other encrypted bots also need their devices cross-signed.

The receive policy is `CrossSignedOrLegacy`.
An encrypted bridge shares its Megolm session under the bot's device, then sends room events under ghost accounts or real users through double puppeting.
In matrix-rust-sdk 0.20.0, `CrossSignedOrLegacy` and `CrossSigned` both return a trust refusal with `MismatchedSender` even if the bot's device is cross-signed.
The refusal carries the claimed sender and ciphertext, while the mismatch alone supplies no proof about the session creator.
Matrix permits a client to accept such a message when the session creator's device is cross-signed and requires a warning unless the client can verify that the bridge has permission to encrypt for that user. [Matrix Client-Server API](https://spec.matrix.org/latest/client-server-api/#end-to-end-encryption)

## Decision

ADR 0136 calls the opt-in trust policies Phase 1 and bridge support Phase 2.
This ADR records the design and proof of concept for Phase 2.

Keep the SDK's strict decryption in place and use the public crypto APIs for a separate Axon fallback.
The fallback runs only when strict decryption refuses a message as `MismatchedSender` and the receiving account has selected a bridge for that room.
Use the account's existing crypto store to load the exact inbound Megolm session for the room.
Require a directly received session and match its Curve25519 and Ed25519 keys to one of the configured bridge user's current cross-signed devices.
Reject missing device evidence, deleted devices, imported or forwarded sessions, and a verification violation on the bridge identity.
The event envelope's claimed keys and device ID do not establish ownership.

Only after those checks, decrypt the individual event with `InboundGroupSession::decrypt`.
The SDK's lower-level API still checks the plaintext room ID.
Keep the SDK's `MismatchedSender` metadata and continue to leave the claimed sender's device ID empty.
The displayed event needs the warning until there is verified permission for that sender.
[MSC4350](https://github.com/matrix-org/matrix-spec-proposals/pull/4350) proposes signed delegation for appservices.
It can be assessed separately when supported.

The SDK continues to apply `IdentityBasedStrategy` for sends and to own ordinary receive decisions, including the legacy-session exemption.
Axon holds a reference to the account's crypto store from the same SQLite setup passed to the SDK through `ClientBuilder::store_config`.
The installed account client keeps that reference alongside the SDK client, and room handles derived from it inherit the reference.
The supervised run keeps the paired handle for its lifetime.
When the client manager retires an installed client, it releases the slot's extra store reference.
Any SDK client returned for teardown still holds the same store through its own configuration until it is dropped.
The fallback uses the receiving account's room handle for both session and identity lookups.

### Account and room configuration

The [bridge selection API](../server-admin.md#selecting-a-bridge-for-an-encrypted-room) records a single expected bot for each receiving account and room.
The default is no selection.
Only an explicit authenticated request can select a bot, and only for a room listed for that account.
Room metadata cannot grant this permission.
The selection is local to Axon and survives a new session on the same account.
A selection makes no claim about the bot's membership, identity, devices, or authority to speak for a sender.
A room must be listed to make a selection.
Leaving the room or hiding it after a tombstone preserves the selection for retained history and otherwise authorized linked reads.
The selection cannot grant access to a room or override visibility rules.
Clearing it or purging the room stops new fallback admissions.
Production decryption still uses the SDK decision alone.

### Which messages qualify

The [test-only policy](../../crates/axon-sync/src/redecrypt/bridge/policy.rs) accepts original `m.room.message` events with valid text, notice, emote, image, audio, video or file content.
It accepts replies and thread references only when the authenticated body supplies the relationship.
An outer relationship must match the inner one.
Reject state events, redactions, verification requests (including those inside `m.room.message`), unknown message types and other relations.
A redacted target stays masked even if the key arrives later.

Defer edits and reactions.
Reject `m.replace`, stray `m.new_content`, `m.reaction` and `m.annotation` without displaying their fallback text or counting an annotation.
A claimed author match alone would let a bridge rewrite a native message, and reaction aggregates cannot warn about individual senders.
Any future bridge edit needs matching bridge provenance and author on both events, the usual edit validity checks, and a warning if either contribution requires one.
An edit accepted by the ordinary SDK must also preserve any warning on the original.
Unsigned bundles grant no authority.
The prototype drops bundled replacements and latest thread events from the display copy.

### SDK boundary

In SDK 0.20.0, [InboundGroupSession::decrypt](../../crates/third-party/matrix-sdk-crypto/src/olm/group_sessions/inbound.rs) authenticates the Megolm message, checks the plaintext room ID against the session and returns the ratchet index.
It takes the sender, event ID, timestamp, unsigned data and sticky markers from the envelope.
It can also fill a missing relationship from the envelope, so the fallback clears that input before decryption and compares the original separately.

The [machine](../../crates/third-party/matrix-sdk-crypto/src/machine/mod.rs) looks up sessions, updates sender evidence, checks sender trust after decryption, handles missing or withheld keys and can request keys.
It independently checks bundled encrypted events after a successful parent decryption and checks state keys when experimental encrypted state is enabled.
[Explicit decryption](../../crates/third-party/matrix-sdk/src/room/mod.rs) can initiate backup recovery and compute push actions.
[Live sync](../../crates/third-party/matrix-sdk-base/src/response_processors/e2ee/decrypt.rs) can process verification requests.
Keep fallback plaintext out of the SDK's cache, verification and push processors.
The fallback rechecks current device ownership and compares the SDK's refreshed metadata to the session it used.
That evidence is a local snapshot, with no atomic transaction spanning SDK SQLite and PostgreSQL.

### Durable replay protection

The [shared ledger](../../crates/axon-store/src/megolm_replay.rs) implements [Matrix replay tracking](https://spec.matrix.org/latest/client-server-api/#mmegolmv1aes-sha2) for every account, regardless of strict mode or bridge selection.
Ordinary SDK decryptions and the test-only fallback use the same namespace because a bot and a puppet can share a session.
Production bridge acceptance remains disabled.
Use the authenticated session ID and returned unsigned 32-bit message index within one receiving account.
Bind that pair to one event ID and enforce the reverse mapping too.
Compare the room, claimed sender, wire timestamp and authenticated Megolm message bytes on every repeat.
The `megolm_replay` table stores the account ID, index and domain-separated SHA-256 fingerprints of length-prefixed fields.
The table contains no message bodies, ciphertext or key material.
A fingerprint can still be correlated with a known input.

The first eligible commit wins.
A repeat with the same binding can be read again, including when a linked read precedes history ingestion.
A different event ID at the same index or a changed binding fails closed.
Pagination can deliver lower unseen indexes.
Mutable unsigned bundles do not change the binding.
The ledger cannot tell which envelope was genuine if a different envelope arrived first.

PostgreSQL uniqueness serializes competing claims across connections.
After a conflict, compare both bindings in a fresh statement so a concurrent commit is visible.
Check the active account, receiving user and current device on both statements.
Only a new binding or an exact repeat authorizes release.
Protection begins when a message passes this check.
Previously decrypted events can lack ciphertext, so we do not guess their indexes or rebuild evidence from stored plaintext.
Reading a historical plaintext projection does not run a new decryption.

#### Ordinary SDK receive path

The [vendored SDK patches](../../crates/third-party/README.md#authenticated-megolm-replay-guard) retain the index returned by authenticated decryption and supply the same Megolm message to an [account guard](../../crates/axon-sync/src/megolm_replay.rs).
Use the parsed message's binary encoding, independent of JSON or base64 spelling.
Validate the session and inner room and apply the SDK's existing trust policy first.
The guard runs before SDK verification processing, push decisions, cache insertion and live dispatch.
Check the parent before encrypted edits and thread summaries and apply the same guard separately to each encrypted child.
This also covers explicit reads, history, key recovery and SDK cache retries.
The [live handler](0015-event-store-schema.md) cannot reconstruct this evidence, and checking after dispatch would miss SDK consumers.

Compute the incoming fingerprints before acquiring a connection.
Serialize reservations and pending inserts with a transaction-scoped advisory lock on the account and event ID.
Take the room redaction lock first when writing a pending event or admitting a bridge message.
Under the event lock, read the other side in a fresh snapshot.
If a pending envelope exists, decode its Megolm message and compare the session and binding before reserving.
If a reservation exists, reject an incompatible pending insert.
This preserves the original envelope for late-key recovery without letting an unauthenticated packet create a reservation.
A hash collision on the lock can serialize unrelated events, but the checks still use the full identifiers and fingerprints.

The guard may run under SDK locks, so never call back into the SDK or acquire a room lock.
Allow two seconds total on the ordinary write pool, with one retry after 25 ms on a database error other than a value rejection.
A refusal, timeout or database failure withholds plaintext.
A definitive replay conflict is a decryption failure (`other` in Axon).
For explicit decryption, track transient failures of the parent check within the decrypt future.
The history, gap and verification pagers back off and retry the same page without advancing the cursor.
An encrypted child's refusal does not veto an accepted parent inside the SDK.
A linked read checks the original and any separately decrypted replacement in independent scopes.
A temporary failure of either explicit check returns HTTP 503 so the client can retry the card.
Live sync rechecks a newly stored undecryptable event once, and a failed reservation leaves it eligible for the startup sweep.
Diagnostics carry account, room, event and reason without packet data.
A short `FOR SHARE` lock protects the recipient during reservation.
Holding it through timeline insertion can deadlock writers in different rooms when event-count triggers update the same account.

Commit the reservation before returning plaintext to any consumer, including a linked read that never writes a timeline row.
A crash or later write failure can leave a reservation alone.
An exact redelivery can finish the write.
Commit the event, crypto provenance, summary and search obligation together before emitting a live frame.
If a successful redelivery encounters a pending event, re-decrypt its stored ciphertext and check that the row still matches before updating it.
Only the winning recovery publishes the change.
Match recovery, reason updates and startup markers to the original database row ID so a purge and reinsertion cannot inherit an earlier attempt.
A recovery that updated no row counts as neither a success nor a reason to skip a future attempt.

#### Test-only bridge admission

The [pending recovery path](../../crates/axon-sync/src/redecrypt.rs) keeps the paired account client through session drains, startup and manual sweeps, backup recovery and trust retries.
Only an `axon-sync` unit-test build calls [bridge admission](../../crates/axon-sync/src/redecrypt/bridge.rs).
The worker decrypts the stored envelope with the SDK on every attempt.
Only a fresh `MismatchedSender` refusal on a paired room can trigger a selection lookup.
Production builds cannot invoke the fallback, even with all Cargo features enabled.

[Live and history ingestion](../../crates/axon-sync/src/engine.rs) share a weak reference to the account client and its crypto store.
The SDK owns the handler context, so a strong client reference there would prevent retirement.
Check the receiving account and the SDK installation's dedicated state store before resolving the room on the paired client.
The same check applies when a key arrives during a history page.

Live sync stores the encrypted row and retries it locally before announcing the event.
On recovery, the original encrypted frame precedes the refetch signal.
The SDK cache retains its refusal.
History uses the SDK refusal from the page without a second decrypt attempt for each missing key.
The ordinary, gap and verification pagers share this write path.
A transient admission failure keeps the page cursor in place.
Only the bridge ingestion fixture opts into matching pending rows across changes in unsigned data or sticky markers.
Production and ordinary SDK tests require an exact match on the stored JSON for an encrypted repeat.
Check both envelopes for redaction markers and require all remaining fields to match.
Keep the original stored ciphertext and check the row ID again at admission.
New history stays silent on the live bus.
Recovering a previously stored row publishes one refetch signal.

The [linked-event reader](../../crates/axon-sync/src/linked_event.rs) resolves the room through the cached account client and holds its request lease through decryption.
Only the linked-read fixture enables fallback on the requested original.
A definitive refusal or replay conflict leaves the card undecryptable.
An evidence or admission failure returns the same retryable error as an unavailable replay check.
A bundled replacement never enters bridge admission.
For a fallback original, only an independently decrypted, SDK-accepted edit can replace the body.
A plaintext replacement in the unsigned bundle cannot supply that edit.

Both stored and remote cards expose `sender_mismatch` separately from `sender_trust`.
A mismatch on either the original or the applied edit sets the warning, while the displayed edit keeps its own verdict.
Stored cards read the content and both verdicts in one PostgreSQL snapshot so a concurrent redaction cannot separate an edit from its warning.
This additive field also covers ordinary SDK decryptions.
Web cards display the warning alongside any notice for the displayed edit's own verdict.

The [bridge transaction](../../crates/axon-store/src/megolm_replay/bridge.rs) takes the existing room redaction lock and rechecks the active account, device, strict setting, purge status and bridge selection.
Purge intent creation takes that same lock before reading the watermark, since a check for absence cannot lock a missing intent.
Linked reads take `FOR KEY SHARE` on the summary to allow activity updates and `FOR SHARE` on the selection to fence revocation.
A pending recovery takes `FOR NO KEY UPDATE` on the summary up front because it can also update that row.
A remote linked read commits only replay evidence before returning a card.
A pending event gains content, crypto provenance with the mandatory `mismatched_sender` verdict, room summary updates and search work in one transaction with its replay claim.
Check the pending database row ID as well as the envelope so an attempt started before a purge cannot recover a reinserted event.
A separate redaction blocks admission but leaves the original row eligible to record the SDK refusal and startup marker.
Only a committed transition wakes the indexer and lets the existing worker publish `timeline.event_decrypted`.
A replay conflict records `other` and stays outside trust retries because a change in trust cannot resolve a conflicting replay binding.
A failure reading the crypto store or committing admission leaves the event pending without recording a completed attempt.
A room purge, redaction, new device or selection change cannot reset replay history.
Only account removal deletes it, in bounded batches.

#### Test-only bridge retries

The [strict-mode worker](../../crates/axon-sync/src/redecrypt/trust/bridge.rs) uses the SDK device and identity streams that feed ordinary sender retries.
The claimed sender may be a ghost, so the worker also matches each changed user against the receiving account's selected bots.
It groups changes over one second and schedules up to 128 rooms per database statement.
On subscription it checks for pending mismatches outside any unfinished scan to catch changes missed while offline.
It reads the SDK streams during that check so a locked selection cannot stall the subscriber.
Production builds leave this worker disabled.

Every installation applies the [bridge retry migration](../../crates/axon-store/migrations/20261218214109_bridge_retry.sql).
It adds five `retry_*` columns to `room_bridges` and installs the `room_bridges_reset_retry` trigger, which resets the checkpoint when the selected bot changes.
The migration builds the partial index `events_bridge_retry_idx` on pending sender mismatches, and PostgreSQL maintains it on writes that affect those rows.
Once this migration lands on `main`, any schema change requires a new migration, even before the worker is enabled.

Each [checkpoint](../../crates/axon-store/src/bridge_retry.rs) belongs to a single account and room in `room_bridges`.
Selecting or replacing a bot starts a pass in the same transaction.
Repeating the same selection preserves progress.
Clearing the selection or purging the room removes the checkpoint.
A fresh identifier on selection and after each page prevents a stale worker from advancing a replacement, even if the same bot was selected again.

The worker checks for work every five seconds when idle.
It rotates between rooms after each page and skips locked selections.
A pass reads up to 128 pending `sender_not_trusted` events with detail `mismatched_sender` at a time in `events.id` order.
The first page sets an upper bound so new arrivals cannot extend the pass indefinitely.
A missing room handle, SDK error or failed write leaves a gap.
Five seconds after the pass ends, the worker can start again at the earliest gap.
A persistent gap causes repeated scans of all later pending mismatches in the room, including those the SDK already refused.
A trust change during a pass schedules a repeat from the beginning, including when the change races the final checkpoint.

The bulk worker holds no database lock across SDK calls.
Every row goes through normal pending recovery, including a fresh strict SDK decision and the transaction's selection check.
Only the worker that commits a recovery publishes `timeline.event_decrypted`.

#### Cost and retention

A local PostgreSQL 18.7 sample with 100 messages per session used 392,740,864 bytes for one million bindings including indexes.
Budget roughly 375 MiB per million distinct messages per account, plus operational headroom for WAL, bloat and backups.
Do not prune based on missing local sessions, since they can return through key recovery.

A single-client synthetic PostgreSQL test measured median write times of 4.57 ms with separate provenance writes and 3.46 ms with an early reservation and consolidated event transaction.
A single combined transaction measured 2.17 ms but would authorize too late for SDK consumers.
Under concurrent summary updates, changing the linked summary lock reduced median linked transaction time from 17.96 to 15.10 ms.
Room serialization still limits throughput.
These local SQL comparisons used simplified inserts and predate the event advisory lock and pending-envelope lookup.
A separate PostgreSQL 18.7 run compared the reservation transaction alone, with one local client and 2,400 successful first claims per variant.
Adding the advisory lock and an indexed lookup that found no pending event raised the median from 1.39 to 1.52 ms and the 95th percentile from 1.64 to 1.93 ms.
This excludes decoding an existing envelope, lock contention and SDK processing.
End-to-end latency with those checks remains to be measured.

## Proof of concept

The [test-only prototype](../../crates/axon-sync/src/redecrypt/bridge_spike.rs) uses the permanent account client constructor and resolves the room and crypto store from one handle.
It opens a store created through the SDK's SQLite builder and seeds a Megolm session representing one received directly from a bridge.
The SDK sees the key through the shared store.
A second account's store has no access to the session, and reopening the first account's encrypted store preserves the session and its eligibility.
It uses real SDK device signatures and strict room decryption.
The selected bridge's unsigned device cannot recover the event.
After cross-signing, the standard path still reports a trust refusal.
The fallback recovers the same message with Axon's `mismatched_sender` verdict.
Selecting another bridge, substituting an imported or forwarded session, or deleting the originating device leaves the refusal in place.
A bridge identity rotation blocks recovery even when the device is cross-signed by the replacement identity.
Withdrawing prior verification restores eligibility.
The test exercises Axon's event representation and warning metadata without enabling production message acceptance.

```sh
cargo test --locked -p axon-sync --lib -- bridge_spike sdk_replay
```

The PostgreSQL bridge fixture exercises the session drain before and after a key arrives, refreshes bridge selection and device evidence, and verifies that a blocked admission leaves the row eligible for the next startup sweep.
It races two workers on one pending row and verifies that only the winner publishes a recovery.
It also purges and reinserts the same ciphertext and checks that the stale attempt cannot reserve the index or update the replacement.

The retry fixture waits for an unsigned bridge to finish its first pass before cross-signing the device.
It verifies recovery of a ghost sender's message from the SDK trust update, then recovers a second message by changing the room selection alone.
A row lock forces the first write of that second message to time out.
The worker retains its checkpoint without committing replay evidence or search work, then recovers the message after the lock clears.
Both messages already have startup markers and each produces one live refetch signal.
The store tests cover restart between pages, skipped rows, locked selections, concurrent changes and account isolation.

The loopback SDK test exercises Sliding Sync, encrypted bundles and late-key cache recovery.
The bridge ingestion test blocks the selection lock during a history page, changes the unsigned age on retry and checks that a conflicting event ID cannot reuse the live message's index.
It also feeds a buffered key arrival to the page writer after an initial missing-key refusal.
The linked-read fixture serves the encrypted event over loopback, blocks admission and retries, then compares the normal reader with the test-only fallback.
It exercises an edit encrypted by the claimed sender's own cross-signed device, replay under a different event ID, selection withdrawal and subsequent history ingestion.
Set `DATABASE_URL` to a disposable PostgreSQL database for the remaining tests.
They exercise the permanent client, live frame and history writes, linked reads, failed writes, concurrent recovery, both orders of SDK and fallback acceptance, and overlapping claims, summary updates, revocation and purge.

```sh
cargo test --locked -p axon-sync --lib -- --include-ignored bridge_spike sdk_replay redecrypt::trust
cargo test --locked -p axon-store --lib -- --include-ignored megolm_replay bridge_retry
```

## Alternatives

A local crypto patch can make the decision at the SDK's existing trust check, where it would automatically reach SDK sync and explicit decryption.
An out-of-tree prototype explored this approach and preserved `MismatchedSender` in its SDK tests.
Axon already vendors `matrix-sdk-crypto` for room-key withholding.
A production bridge patch would add a policy API and more trust logic to maintain on each SDK upgrade.
Upstream support could eventually replace the fallback, with delivery dependent on SDK review and release timing.

A filter applied after account-wide `Untrusted` decryption would hand plaintext to the SDK's processors and caches before Axon decides which events to persist or serve.
It would also require Axon to reproduce the SDK's ordinary receive policy and legacy exemption.
A scoped fallback keeps those decisions in the SDK and handles just the refused bridge message.

## Before enabling Phase 2

Production integration and activation requirements are tracked in [issue #1420](https://github.com/matrix-axon/matrix-axon/issues/1420).

- Exercise key arrival, trust changes, and configuration changes through the production receive paths.
- Use one fallback policy across Axon's live ingestion, history, linked-event reads, and re-decryption.
  Preserve the warning alongside accepted content wherever it is persisted or published.
  Check each encrypted bundled event independently, including edits that replace what the timeline displays.
  Carry the mismatch warning separately from `sender_trust` so a valid edit can retain its own trust verdict without clearing a warning on the original.
- [Measure end-to-end sync and linked-read latency](https://github.com/matrix-axon/matrix-axon/issues/1496) with production-sized histories and concurrent bridge traffic.
  Track replay table and index growth against the account-lifetime budget.
  Preserve both uniqueness checks and test key recovery and room purge before considering any compaction.
- Make the sender-mismatch warning visible in the web and TUI before enabling acceptance.
  The web timeline, reply quotes, pinned messages, and search results display the event's mismatch verdict, and Matrix-link cards honor the independent `sender_mismatch` flag.
  On the web, either warning text or an opt-in warning icon opens encryption details, where the user can also change the warning style.
  The dialog labels the current room bridge selection separately from the event's encrypting account, which the API does not expose ([issue #1565](https://github.com/matrix-axon/matrix-axon/issues/1565)).
  The room list preview response carries the message body and sender without a trust verdict.
  Review remaining message previews and media viewers before activation.
- Bound repeated work on persistent gaps before enabling bridge retries.
  Use capped backoff per selection or pause retries until trust or the selection changes.
  Test that a persistent gap stops triggering scans every five seconds and that a trust or selection change still prompts a retry.
- Enable bridge retries alongside production admission and verify live delivery after a bot becomes cross-signed or the room selection changes.
- Exercise sending and receiving with a cross-signed bridge and an unsigned control on a disposable bridge deployment.
  Deployment self-signing is an operator action.
