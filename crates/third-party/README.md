# Temporary Matrix SDK patches

Axon vendors `matrix-sdk-base` 0.20.1 and `matrix-sdk` 0.20.1, both from upstream revision `055c87000efdc164df188bed3395ac65df9819f9`.
The crates.io release archive SHA-256 is `fa5d62245c268260e959f9d3024e635f084c98955d52273772cf2260be317850` for `matrix-sdk-base` and `8add8c4b01e59af741ae931d31831f16f1bcadcde120b6b268b06a25de184902` for `matrix-sdk`.
The SDK, SDK UI, base, and crypto dependencies are pinned to 0.20.1.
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

Browser sign-in (ADR 0117) sends its own device authorization request, because the SDK keeps that request private to QR login.
The two scope strings it sends are copied from the SDK's private `login_scopes` builder in `matrix-sdk`'s `authentication/oauth/mod.rs`, and no test can compare them with the original.
On every `matrix-sdk` upgrade, re-read those constants and update `SCOPE_CLIENT_API` and `SCOPE_DEVICE_PREFIX` in `crates/axon-sync/src/matrix_oauth_device_grant.rs` to match; also check whether the SDK has made the device grant public, in which case those two requests can be replaced.

## Preserve positive room encryption evidence

`encryption-state-monotonic.patch` prevents `RoomInfo::set_encryption_event(None)` from clearing an encryption event already observed by sync or an authenticated state request.
Room encryption cannot be disabled.
An older state lookup returning `M_NOT_FOUND` can otherwise finish after a positive sync update and permit plaintext media or event sends.
The preview send path fetches state directly before permitting plaintext, because the SDK's `latest_encryption_state()` reuses cached `NotEncrypted` values.
This was reproduced against Synapse with a newly created encrypted room: its state reported Megolm while the SDK uploaded a plaintext preview.
The regression `cargo test -p axon-sync --lib preview_encryption_refreshes` covers stale plaintext caches, fresh absence, failed state requests, and an older negative response after positive evidence.
On an SDK upgrade, verify both fresh state lookups and monotonic encryption evidence before removing this correction.

## Forgetting a room's event cache

`matrix-sdk-forget-room.patch` is the first `matrix-sdk` patch; it changes only `src/event_cache/`.
It is upstream [matrix-org/matrix-rust-sdk#7511](https://github.com/matrix-org/matrix-rust-sdk/pull/7511) (merged 2026-11-30, not in 0.20.1) without its changelog entry and integration test; it applies to 0.20.1 without fuzz.
The vendored manifest drops the `[[test]]` target, as the upstream integration tests are omitted; the Apache-2.0 `LICENSE` is the one shipped with `matrix-sdk-base` from the same repository.
Check the patches with `patch -p1` against a clean copy of the release, in this order: `matrix-sdk-forget-room.patch`, `matrix-sdk-transmit-guard.patch`, and `room-key-withheld-sdk.patch`.
Together they must reproduce `src/` exactly.

In 0.20.1, `EventCache::forget_room` removes a room's cache object but leaves its cache state registered, so creating the room's cache again fails with `CacheStateAlreadyExists` for the life of the `Client` ([matrix-org/matrix-rust-sdk#7442](https://github.com/matrix-org/matrix-rust-sdk/issues/7442)).
Axon declines an invite with `Room::leave()`, which forgets an invited room.
The homeserver then reports the room as left in the next sliding-sync response, the room-list pass fails on that error without committing its position, and offline mode restarts the same pass indefinitely ([issue 1387](https://github.com/matrix-axon/matrix-axon/issues/1387)).
The patch removes the room's state together with its caches.

`crates/axon-sync/tests/declined_invite_event_cache.rs` drives the real `SyncService` against a loopback stand-in homeserver through a declined invite and fails on the unpatched release.
Run `cargo test -p axon-sync --test declined_invite_event_cache`.
Remove the vendored `matrix-sdk` once a released SDK includes the fix and that test passes against it.

## Dispatch boundary for asynchronous send

`matrix-sdk-transmit-guard.patch` is the second `matrix-sdk` patch, applied after `matrix-sdk-forget-room.patch`; the two touch disjoint files.
Regenerate it by diffing each file it changes against the registry copy, and check the SDK patches together as described in the previous section.

ADR 0143 needs to commit a durable dispatch marker after the SDK has prepared a room event and before the final `PUT` can reach the transport ([issue 1260](https://github.com/matrix-axon/matrix-axon/issues/1260)).
Released 0.20.1 and upstream `main` (`1fc4b7b99`, both checked 2026-12-17) run preparation and dispatch in one `Room::send_raw` future, the preparation helpers and the Olm machine are private, and no upstream issue or pull request proposes a hook.
Other options were rejected: reqwest has no request middleware, a local proxy cannot see request paths inside an HTTPS tunnel, and reimplementing preparation would need the private encryption steps.

The patch adds two public pieces, shaped so they can be offered upstream:

- `SendRawMessageLikeEvent::prepare()` runs the SDK's existing preparation (joined check, transaction ID, member sync, key query, room-key share, encryption) and returns a `PreparedRawMessageLikeEvent`.
  It reports `is_encrypted()` and `encryption_info()`, the decision that the event will be sent with, and is awaited to send.
  Awaiting `SendRawMessageLikeEvent` itself is now `prepare()` followed by that send, so every existing caller shares the path.
- `matrix_sdk::transmit_guard::TransmitGuard` is attached with `PreparedRawMessageLikeEvent::with_transmit_guard` or `SendRequest::with_transmit_guard`.
  `HttpClient` calls it after it has serialized the request and immediately before each hand-off to the transport.
  The guard sees the final method and path and a `TransmitReason`: `Initial`, `AuthResend` (after an `M_UNKNOWN_TOKEN` rejection and a successful token refresh), or `Retry` (a `RequestConfig` retry after a failure of unknown outcome).
  An error from the guard keeps that transmission off the transport and returns `HttpError::TransmitRefused { reason, source }`.
  The `reason` matters: a refused `AuthResend` replaces an explicit `M_UNKNOWN_TOKEN` rejection (the homeserver did not act on the rejected transmission), while a refused `Retry` follows a transmission of unknown outcome.
  `RequestConfig` retries run before the SDK handles `M_UNKNOWN_TOKEN`, so the rejection proves the request had no effect only if the guard allowed no `Retry` before it; ADR 0143's guard refuses every `Retry`.

The guard runs after `HttpClient` has acquired its concurrent-request permit, so a slow marker write holds one permit.
A process death after the marker commits and before the transport sees the request leaves the outcome unknown, as ADR 0143 already requires.
The delayed-event path (`into_delayed`) is unchanged and takes no guard.

`crates/axon-sync/src/dispatch_boundary_spike.rs` exercises the patch against a loopback homeserver with a prototype worker guard: ordering after encrypted preparation, a failed marker write, a preparation failure, a room that becomes encrypted after a plaintext upload, a stale cached `NotEncrypted` that only a fresh state lookup exposes, the rule that preparation reporting plaintext for a room known to be encrypted is a downgrade refused before the marker, a stored event whose response is lost, an ambiguous `502` with SDK retries on and off, `M_UNKNOWN_TOKEN` refresh and resend, a refused resend (settled as rejected, unlike a refused retry, but unknown if the guard had allowed a retry first), an explicit `M_FORBIDDEN`, a proxy's non-Matrix `4xx` or a `408` after the event was stored (settled as unknown), and a replayed dispatch.
Run `cargo test -p axon-sync --lib dispatch_boundary_spike`.

Owner: [@ajkessel](https://github.com/ajkessel), an `axon-sync` maintainer in the matrix-axon organization.
The owner re-applies and re-runs the spike tests on every `matrix-sdk` upgrade, decides when to propose the two APIs upstream (not yet proposed), and removes the patch once a released SDK offers an equivalent boundary.
`prepare()` reads the encryption state through `latest_encryption_state()`, which reuses a cached `NotEncrypted`, so the worker must also run the fresh lookup that the preview path uses (`fresh_room_encryption`) before preparing, and refuse any disagreement; the spike's `dispatch` shows the order.
On an upgrade, also check that preparation is still the only step before the event request, that the token-refresh resend is still the only automatic resend besides `RequestConfig` retries, and that the upstream unit and integration tests pass against the patched crate.

## Outbound room key withholding

Axon also vendors `matrix-sdk-crypto` 0.20.1 from the same revision.
The crates.io release archive SHA-256 is `483296628813b33f61493e73ff80d9b8ea163fc1da04533b66d46664d16ae8de`.
Apply `room-key-withheld-crypto.patch` to that crate and `room-key-withheld-sdk.patch` to the SDK.
The hooks carry counts from the identity-based recipient selection for the outbound session that encrypted the event.
The counts come from the most recent sharing pass for that session, including when the SDK suppresses duplicate withheld notices.
Concurrent sends can share a session, so a send can observe counts refreshed by another sharing pass for that session.
A transaction replay may return an earlier event ID, so Axon compares the event's ciphertext with the send attempt before associating a new report.
No recipient IDs or key material reach the reporting API.

On SDK upgrades, apply the crypto patch to `crates/matrix-sdk-crypto` in an upstream SDK source checkout at the pinned revision.
The source checkout provides the upstream test fixtures omitted from the published crate.
From the upstream workspace root, run:

```sh
cargo test -p matrix-sdk-crypto --lib test_capture_room_key_withheld_for_reused_session
```

The regression checks that counts survive reuse of a Megolm session after the withheld notices have been sent, and that a later sharing pass clears the report when no devices are excluded.
Remove these patches once the SDK exposes equivalent per-send information.

## Authenticated Megolm replay guard

Apply `megolm-replay-crypto.patch` after `room-key-withheld-crypto.patch` in the crypto crate.
Apply `megolm-replay-base.patch` after both earlier base patches.
Run `patch -p1 --fuzz=0` from each clean release directory for each patch in order, then compare the entire resulting `src/` with the vendored copy.

[ADR 0147](../../docs/adr/0147-cross-signed-bridge-messages.md) requires a decision before any SDK consumer can use a successful decryption.
The stock 0.20.1 machine drops the authenticated message index, and the handler receives no ciphertext on success.
The optional guard receives evidence after decryption, room and policy checks, before processing encrypted unsigned children or returning plaintext.
Every encrypted child gets its own check.
Refusal follows the ordinary decryption failure path.
The guard changes no sender trust requirement and cannot release a trust refusal.
Axon installs it on every permanent account client through `StoreConfig`.
Base retains it across client cloning and machine regeneration.

The Axon sync maintainers own these patches until a released SDK offers an equivalent pre-release check with authenticated evidence.
On upgrade, check every successful room decryption path, including SDK-internal verification, bundles, cache retries and machine recreation.
Run the [ADR 0147 tests](../../docs/adr/0147-cross-signed-bridge-messages.md#proof-of-concept) before dropping or refreshing either patch.
