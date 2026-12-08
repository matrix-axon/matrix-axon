# ADR 0147 — Accept messages encrypted by cross-signed bridge devices

**Status:** Proposed.
Design and spike for [issue #1066](https://github.com/matrix-axon/matrix-axon/issues/1066).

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
Axon will hold a reference to the account's crypto store through the public `ClientBuilder::store_config` API.
The same store serves the existing client and the fallback.
Production integration will need to preserve the current encrypted SQLite stores, pool settings, and account lifecycle.

## Spike result

The [test-only prototype](../../crates/axon-sync/src/redecrypt/bridge_spike.rs) passes the client's public APIs a shared in-memory crypto store and seeds a Megolm session representing one received directly from a bridge.
It uses real SDK device signatures and strict room decryption.
The selected bridge's unsigned device cannot recover the event.
After cross-signing, the standard path still reports a trust refusal.
The fallback recovers the same message with Axon's `mismatched_sender` verdict.
Selecting another bridge, substituting an imported session, or deleting the originating device leaves the refusal in place.
The test exercises Axon's event representation and warning metadata without enabling production message acceptance.

```sh
cargo test --locked -p axon-sync --lib bridge_spike
```

## Alternatives

A local crypto patch can make the decision at the SDK's existing trust check, where it would automatically reach SDK sync and explicit decryption.
The first spike showed that this works while preserving `MismatchedSender`.
Axon already vendors `matrix-sdk-crypto` for room-key withholding.
A production bridge patch would add a policy API and more trust logic to maintain on each SDK upgrade.
Upstream support could eventually replace the fallback, with delivery dependent on SDK review and release timing.

A filter applied after account-wide `Untrusted` decryption would hand plaintext to the SDK's processors and caches before Axon decides which events to persist or serve.
It would also require Axon to reproduce the SDK's ordinary receive policy and legacy exemption.
A scoped fallback keeps those decisions in the SDK and handles just the refused bridge message.

## Before enabling Phase 2

- Define account and room configuration for the expected bridge.
  Exercise key arrival before and after cross-signing, identity rotation, revocation, and restarts against the real persistent crypto store.
- Use one fallback policy across Axon's live ingestion, history, linked-event reads, and re-decryption.
  Preserve the warning alongside accepted content wherever it is persisted or published.
  Check each encrypted bundled event independently, including edits that replace what the timeline displays.
- Make the sender-mismatch warning visible in the web and TUI before enabling acceptance.
  Web Matrix-link cards already display the verdict.
  Verify the timelines and other message displays in client changes.
- Handle stored trust refusals when the bot becomes cross-signed or the room's bridge policy changes.
  The current sender-scoped retry selects by the event's claimed sender, which is often a ghost account.
  Verify bounded retries and live delivery on recovery.
- Exercise sending and receiving with a cross-signed bridge and an unsigned control on a disposable bridge deployment.
  Deployment self-signing is an operator action.
