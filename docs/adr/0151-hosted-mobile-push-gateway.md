# ADR 0151 — Hosted push gateway for self-hosted Axon

**Status:** Proposed.
Extends the delivery options in [ADR 0113](0113-remote-push-for-suspended-mobile-clients.md) and [ADR 0129](0129-badge-and-read-clearing-for-suspended-phones.md).

## Context

An Axon server can register a mobile device today without any provider configuration.
Delivering to a suspended phone requires the server operator to install APNs or FCM sending credentials authorized for that app build.
The project can hold those credentials centrally for the official apps, including Android builds distributed through Axon's own F-Droid repository. [Axon server administration](../server-admin.md#authentication) · [ADR 0146](0146-self-hosted-f-droid-repository.md) · [APNs app registration](https://developer.apple.com/documentation/usernotifications/registering-your-app-with-apns) · [FCM sender authorization](https://firebase.google.com/docs/cloud-messaging/error-codes)

Matrix standardizes a homeserver-to-gateway handoff, and Element uses this model to deliver push for its apps on independently hosted homeservers.
Axon already decides when to notify, which session owns a device registration, and what a push should do.
The hosted gateway only needs to receive and deliver Axon's push requests. [Matrix Push Gateway API](https://spec.matrix.org/latest/push-gateway-api/) · [Element push gateway](https://docs.element.io/latest/element-server-suite-classic/advanced-configuration/notifications-mdm-push-gateway/)

## Decision

Offer an Axon-operated gateway for official iOS, iPadOS, and Android builds.
The operator selects hosted delivery in setup or configuration, and the user grants notification permission and enables message notifications in the app.
The operator needs outbound HTTPS and the user uses their existing Axon sign-in.
Upgrades preserve the existing configuration until the operator selects hosted delivery.
Direct APNs and FCM remain available for custom builds and independent deployments.
Axon selects delivery independently for APNs and FCM.
A configured direct sender takes precedence for its provider.
For example, with hosted delivery enabled and only direct APNs credentials configured, Apple devices use direct delivery and enrolled Android devices use the gateway.
When a provider switches to direct delivery or is disabled, Axon detaches its hosted bindings and records their revocation before enabling sends under the new configuration.
Switching back to hosted delivery requires fresh enrollment for that provider.
Each send selects one transport, and a failure on that transport ends the send.
Gateway downtime drops affected hosted sends while sync, sign-in, and foreground notifications continue.

```text
Self-hosted Axon server -> Axon push gateway -> APNs or FCM -> official Axon app
```

### Provider backend and the Gorush fork decision

Prototype against a pinned upstream Gorush release, starting with v1.23.0.
Run it privately behind the Axon gateway and keep its request format internal to the gateway.
Its API can express the alert, custom routing data, iOS badge updates including zero, and the Android notification fields and data-only messages Axon uses. [Gorush request types](https://github.com/appleboy/gorush/blob/v1.23.0/notify/notification.go#L66-L114) · [Gorush APNs payload builder](https://github.com/appleboy/gorush/blob/v1.23.0/notify/notification_apns.go#L398-L459) · [Gorush FCM payload builder](https://github.com/appleboy/gorush/blob/v1.23.0/notify/notification_fcm.go#L175-L190) · [Axon push payloads](../../crates/axon-sync/src/push/payload.rs)

The prototype must check provider verdicts as well as payloads.
Gorush v1.23.0 returns the APNs rejection reason but drops the timestamp from `Unregistered` responses.
Axon uses that timestamp to avoid removing a registration refreshed after APNs declared an older registration invalid.
The gateway must preserve that safety property and distinguish confirmed invalid tokens from transient failures, malformed payloads, and provider misconfiguration. [Gorush APNs response handling](https://github.com/appleboy/gorush/blob/v1.23.0/notify/notification_apns.go#L520-L542) · [Axon provider outcomes](../../crates/axon-sync/src/push/direct.rs)

Wait to fork Gorush under `matrix-axon` until the prototype identifies a required patch that cannot ship from an upstream release in time.
Prefer an upstream fix if the change is small and general-purpose, such as returning a structured provider verdict.
If a temporary fork is necessary, carry the smallest patch, pin its build, and record the upstream PR and the condition for returning to upstream releases.
If provider response handling, authentication, or redaction requires sustained Gorush changes, extract Axon's existing APNs and FCM senders from the sync crate for use by both direct delivery and the gateway.

Sygnal remains an option if Matrix Push Gateway API interoperability becomes a goal.
Its built-in handlers translate Matrix notifications into their own payloads, so Axon's visible alerts, tap routing, and Android room-read messages would need an adaptation there too. [Sygnal application notes](https://github.com/element-hq/sygnal/blob/main/docs/applications.md)

### Gateway contract and privacy

Use a versioned HTTPS interface for enrollment, sends, and revocation.
The only notification operations are an activity alert, an APNs badge update, and an FCM room-read clear.
The gateway renders or validates the fixed generic alert and selects the official app topic or project itself.
Its send request selects one enrolled device and accepts only the data required for that operation.

Hosted alerts use the existing `Axon` / `New activity` banner and current tap routing fields for the local Axon account, room, event, and optional thread.
The gateway and Apple or Google can see those IDs where present, delivery timing, the device target, and any included badge count.
The Axon server supplies only push data over an outbound connection to the gateway.
Message text, sender and room names, Axon bearer credentials, and homeserver credentials stay outside that connection.
It stores only the enrollment state needed for delivery and revocation, protects stored device tokens, and keeps notification payloads, tokens, and capabilities out of logs, traces, and error responses.
The staging review verifies redaction at the gateway, reverse proxy, and provider backend, including failure and debug paths.

Provider acceptance means handoff to Apple or Google.
Use distinct results for acceptance, a confirmed invalid target, an expired or revoked gateway binding, and a temporary failure or rate limit.
The send request carries the binding ID and an opaque Axon registration generation.
Axon assigns a fresh generation when a device registers again or its ownership, token, environment, or hosted binding changes.
The gateway echoes the binding ID and generation from the request in its result.
For APNs `410 Unregistered`, the result also carries Apple's invalidation timestamp in milliseconds.
Axon accepts that result for cleanup only if the timestamp is strictly newer than the registration's `updated_at` and the binding ID and generation still match.
Without a usable timestamp, Axon retains the registration.
Other definitive invalid-target responses also require a matching binding ID and generation.
Axon checks those values in the same database operation that deletes the registration.
A refresh that commits first leaves the newer registration intact.
An expired gateway binding calls for re-enrollment.
Ambiguous sends expire without automatic replay, so a timeout cannot create duplicate alerts or replay an old read clear.
Bound request sizes, pending enrollments, connection concurrency, provider time, and rates per source and enrolled device.

### Registration and authorization

Keep the existing authenticated device registration and its Axon-session ownership.
Add hosted enrollment alongside it.
Axon creates and persists a random installation ID for the lifetime of its database and uses it to namespace enrollment and identify the instance in gateway requests.
The installation ID is public metadata. The gateway authorizes sends and revocations with the capability issued for a specific installation and binding.

On a foreground enable or renewal, the app creates an unpredictable attempt ID and records the Axon connection and authenticated session that initiated it.
The Axon server binds that attempt to its current registration and asks the gateway to deliver a short-lived, single-use challenge to the device.
The start response carries enrollment status. The provider delivers the challenge, and the app returns it only for a matching pending attempt through the same authenticated Axon session.
The gateway verifies the proof against the pending installation, attempt, provider, environment, and device token before issuing a binding.
The Axon server attaches the result only if the initiating session still owns the same registration generation.
Knowing a device token or another installation's ID is insufficient to enroll for that device.

APNs enrollment uses a silent background push with `content-available: 1`, push type `background`, priority 5, and no alert, sound, or badge.
The iOS and iPadOS apps enable the remote notifications background mode and receive the challenge through the app delegate.
FCM enrollment uses a data-only message.
On either platform, the app completes enrollment only while foregrounded.
It can hold a matching challenge in memory if the user backgrounds the app, then submit it on return while the attempt and challenge are still valid.
Apple can delay or drop background pushes. On expiry or if the challenge is lost, the app offers a foreground retry subject to the enrollment rate limit. [Apple background update delivery](https://developer.apple.com/documentation/usernotifications/pushing-background-updates-to-your-app)

The gateway grants an opaque, revocable, expiring bearer capability scoped to the installation ID and one binding.
The binding fixes the provider, environment, official app, and device token at enrollment.
The gateway verifies that the capability matches the requested installation and binding and derives the device target from the binding.
A separate installation can obtain its own binding to the same device only after the device completes a separate enrollment for that installation.
The Axon server keeps the capability with the registration for server-to-gateway use, protected at rest.
The gateway treats duplicate completions with the same valid proof as a retry of the original attempt, recovering the same binding without creating another working capability.
Token rotation or transfer to another session on the instance supersedes the previous binding.
When the server applies a registration removal, sign-out, or session revocation, it disables local sends and records the gateway revocation in the same database transaction.
The server retries pending gateway revocations across outages and restarts until the gateway acknowledges them or the binding expires.
Any hosted send requires a current local liveness check and binding, and the gateway checks revocation before provider dispatch.
An in-flight push already handed to a provider can still arrive.
The enrollment lifetime and renewal window must cover normal periods of app suspension and set a finite limit on abandoned bindings.

## Implementation sequence

Each step is a separate PR, starting with this ADR as its own docs PR.
The gateway remains private through the device pilot.

1. **Axon server — extract the delivery boundary.** Separate push decisions, rendering inputs, and registration cleanup from provider delivery at `axon-sync`'s existing send boundary. Preserve direct behavior, including coalescing, deadlines, and configuration. Capture the current alert, badge, and room-read behavior and the stale-token response cases in fixtures usable by the gateway work.
2. **Gateway — prototype the provider adapter.** Add the versioned request and result contract, run a pinned Gorush behind an internal adapter, and compare outgoing APNs and FCM requests against the fixtures with fake providers.
   Cover APNs production and sandbox, badge zero, FCM channel and tag, data-only clearing, invalid-token responses, timeouts, and secret redaction.
   Include the silent APNs challenge and confirm that `410 Unregistered` results preserve Apple's timestamp on the wire.
   The [private prototype](../../gateway/README.md#provider-compatibility-findings) records the results for upstream Gorush v1.23.0.
   If a patch or the shared Axon sender is needed, land that provider change in a separate PR before enabling the gateway, with no public deployment in either PR.
3. **Gateway — add device authorization.** Implement bounded enrollment challenges, durable bindings, capability validation, structured provider results, and idempotent revocation.
   Test cross-device and cross-instance denial, duplicate completion, expired challenges, late provider responses, restart recovery, rate limits, and logging with synthetic values.
   Verify that knowing a token alone cannot complete enrollment and that separate authorized enrollments for the same device have independent revocations.
   Keep the service private.
   The [gateway README](../../gateway/README.md#authorization-design) records the authorization design and its provisional limits.
4. **Axon server — add hosted delivery.** Add the hosted transport behind an explicit configuration switch, plus additive enrollment endpoints and status fields.
   Keep `push.apns` and `push.fcm` in `GET /v1/status` as indicators for direct provider configuration and advertise hosted capability separately.
   Reuse the existing device registration and wire session teardown and token rotation to the binding and revocation lifecycle.
   Use a fake gateway to exercise mixed delivery modes, switching to direct during a gateway outage, and a late rejection after re-registration.
   Document configuration and regenerate any mechanical OpenAPI client artifacts in this PR.
5. **Packaged mobile client — enroll and report status.** Extend the Tauri notification plugin and shared mobile settings flow to enroll or renew while foregrounded, report pending enrollment or errors, and disclose generic alert text for hosted delivery.
   Verify both upgrade orders.
   A new server with an older app continues to support direct push, and hosted eligibility requires an app that can complete enrollment.
6. **Deployment — stage a restricted pilot.** Add the private deployment, provider credential rotation, redacted metrics and logs, rate limits, and a rollback runbook. Register official builds with a staging gateway and run the device acceptance below. The pilot must also prove delivery from a self-hosted server with neither provider key installed.
7. **Deployment — release hosted delivery as an opt-in.** Enable public enrollment after the pilot passes and publish the operator setup, mobile setup, and privacy disclosures. Document how to disable enrollment or delivery at the gateway and how operators can select direct delivery if they hold matching credentials. Keep production credentials on the gateway.

### Device acceptance before public rollout

- Produce a generic visible alert on suspended iOS, iPadOS, and Android devices using the official builds. Tap through to the expected room or thread under the correct Axon account.
- Read from another client and verify Apple badge reduction and clearing to zero, plus Android withdrawal of the notification for the room that was read.
- Complete enrollment, cancel it, retry after a timeout, refresh the Axon session, rotate the provider token, and confirm that sign-out and revoked sessions stop new sends.
- On iOS and iPadOS, background the app between starting enrollment and receiving the challenge.
  Verify that the challenge causes no banner, sound, or badge change and that enrollment can finish on return or after a foreground retry.
- Interrupt the gateway during delivery and during revocation, restart it, and confirm that chat still works, no stale notification is replayed, and retries converge. Confirm direct delivery still works with the gateway disabled.

### Decisions before public rollout

Set enrollment expiry, renewal windows, rate limits, and operational log retention from pilot evidence.
Step 3 defines per-installation quotas and retains pre-enrollment limits that work without a verified installation.
Step 6 documents provider credential storage and rotation, including whether the deployment needs a managed key service or hardware-backed custody.
Assign ownership for the gateway deployment, provider credential rotation, and outage response before enabling public enrollment.
