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

The [test-only policy](../../crates/axon-sync/src/redecrypt/bridge_spike/policy.rs) accepts original `m.room.message` events with valid text, notice, emote, image, audio, video or file content.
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

The [admission transaction](../../crates/axon-store/src/megolm_replay.rs) implements [Matrix replay tracking](https://spec.matrix.org/latest/client-server-api/#mmegolmv1aes-sha2) for the test-only fallback.
Use the authenticated session ID and returned unsigned 32-bit message index within one receiving account.
Bind that pair to one event ID and enforce the reverse mapping too.
Compare the room, claimed sender, wire timestamp and authenticated Megolm message bytes on every repeat.
The `megolm_replay` table stores the account ID, index and domain-separated SHA-256 fingerprints of length-prefixed fields.
The migration ships with the prototype so the tests exercise the deployed schema and account teardown.
Production leaves the table empty until shared replay protection is ready.
The table contains no message bodies, ciphertext or key material.
A fingerprint can still be correlated with a known input.

The first eligible commit wins.
A repeat with the same binding can be read again, including when a linked read precedes history ingestion.
A different event ID at the same index or a changed binding fails closed.
Pagination can deliver lower unseen indexes.
Mutable unsigned bundles do not change the binding.
The ledger cannot tell which envelope was genuine if a different envelope arrived first.

Take the existing room redaction lock and recheck the active account, device, strict setting, purge status and bridge selection.
PostgreSQL uniqueness serializes competing claims across connections.
After a conflict, compare both bindings in a fresh statement so a concurrent commit is visible.
A remote linked read commits only replay evidence before returning a card.
A pending event gains content, crypto provenance with the mandatory `mismatched_sender` verdict, room summary updates and search work in one transaction with its replay claim.
Only a committed transition can publish a recovery.
A failed write leaves the event pending.
A room purge, redaction, new device or selection change cannot reset replay history.
Only account removal deletes it, in bounded batches.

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
cargo test --locked -p axon-sync --lib bridge_spike
```

Set `DATABASE_URL` to a disposable PostgreSQL database for the next two tests.
The first runs the encrypted SQLite fixture through the admission transaction.
The second races independent PostgreSQL connections on the same Megolm index.

```sh
cargo test --locked -p axon-sync --lib bridge_spike -- --include-ignored
cargo test --locked -p axon-store --lib megolm_replay -- --ignored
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
- Cover ordinary SDK successes and fallback successes with the same replay history before activation.
  The bridge bot and a puppet can share a session.
  Today the SDK discards the index and [the live handler lacks ciphertext](0015-event-store-schema.md), so a fallback-only ledger misses reuse across the two paths.
  Obtain authenticated index and message evidence for successful SDK decryptions, measure the cost and test both delivery orders.
  Historical successes without ciphertext cannot be reconstructed from current metadata.
- Measure lock waits and delivery latency when bridge traffic competes with ordinary decryption and summary writes in a busy room.
  Separate time waiting for the room redaction lock from time waiting for `FOR NO KEY UPDATE` on `room_summaries`, which even linked reads acquire.
  If a lighter lock is needed, test concurrent summary updates, bridge revocation and room purge for deadlocks and stale admissions.
- Measure growth of `megolm_replay` and its indexes at the combined SDK and fallback message rate.
  Budget for account-lifetime retention or validate a compaction policy that preserves both the session-index and event ID checks.
  A session missing from the local SDK store can return through key recovery.
  Test replay after key recovery and room purge before allowing any pruning.
  Use a new migration for any schema change.
- Make the sender-mismatch warning visible in the web and TUI before enabling acceptance.
  Web Matrix-link cards already display the verdict.
  Verify the timelines and other message displays in client changes.
- Handle stored trust refusals when the bot becomes cross-signed or the room's bridge policy changes.
  The current sender-scoped retry selects by the event's claimed sender, which is often a ghost account.
  Verify bounded retries and live delivery on recovery.
- Exercise sending and receiving with a cross-signed bridge and an unsigned control on a disposable bridge deployment.
  Deployment self-signing is an operator action.
