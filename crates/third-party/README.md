# Temporary Matrix SDK patches

Axon vendors `matrix-sdk-base` 0.21.0 and `matrix-sdk` 0.21.0, both from upstream revision `4ce4c515b1787025136c77560eba33748c002984`.
The crates.io release archive SHA-256 is `7d313721ceed151768d6a787cdc5431509f0c76528c56ccb0c264ea26f7080bb` for `matrix-sdk-base` and `48b2589a660de0aa75c36938000b19f598491ffe29ed42c7de90855f06691c81` for `matrix-sdk`.
The SDK, SDK UI, base, and crypto dependencies are pinned to 0.21.0.
Cargo's root patch selects these sources for all consumers.
The vendored directories are server dependencies, excluded from workspace membership.

`member-count-provenance.patch` contains the member-count changes relative to that release.
Apply `encryption-state-monotonic.patch` afterward for the encryption-state correction below.
The base patches change `src/room/room_info.rs`, `src/store/migration_helpers.rs`, `src/response_processors/room/msc4186/mod.rs`, `src/client.rs`, and `src/store/mod.rs`.
The upstream license and copyright notices are preserved.
Registry bookkeeping, the nested Cargo lockfile, and the upstream wasm runner configuration are omitted.

The additive API exposes per-field server-summary availability and the local timestamp of an observed membership transition or initial room replacement.
An absent field retains a known value within the same membership epoch; changing membership or receiving an initial room replacement invalidates both fields.
Legacy caches have no availability evidence and deserialize as unknown, including through the older room-info migration helper.
The SDK's existing numeric getters retain their behavior for other consumers.
Axon publishes a count pair only when both fields are known and joined is positive.
A server-reported zero joined count actively clears the previous Axon pair, even if the invited count is absent.
A positive transition invalidates the previous Axon observation even if the new joined summary is incomplete.
Unknown cold caches do not erase existing timestamped Axon observations.
The SDK transition timestamp establishes that invalidation occurred; Axon's persistence ordering captures PostgreSQL time before reading the SDK snapshot, sharing the leave trigger's clock.

The regression tests in `crates/axon-sync/src/member_counts.rs` exercise the actual patched MSC4186 processor, missing fields, explicit zero, leave/rejoin, same-epoch deltas, initial replacements, serialization, legacy cache fallback, and persistent SQLite restart.
Run `cargo test -p axon-sync --lib member_counts` and the PostgreSQL-gated version documented in `docs/room-metadata.md`.
Upstream serialization and migration regressions can also run with `cargo test --manifest-path crates/third-party/matrix-sdk-base/Cargo.toml --lib room_info --no-default-features`; its generated nested lockfile is temporary and should not be committed.

Upstream issue [2010](https://github.com/matrix-org/matrix-rust-sdk/issues/2010) concerns the related count-validity contract, but is not a tracker for this exact patch.
No exact upstream issue was found when this patch was prepared.
Remove the vendored dependency and patch after a released SDK exposes equivalent provenance; verify omitted-field, legacy-cache, membership-transition, and initial-replacement behavior before upgrading.

## Also re-check when the SDK pin moves

Browser sign-in ([ADR 0117](../../docs/adr/0117-matrix-oauth-browser-sign-in.md)) still sends its own device authorization and token requests.
SDK 0.21.0 exposes `OAuth::login_with_device_code`, but `DeviceCodeLogin::finish` combines polling and session activation.
Axon needs to handle cancellation between polls, finish any in-flight request and require a refresh token before activating the session.
The two scope strings it sends are copied from the SDK's private `login_scopes` builder in `matrix-sdk`'s `authentication/oauth/mod.rs`, and no test can compare them with the original.
On every `matrix-sdk` upgrade, re-read those constants and update `SCOPE_CLIENT_API` and `SCOPE_DEVICE_PREFIX` in `crates/axon-sync/src/matrix_oauth_device_grant.rs` to match.

SDK 0.21.0 includes [the event-cache fix](https://github.com/matrix-org/matrix-rust-sdk/pull/7511) previously carried in `matrix-sdk-forget-room.patch`.
Run `cargo test -p axon-sync --test declined_invite_event_cache` to verify that sliding sync advances after a declined invite ([issue 1387](https://github.com/matrix-axon/matrix-axon/issues/1387)).
Axon lists pending invites by the stored `room_invites.invited_at`, independent of the SDK room list's recency ordering.

For buffered media, check the error mapping described in `crates/axon-sync/src/media.rs`.
Run `cargo test -p axon-sync --lib -- buffered_sdk media::tests` to check SDK download errors and Axon's classification.

## Preserve positive room encryption evidence

`encryption-state-monotonic.patch` prevents `RoomInfo::set_encryption_event(None)` from clearing an encryption event already observed by sync or an authenticated state request.
Room encryption cannot be disabled.
An older state lookup returning `M_NOT_FOUND` can otherwise finish after a positive sync update and permit plaintext media or event sends.
The preview send path fetches state directly before permitting plaintext, because the SDK's `latest_encryption_state()` reuses cached `NotEncrypted` values.
This was reproduced against Synapse with a newly created encrypted room: its state reported Megolm while the SDK uploaded a plaintext preview.
The regression `cargo test -p axon-sync --lib fresh_encryption_rechecks` covers stale plaintext caches, fresh absence, failed state requests, and an older negative response after positive evidence.
On an SDK upgrade, verify both fresh state lookups and monotonic encryption evidence before removing this correction.

## Dispatch boundary for asynchronous send

The vendored `matrix-sdk` manifest drops the `[[test]]` target because the upstream integration tests are omitted.
Its Apache-2.0 `LICENSE` is the one shipped with `matrix-sdk-base` from the same repository.
Apply `matrix-sdk-transmit-guard.patch` first and `room-key-withheld-sdk.patch` second.
Both change `src/room/futures.rs`, so regenerate each patch against the tree immediately before that patch.

ADR 0143 needs to commit a durable dispatch marker after the SDK has prepared a room event and before the final `PUT` can reach the transport ([issue 1260](https://github.com/matrix-axon/matrix-axon/issues/1260)).
SDK 0.21.0 runs preparation and dispatch in one `Room::send_raw` future and keeps the preparation helpers and Olm machine private.
Its `RequestObserver` reports upload and download progress.
The patch extends that internal observer to carry the guard and the initial reason through each request's retry loop.
Other options were rejected: reqwest has no request middleware, a local proxy cannot see request paths inside an HTTPS tunnel, and reimplementing preparation would need the private encryption steps.

The patch adds two public pieces, shaped so they can be offered upstream:

- `SendRawMessageLikeEvent::prepare()` runs the SDK's existing preparation (joined check, transaction ID, member sync, key query, room-key share, encryption) and returns a `PreparedRawMessageLikeEvent`.
  It reports `is_encrypted()` and `encryption_info()`, the decision that the event will be sent with, and is awaited to send.
  Awaiting `SendRawMessageLikeEvent` itself is now `prepare()` followed by that send, so every existing caller shares the path.
- `matrix_sdk::transmit_guard::TransmitGuard` is attached with `PreparedRawMessageLikeEvent::with_transmit_guard` or `SendRequest::with_transmit_guard`.
  `HttpClient` calls it after it has serialized the request and immediately before each hand-off to the transport.
  The guard sees the final method and path and a `TransmitReason`: `Initial`, `AuthResend` (after an `M_UNKNOWN_TOKEN` rejection with a newer token already available or a successful refresh), or `Retry` (a `RequestConfig` retry after a failure of unknown outcome).
  An error from the guard keeps that transmission off the transport and returns `HttpError::TransmitRefused { reason, source }`.
  The `reason` matters: a refused `AuthResend` replaces an explicit `M_UNKNOWN_TOKEN` rejection (the homeserver did not act on the rejected transmission), while a refused `Retry` follows a transmission of unknown outcome.
  `RequestConfig` retries run before the SDK handles `M_UNKNOWN_TOKEN`, so the rejection proves the request had no effect only if the guard allowed no `Retry` before it; ADR 0143's guard refuses every `Retry`.

The guard runs after `HttpClient` has acquired its concurrent-request permit, so a slow marker write holds one permit.
A process death after the marker commits and before the transport sees the request leaves the outcome unknown, as ADR 0143 already requires.
The delayed-event path (`into_delayed`) is unchanged and takes no guard.

`crates/axon-sync/src/dispatch_boundary_spike.rs` exercises the patch against a loopback homeserver with a prototype worker guard: ordering after encrypted preparation, a failed marker write, a preparation failure, a room that becomes encrypted after a plaintext upload, a stale cached `NotEncrypted` that only a fresh state lookup exposes, the rule that preparation reporting plaintext for a room known to be encrypted is a downgrade refused before the marker, a stored event whose response is lost, an ambiguous `502` with SDK retries on and off, `M_UNKNOWN_TOKEN` resend with and without a new refresh, a refused resend (settled as rejected, unlike a refused retry, but unknown if the guard had allowed a retry first), an explicit `M_FORBIDDEN`, a proxy's non-Matrix `4xx` or a `408` after the event was stored (settled as unknown), and a replayed dispatch.
Run `cargo test -p axon-sync --lib dispatch_boundary_spike`.

Owner: [@ajkessel](https://github.com/ajkessel), an `axon-sync` maintainer in the matrix-axon organization.
The owner re-applies and re-runs the spike tests on every `matrix-sdk` upgrade, decides when to propose the two APIs upstream (not yet proposed), and removes the patch once a released SDK offers an equivalent boundary.
`prepare()` reads the encryption state through `latest_encryption_state()`, which reuses a cached `NotEncrypted`, so the worker must also run the fresh lookup that the preview path uses (`fresh_room_encryption`) before preparing, and refuse any disagreement; the spike's `dispatch` shows the order.
On an upgrade, also check that preparation is still the only step before the event request, that the authentication resend is still the only automatic resend besides `RequestConfig` retries, and that the upstream unit and integration tests pass against the patched crate.

## Outbound room key withholding

Axon also vendors `matrix-sdk-crypto` 0.21.0 from the same revision.
The crates.io release archive SHA-256 is `a15e651f32c7b4d45350eae2a6cb8c0f60100c3712f48f7b68c1934c5081e433`.
Apply `room-key-withheld-crypto.patch` to that crate and `room-key-withheld-sdk.patch` to the SDK.
The hooks carry counts from the identity-based recipient selection for the outbound session that encrypted the event.
The counts come from the most recent sharing pass for that session, including when the SDK suppresses duplicate withheld notices.
Concurrent sends can share a session, so a send can observe counts refreshed by another sharing pass for that session.
A transaction replay may return an earlier event ID, so Axon compares the event's ciphertext with the send attempt before associating a new report.
No recipient IDs or key material reach the reporting API.

On SDK upgrades, apply all patches in the order documented here to the corresponding crates under `crates/` in an upstream SDK source checkout at the pinned revision.
The source checkout provides the upstream test fixtures omitted from the published crate.
From the upstream workspace root, run:

```sh
cargo test --locked -p matrix-sdk --features testing --lib --tests
cargo test --locked -p matrix-sdk-base --lib room_info --no-default-features
cargo test --locked -p matrix-sdk-crypto --lib test_capture_room_key_withheld_for_reused_session
```

The regression checks that counts survive reuse of a Megolm session after the withheld notices have been sent, and that a later sharing pass clears the report when no devices are excluded.
Remove these patches once the SDK exposes equivalent per-send information.

## Secret Storage publication

Apply `secret-storage-publication.patch` to the SDK after the earlier SDK patches.
[ADR 0152](../../docs/adr/0152-account-encryption-recovery.md) needs to bound the work before the default-key PUT independently from that request.
`CreateStore::prepare()` uploads the key description and encrypted secrets and retains the SDK's creation lock in `PreparedSecretStore`.
`PreparedSecretStore::publish()` sends the final PUT with an optional per-request configuration.
Awaiting `CreateStore` directly uses the same two steps with the SDK's default configuration.
On SDK upgrades, run `cargo test -p axon-sync --lib secret_storage_publication` and check that selecting the default key is still the final request.
Remove the patch when the SDK exposes an equivalent boundary.

## Reactions, poll votes and redactions in unread counts

Apply `matrix-sdk-unread-reactions.patch` to the SDK after the earlier SDK patches.
It changes only `src/event_cache/caches/read_receipts.rs`, which only the next patch also touches.

The stock 0.21.0 crate counts any event whose push actions notify.
A room rule such as "All messages" matches every event type, so removing a reaction raised the unread count with nothing new to read ([issue 1639](https://github.com/matrix-axon/matrix-axon/issues/1639)).
The patch leaves reactions, poll votes and redactions out of all three counts.
An encrypted reaction is recognized by its cleartext `m.annotation` relation, so it is left out even without its room key.
An encrypted poll vote has no such marker, so it still counts until it is decrypted.

No upstream issue was found.
On an upgrade, run `cargo test -p axon-sync --test unread_counts`, and in the patched upstream checkout `cargo test --locked -p matrix-sdk --features testing --lib read_receipts`.
Remove the patch once a released SDK passes both.

## Own profile changes are not read receipts

Apply `matrix-sdk-profile-change-receipt.patch` to the SDK after `matrix-sdk-unread-reactions.patch`, which changes the same file.

The stock 0.21.0 crate takes any event sent by the user as an implicit read receipt.
A new display name or avatar sends an `m.room.member` event to every joined room, so it marked them all as read ([issue 1313](https://github.com/matrix-axon/matrix-axon/issues/1313)).
Synapse keeps its notification counts through such an event.
The patch skips the user's own membership event when both its content and its `unsigned.prev_content` say `join`.
A join still reads the room up to that point, and so does an event without `prev_content`, which may be a join.

No upstream issue was found.
On an upgrade, run the two commands of the previous section, and remove the patch once a released SDK passes both.

## Paging the event cache back with the caller's own request

Apply `matrix-sdk-caller-sent-pagination.patch` to the SDK after the earlier SDK patches.
It changes `src/room/mod.rs`, `src/event_cache/caches/pagination.rs` and `src/event_cache/caches/room/pagination.rs`.

The stock 0.21.0 crate runs an event cache pagination in a background task of its own, with the client's default retries.
Dropping the caller's future does not stop that task, so it can go on sending requests for 15 minutes.
That breaks two rules of Axon: the homeserver load gate ([ADR 0122](../../docs/adr/0122-homeserver-load-gate.md)) must know about every background request, and nothing of a stopped sync run may still use the session.
The patch adds `RoomPagination::run_backwards_once_with`, which runs in the caller's future and has the caller send the `/messages` request.
Existing SDK methods behave as before.

No upstream issue was found.
On an upgrade, run `cargo test -p axon-sync --lib receipt_settle`, and remove the patch once the SDK can page with a caller's request configuration and stop when the caller does.

## Notification keywords in logs, and push rules that are gone

Apply `matrix-sdk-keyword-privacy.patch` to the SDK after `matrix-sdk-transmit-guard.patch`, which changes the same two `src/http_client` files.
It also changes `src/notification_settings/mod.rs`.

The SDK uses a notification keyword as the ID of its `content` push rule, so the keyword is in the path of every request for that rule.
The stock 0.21.0 crate logs that path when a request fails, at the default log level.
What a person asks to be told about is private ([ADR 0145](../../docs/adr/0145-notification-settings-for-rooms-and-threads.md) § 1), so the patch writes `***` in its place:

- in the `uri` field of the `send` span;
- in the `Unable to delete`, `enabled` and `actions` errors of `run_server_commands`.

It also takes the URL out of a `reqwest::Error` for such a request, because that error prints it in the retry warning and in both errors.
Other push rules keep their IDs in the log.
The wasm client is not patched.

The patch also treats `M_NOT_FOUND` for a push rule deletion as success.
The stock code returns an error and keeps the rule in its own copy, so deleting it again fails the same way until sync delivers the new rules.
For enabling or disabling a rule, the patch returns `RuleNotFound` instead of `UnableToUpdatePushRule`, so Axon can tell that the rule is gone and write a new one.

No upstream issue was found.
On an upgrade, run the PostgreSQL-gated `cargo test -p axon-sync --lib notification_settings -- --include-ignored`.
Remove the patch once a released SDK passes `a_failed_keyword_write_does_not_log_the_keyword`, `removing_a_keyword_the_homeserver_no_longer_has_succeeds` and `adding_a_keyword_whose_disabled_rule_is_gone_writes_a_new_one`.

## Authenticated Megolm replay guard

Apply `megolm-replay-crypto.patch` after `room-key-withheld-crypto.patch` in the crypto crate.
Apply `megolm-replay-base.patch` after both earlier base patches.
Run `patch -p1 --fuzz=0` from each clean release directory for each patch in order, then compare the entire resulting `src/` with the vendored copy.

[ADR 0147](../../docs/adr/0147-cross-signed-bridge-messages.md) requires a decision before any SDK consumer can use a successful decryption.
The stock 0.21.0 machine drops the authenticated message index, and the handler receives no ciphertext on success.
The optional guard receives evidence after decryption, room and policy checks, before processing encrypted unsigned children or returning plaintext.
Every encrypted child gets its own check.
Refusal follows the ordinary decryption failure path.
The guard changes no sender trust requirement and cannot release a trust refusal.
Axon installs it on every permanent account client through `StoreConfig`.
Base retains it across client cloning and machine regeneration.

The Axon sync maintainers own these patches until a released SDK offers an equivalent pre-release check with authenticated evidence.
On upgrade, check every successful room decryption path, including SDK-internal verification, bundles, cache retries and machine recreation.
Run the [ADR 0147 tests](../../docs/adr/0147-cross-signed-bridge-messages.md#proof-of-concept) before dropping or refreshing either patch.

## Finished verifications

Apply `verification-finished-flows-crypto.patch` after `megolm-replay-crypto.patch` in the crypto crate.
It changes `cache.rs`, `machine.rs`, `requests.rs` and `sas/mod.rs` in `src/verification`.

The SDK allows one verification per user at a time, and cancels both when a second one appears.
The stock 0.21.0 crate also applies that rule to flows that are over, so one finished verification could cancel the next attempts for about a minute ([issue 1518](https://github.com/matrix-axon/matrix-axon/issues/1518)).
The patch makes five corrections:

- A request or SAS that is done no longer counts as ongoing while it waits for garbage collection.
- A finished request stays in the cache until its 10-minute timeout.
  A late `m.key.verification.start` then finds the finished request, instead of creating a SAS that nothing drives.
- A request that is cancelled while SAS is being started stays cancelled.
  `start_sas()` returns `None` in that case.
- When a SAS is cancelled because the other side sent an invalid event, its request is cancelled too.
  The stock code leaves the request open, so it could cancel the next attempts for up to 10 minutes.
- An in-room request that another of our devices accepted or declined ends here too.
  The stock code looks the request up under the sender of the answer, which is our own user, but stores it under the other user.
  The request stayed open and cancelled the next attempts ([issue 306](https://github.com/matrix-axon/matrix-axon/issues/306)).
  An acceptance counts even if the keys of that device have not arrived yet.
  A request that we sent is left out, because only the other user may answer it.

Because finished requests stay in the cache, the patch also ignores a cancel for a request that is already finished.
The stock code would answer it with another cancel.

Two verifications that are both in progress still cancel each other.
The upstream test `test_start_sas_after_scan_cancels_request` expected the overwritten state, so the patch updates it.

Upstream issue [7494](https://github.com/matrix-org/matrix-rust-sdk/issues/7494) covers the third correction.
No upstream issue was found for the others.
On an upgrade, run `cargo test --locked -p matrix-sdk-crypto --features qrcode --lib verification` in the patched upstream checkout.
Remove the patch once a released SDK passes the tests that it adds to `src/verification/machine.rs`.

## Verification replies in a room

Apply `verification-replies-crypto.patch` after `verification-finished-flows-crypto.patch` in the crypto crate.
Apply `verification-replies-sdk.patch` after the other patches in the SDK crate.
They change `src/machine/mod.rs` in the crypto crate, and `src/encryption/mod.rs` and `src/sliding_sync/mod.rs` in the SDK crate.

The SDK queues the replies that it sends by itself during a verification, and sends that queue only from the sliding-sync connection with the end-to-end encryption extension.
The events of a verification in a room arrive on the room-list connection.
In the stock 0.21.0 crate, each reply therefore waits until the long poll of the encryption connection ends, up to 30 seconds ([issue 1625](https://github.com/matrix-axon/matrix-axon/issues/1625)).

With the patch, a connection without that extension also sends the queued verification messages after each response.
Key uploads and the SDK's other queued requests stay with the encryption connection.
In an encrypted room, sending a message can still take key queries, key claims and a room key first, as for any other message.
All of that counts towards the time limit below.
A verification message keeps its transaction ID, so the homeserver discards a duplicate if both connections send it.
The SDK then marks it as sent twice, which can repeat a state change that it already reported.
The room-list connection waits at most 10 seconds for these sends.
Whatever is left stays queued for the encryption connection.

No exact upstream issue was found.
Upstream issue [7422](https://github.com/matrix-org/matrix-rust-sdk/issues/7422) is related, but concerns an extra round trip in the order of the key messages.
Run `cargo test -p axon-sync --test room_verification_replies` to check Axon.
On an upgrade, run `cargo test --locked -p matrix-sdk --features testing --lib sliding_sync` in the patched upstream checkout.
Remove both patches once a released SDK passes these tests without them.

## Waiting for a token refresh

Apply `token-refresh-wait-sdk.patch` after `verification-replies-sdk.patch` in the SDK crate.
It adds `Client::wait_for_token_refresh()` to `src/client/mod.rs`, and makes the field that it reads in `src/authentication/mod.rs` visible to the crate.

The SDK runs an OAuth refresh in a task of its own and does not say when one is in progress.
Axon stops a sync run and drops its client on every restart, logout and shutdown.
If a refresh is still running then, the server may already have replaced the refresh token that Axon has stored.
The new one is lost, and a server may answer the old one by ending the session.
Matrix Authentication Service accepts it as long as the new tokens are unused, but other servers need not.
Axon therefore waits for the refresh first ([ADR 0154](../../docs/adr/0154-sign-out-accounts-whose-session-ended.md)).

No exact upstream issue was found.
Run the PostgreSQL-gated tests `cargo test -p axon-sync --lib a_refresh_ -- --ignored` to check Axon.
Remove the patch once a released SDK can say whether a refresh is in progress.

## Sliding Sync position after live write failures

Apply `matrix-sdk-sliding-sync-pre-checkpoint.patch` after `token-refresh-wait-sdk.patch` in the SDK crate.
The hook runs for a connection that processes rooms, after it awaits the event handlers and before it updates the in-memory position or saves it to SQLite.
Axon uses it to persist the repair IDs for issue [1176](https://github.com/matrix-axon/matrix-axon/issues/1176).
A hook error leaves the position available for replay.
On an SDK upgrade, run `cargo test -p axon-sync --lib live_write_gap -- --ignored` against a disposable Postgres database.
Remove this patch when the SDK exposes an equivalent fallible checkpoint boundary.

## Room keys with a null forwarding chain

Apply `null-forwarding-chain-crypto.patch` after `verification-replies-crypto.patch` in the crypto crate.
It changes `src/types/mod.rs` and adds a test to `src/olm/group_sessions/mod.rs`.

Gomuks wrote `"forwarding_curve25519_key_chain": null` into key backups from October 2024 to May 2025.
The stock 0.21.0 crate accepts a missing list but not `null`, so it skips the key and its messages stay undecryptable ([issue 1781](https://github.com/matrix-axon/matrix-axon/issues/1781)).
The patch reads `null` as an empty list, in backups, key exports and forwarded room keys.
The list only says which devices forwarded the key, and decryption does not use it.

Upstream issue [7629](https://github.com/matrix-org/matrix-rust-sdk/issues/7629) reports the same problem and suggests the same change.
Run `cargo test -p axon-sync --lib a_key_with_a_null_forwarding_chain` to check Axon.
Remove the patch once a released SDK passes that test without it.

## Skipped backup keys in the log

Apply `backup-skipped-keys-sdk.patch` after `matrix-sdk-sliding-sync-pre-checkpoint.patch` in the SDK crate.
It changes `mod.rs` and `types.rs` in `src/encryption/backups`.

The stock 0.21.0 crate logs a warning for each downloaded key that it cannot read.
One account can have hundreds, so Axon's default log filter mutes that module, and issue 1781 went unnoticed.
With the patch, each download logs one warning per room that has such keys, with their number and the kind of the first error.
The SDK also downloads keys one at a time when a message fails to decrypt.
Such a download warns only if the room has had no warning since the client started.
The text of the error is never logged, because a JSON error can quote the decrypted room key.
The warning has its own target, `matrix_sdk::encryption::backup_import`, so configurations that already mute the module still show it.
The line for each key is now logged at debug level.

No upstream issue was found.
Run `cargo test -p axon-sync --lib skipped_backup_keys` to check Axon.
Remove the patch once a released SDK reports skipped keys in a summary, and check then that the default filter shows it.
