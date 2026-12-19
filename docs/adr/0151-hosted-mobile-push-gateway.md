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
Each registration uses one delivery path, and explicit direct credentials take precedence for their provider.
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
The gateway must preserve that safety property and distinguish confirmed invalid tokens from transient failures, malformed payloads, and provider misconfiguration. [Gorush APNs response handling](https://github.com/appleboy/gorush/blob/v1.23.0/notify/notification_apns.go#L520-L542) · [Axon provider verdicts](../../crates/axon-sync/src/push/deliver.rs)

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
Its send request selects one enrolled device and accepts only the routing data for that operation.

Hosted alerts use the existing `Axon` / `New activity` banner and current tap routing fields for the local Axon account, room, event, and optional thread.
The gateway and Apple or Google can see those IDs where present, delivery timing, the device target, and any included badge count.
The Axon server supplies only push data over an outbound connection to the gateway.
Message text, sender and room names, Axon bearer credentials, and homeserver credentials stay outside that connection.
It stores only the enrollment state needed for delivery and revocation, protects stored device tokens, and keeps notification payloads, tokens, and capabilities out of logs, traces, and error responses.
The staging review verifies redaction at the gateway, reverse proxy, and provider backend, including failure and debug paths.

Provider acceptance means handoff to Apple or Google.
Use distinct results for acceptance, a confirmed invalid target, an expired or revoked gateway binding, and a temporary failure or rate limit.
Only an authoritative provider verdict may remove the matching device registration, and that verdict must still apply to its current generation.
An expired gateway binding calls for re-enrollment.
Ambiguous sends expire without automatic replay, so a timeout cannot create duplicate alerts or replay an old read clear.
Bound request sizes, pending enrollments, connection concurrency, provider time, and rates per source and enrolled device.

### Registration and authorization

Keep the existing authenticated device registration and its Axon-session ownership.
Add hosted enrollment alongside it.
On a foreground enable or renewal, the Axon server starts a short-lived challenge for its current registration and the gateway sends it through the provider to that device.
The app completes only an attempt it initiated for the same Axon connection, and submits the challenge response through that authenticated Axon session.
For APNs, prototype a remote alert handled by the foreground notification delegate.
For FCM, use a data message handled by the foreground app.
Normal enrollment should complete through the notification enable flow without asking the user to copy a code.
If the device is suspended or the challenge expires, resume on the next foreground attempt. [Axon iOS notification delegate](../../clients/web/src-tauri/remote-push/ios/Sources/tauri-plugin-remote-push/RemotePushPlugin.swift) · [Apple background update delivery](https://developer.apple.com/documentation/usernotifications/pushing-background-updates-to-your-app)

The gateway grants a revocable, expiring send capability scoped to that instance and device binding after successful proof of delivery.
The Axon server keeps the capability with the registration for server-to-gateway use.
An enrollment attempt has a stable identity so lost responses and duplicate completions can recover the same binding without creating another working capability.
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
2. **Gateway — prototype the provider adapter.** Add the versioned request and result contract, run a pinned Gorush behind an internal adapter, and compare outgoing APNs and FCM requests against the fixtures with fake providers. Cover APNs production and sandbox, badge zero, FCM channel and tag, data-only clearing, invalid-token responses, timeouts, and secret redaction. Record whether upstream Gorush can be used as-is. If a patch or the shared Axon sender is needed, land that provider change in a separate PR before enabling the gateway, with no public deployment in either PR.
3. **Gateway — add device authorization.** Implement bounded enrollment challenges, durable bindings, capability validation, structured provider results, and idempotent revocation. Test cross-device and cross-instance denial, duplicate completion, expired challenges, late provider responses, restart recovery, rate limits, and logging with synthetic values. Keep the service private.
4. **Axon server — add hosted delivery.** Add the hosted transport behind an explicit configuration switch, plus additive enrollment endpoints and status fields. Keep `push.apns` and `push.fcm` in `GET /v1/status` as indicators for direct provider configuration and advertise hosted capability separately. Reuse the existing device registration, wire session teardown and token rotation to the binding and revocation lifecycle, and exercise both delivery modes against a fake gateway. Document configuration and regenerate any mechanical OpenAPI client artifacts in this PR.
5. **Packaged mobile client — enroll and report status.** Extend the Tauri notification plugin and shared mobile settings flow to enroll or renew while foregrounded, report pending enrollment or errors, and disclose generic alert text for hosted delivery. Preserve the direct flow on servers without the hosted capability. Verify both upgrade orders. A new server with an older app continues to support direct push, and hosted eligibility requires an app that can complete enrollment.
6. **Deployment — stage a restricted pilot.** Add the private deployment, provider credential rotation, redacted metrics and logs, rate limits, and a rollback runbook. Register official builds with a staging gateway and run the device acceptance below. The pilot must also prove delivery from a self-hosted server with neither provider key installed.
7. **Deployment — release hosted delivery as an opt-in.** Enable public enrollment after the pilot passes and publish the operator setup, mobile setup, and privacy disclosures. Document how to disable enrollment or delivery at the gateway and how operators can select direct delivery if they hold matching credentials. Keep production credentials on the gateway.

### Device acceptance before public rollout

- Produce a generic visible alert on suspended iOS, iPadOS, and Android devices using the official builds. Tap through to the expected room or thread under the correct Axon account.
- Read from another client and verify Apple badge reduction and clearing to zero, plus Android withdrawal of the notification for the room that was read.
- Complete enrollment, cancel it, retry after a timeout, refresh the Axon session, rotate the provider token, and confirm that sign-out and revoked sessions stop new sends.
- Interrupt the gateway during delivery and during revocation, restart it, and confirm that chat still works, no stale notification is replayed, and retries converge. Confirm direct delivery still works with the gateway disabled.

### Decisions before public rollout

Set enrollment expiry, renewal windows, rate limits, and operational log retention from pilot evidence.
Assign ownership for the gateway deployment, provider credential rotation, and outage response before enabling public enrollment.
