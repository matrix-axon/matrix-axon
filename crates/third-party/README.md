# Temporary Matrix SDK patches

Axon vendors `matrix-sdk-base` 0.20.0 and `matrix-sdk` 0.20.0, both from upstream revision `bc1c5da3fbd63c4e9eaa8679bb60c36a8ec58c3b`.
The crates.io release archive SHA-256 is `a267449937fe6d4bf51c9d99140d38bd112b0c92436f1d918c67996a5715c69e` for `matrix-sdk-base` and `7c85e754bb692451d5bbd9658d8a1901d3b9095db0cde5093f51873ea2b3a0b9` for `matrix-sdk`.
The SDK, SDK UI, and base dependency are pinned to 0.20.0; Cargo's root patch selects these sources for all consumers.
Both directories are server dependencies, excluded from workspace membership.
The `matrix-sdk-base` patches are described first; the `matrix-sdk` patch is under [Forgetting a room's event cache](#forgetting-a-rooms-event-cache).

`member-count-provenance.patch` contains the member-count changes relative to that release.
Apply `encryption-state-monotonic.patch` afterward for the encryption-state correction below.
Only `src/room/room_info.rs`, `src/store/migration_helpers.rs`, and `src/response_processors/room/msc4186/mod.rs` differ from the published crate.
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

`matrix-sdk-forget-room.patch` contains every change to `matrix-sdk`'s `src/` relative to the 0.20.0 release.
It is upstream [matrix-org/matrix-rust-sdk#7511](https://github.com/matrix-org/matrix-rust-sdk/pull/7511) (merged 2026-11-30, after 0.20.0) without its changelog entry and integration test; it applies to 0.20.0 without fuzz.
The vendored manifest drops the `[[test]]` target, as the upstream integration tests are omitted; the Apache-2.0 `LICENSE` is the one shipped with `matrix-sdk-base` from the same repository.
Check the patch with `patch -p1` against a clean copy of the release: it must reproduce `src/` exactly.

In 0.20.0, `EventCache::forget_room` removes a room's cache object but leaves its cache state registered, so creating the room's cache again fails with `CacheStateAlreadyExists` for the life of the `Client` ([matrix-org/matrix-rust-sdk#7442](https://github.com/matrix-org/matrix-rust-sdk/issues/7442)).
Axon declines an invite with `Room::leave()`, which forgets an invited room.
The homeserver then reports the room as left in the next sliding-sync response, the room-list pass fails on that error without committing its position, and offline mode restarts the same pass indefinitely ([issue 1387](https://github.com/matrix-axon/matrix-axon/issues/1387)).
The patch removes the room's state together with its caches.

`crates/axon-sync/tests/declined_invite_event_cache.rs` drives the real `SyncService` against a loopback stand-in homeserver through a declined invite and fails on the unpatched release.
Run `cargo test -p axon-sync --test declined_invite_event_cache`.
Remove the vendored `matrix-sdk` once a released SDK includes the fix and that test passes against it.
