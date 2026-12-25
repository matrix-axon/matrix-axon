# Private mobile push gateway prototype

This Go module implements steps 2 and 3 of [ADR 0151](../docs/adr/0151-hosted-mobile-push-gateway.md): the provider adapter, over unmodified [Gorush v1.23.0](https://github.com/appleboy/gorush/releases/tag/v1.23.0), and device authorization with durable bindings.
The tests mount the gateway handler in-process and route the upstream provider clients to loopback HTTPS fakes using synthetic credentials.
The module has no executable or deployment configuration.

From the repository root, use Go 1.26.12 or later.

```sh
cd gateway
go test -race -timeout 60s -v ./...
go vet ./...
```

## v1 send contract

`POST /v1/send` accepts a single JSON object.
Each request carries `installation_id`, `binding_id`, `registration_generation`, and `operation`.
The binding capability goes in the `Authorization: Bearer …` header.
The binding resolver supplies the provider, environment, and device token.
The gateway selects the app topic or FCM project.

| Operation        | Additional request fields                                                                     |
| ---------------- | --------------------------------------------------------------------------------------------- |
| `activity_alert` | `account_id`, `room_id`, `event_id`, optional `thread_root_id`, and optional `badge` for APNs |
| `badge_update`   | `badge`, a nonnegative integer including zero, for APNs                                       |
| `room_read`      | `account_id` and `room_id` for FCM                                                            |

The gateway derives the collapse ID and Android tag from the room ID and renders the fixed Axon activity alert.
Enrollment challenges originate inside the gateway.
The request body limit is 4 KiB and unknown JSON fields receive HTTP 400.

HTTP 200 returns `binding_id`, `registration_generation`, and `outcome`.
Only `apns_unregistered` can carry `invalidated_at_ms`, the positive Unix millisecond timestamp supplied by Apple in its HTTP 410 response.
Without a usable timestamp, the result omits the field and Axon retains the registration.
Step 4 applies the timestamp, binding, and generation checks atomically before removing a registration.

| Outcome                 | Meaning                                                                                                                       |
| ----------------------- | ----------------------------------------------------------------------------------------------------------------------------- |
| `accepted`              | The provider accepted the push.                                                                                               |
| `invalid_target`        | The provider definitively rejected the device token.                                                                          |
| `apns_unregistered`     | APNs returned 410 with reason `Unregistered`.                                                                                 |
| `binding_unavailable`   | The binding is confirmed missing, expired, revoked, or not the caller's.                                                      |
| `temporary_failure`     | Delivery timed out, the provider reported a transient failure or rate limit, or the gateway could not read its binding store. |
| `configuration_failure` | The provider or operation configuration could not deliver the push.                                                           |
| `provider_failure`      | The available evidence could not safely classify the provider result.                                                         |

The table describes the target contract.
The Gorush prototype returns `temporary_failure` when the send context is canceled or its deadline expires.
A provider rate limit, server error, or connection failure that ends before the context is done returns `provider_failure`.

Only `binding_unavailable` calls for re-enrollment.
The gateway checks the binding again once a send holds a provider slot, so a revocation stops a send that is still queued.
A provider result never changes a binding.
It carries the binding and generation of its own request, so a late result cannot affect a newer enrollment.

Every endpoint answers HTTP 429 with `Retry-After` when a gateway rate limit applies.

## v1 enrollment and revocation

Requests carry a single JSON object, at most 16 KiB for enrollment and 4 KiB for revocation.
Unknown fields receive HTTP 400.

**`POST /v1/enrollments/start`** sends a challenge to a device.
It takes `installation_id`, `attempt_id`, `provider` (`apns` or `fcm`), `environment` (`production` or `sandbox`, APNs only), and `device_token`.
An installation that already has a live binding names it in `authorizing_binding_id` and puts that binding's capability in the `Authorization` header.
With `supersede: true`, completing the attempt revokes the authorizing binding, as token rotation and renewal need.
The result has `attempt_id`, the provider's `outcome` for the challenge, and `expires_at_ms` while the attempt can still be completed.
Repeating a start returns the same attempt without a second push, and counts toward the start limits.
A repeat that changes the device, the authorizing binding, or `supersede` returns `enrollment_unavailable`.

After `temporary_failure` or `provider_failure`, `expires_at_ms` tells the caller what to do:

- **Present.** The attempt exists, and its challenge may have been lost. Wait for the challenge, or start again with a new `attempt_id`. Repeating the same request never sends another challenge.
- **Absent.** No attempt was confirmed. Retry the same request.

**`POST /v1/enrollments/complete`** exchanges the challenge for a binding.
It repeats the five device fields and adds `challenge`.
The `enrolled` result has `binding_id`, `capability`, and `expires_at_ms`.
Repeating it recovers the same binding and capability for a short window, in case the first response was lost.

**`POST /v1/revoke`** takes `installation_id` and `binding_id`, with the capability in the `Authorization` header.
It answers `revoked` every time until the binding expires.
Both `revoked` and `binding_unavailable` end the caller's retries.

| Outcome                  | Meaning                                                                                                                               |
| ------------------------ | ------------------------------------------------------------------------------------------------------------------------------------- |
| `enrolled`               | The device proved receipt of the challenge.                                                                                           |
| `revoked`                | The binding cannot be used again.                                                                                                     |
| `enrollment_unavailable` | The attempt is unknown, expired, mismatched, or overtaken by a newer change. Start a new one.                                         |
| `quota_exceeded`         | The installation or the device has its maximum number of live bindings. Revoke one first.                                             |
| `binding_unavailable`    | The authorizing binding, or the one to revoke, is not a current binding the caller can use.                                           |
| `temporary_failure`      | The gateway could not read or write its store, or the challenge's delivery is uncertain. Retry, following the rule above for a start. |

A challenge can also return the provider outcomes from the send table.
After `temporary_failure` or `provider_failure`, the device may still receive the challenge and complete the attempt.

## Authorization design

- **Proof of the device.** The challenge is 256 random bits, sent only through APNs or FCM.
  The start response never includes it, so a device token alone cannot complete an enrollment.
- **Verified installations.** Installation IDs are public, so claiming one proves nothing.
  An enrollment without a capability starts its own quota group, and one authorized by a live binding joins that binding's group.
  A stranger who claims an installation ID cannot fill its quota, use its rate limits, or replace its bindings.
- **Separate allowances.** A request with a valid capability or challenge counts only against its own binding, installation, or attempt.
  Every other well-formed request counts against its source, so a flood of forged requests can delay first enrollments but not sends, renewals, or revocations.
  A stranger who knows a device token can also delay that device's first enrollment, because all unverified starts for a device share one limit.
  At the provisional limits, about 100 IPv4 addresses can fill the pool of unverified attempts. The private pilot accepts that, and step 7 must revisit it before public enrollment.
- **Devices.** A device can hold a limited number of live bindings across all installations, which also bounds its sends and the quota groups its holder can create.
  Only completion checks that limit, so a stranger who knows a token cannot use it up or learn how close it is.
  A device at the limit whose old capabilities are all lost cannot enroll until a binding expires. [#1653](https://github.com/matrix-axon/matrix-axon/issues/1653) must settle that before the pilot.
- **Supersession.** Each group has one live binding per device.
  Completion fails if the device has gained or lost a binding in the group since the attempt started, or if the authorizing binding is no longer live.
  A late attempt in the group therefore cannot undo a newer enrollment or a sign-out.
  The same device enrolled without a capability gets a separate group and a binding with its own revocation.
  The gateway cannot connect that enrollment to a sign-out, so step 4 must drop pending attempts when it signs a device out.
- **Storage.** Bindings and attempts live in one [bbolt](https://github.com/etcd-io/bbolt) file, already a Gorush dependency.
  Its single writer makes each check and change atomic, and each write reaches disk before the response.
  It also limits the gateway to one process per file.
- **Secrets at rest.** Purpose-specific keys come from a 32-byte master key kept outside the store.
  Device tokens are encrypted and tied to their binding, challenges are stored only as hashes, and capabilities are derived and never stored.
  Revocation erases the encrypted token from its record.
  The store refuses to open with a different master key.
  A missing store file is an error too, because creating a store is a separate operation. An empty store would tell every installation to re-enroll.
- **Logs.** Each request logs its operation and outcome.
  Store faults add an error message that never quotes a record.

### Provisional limits

`provisionalLimits` in [limits.go](internal/prototype/limits.go) sets starting values for the pilot to revise.

| Limit                                                                     | Value          |
| ------------------------------------------------------------------------- | -------------- |
| Challenge lifetime                                                        | 10 minutes     |
| Completion retry window                                                   | 10 minutes     |
| Binding lifetime                                                          | 90 days        |
| Live bindings per verified installation                                   | 100            |
| Live bindings per device, across installations                            | 10             |
| Pending attempts, unverified and verified                                 | 2,000 each     |
| Pending attempts per verified installation                                | 20             |
| Requests without a valid capability or challenge, per source and endpoint | 600 per minute |
| Unverified starts per source                                              | 20 per 10 min  |
| Verified starts per installation                                          | 60 per 10 min  |
| Starts per device, counted separately for each verified installation      | 5 per 10 min   |
| Sends per binding                                                         | 120 per minute |
| Revocations per binding, and completions per attempt                      | 20 per minute  |

A source is an IPv4 address or an IPv6 /64.
An IPv6 /48 as a whole gets four times the allowance of one source.
Rate counts are in memory and reset when the process restarts.
Attempts, bindings, and quotas are durable.
An attempt is pending until it completes or expires.

### Left for deployment

- The source limit uses the peer address. Behind a reverse proxy, pass `newAuthority` a client address function that trusts only that proxy.
- Restoring an older copy of the store makes bindings revoked since that copy usable again. The step 6 runbook needs a way to revoke them again, or to start a new store and have every device re-enroll.
- Master key custody and rotation belong with provider credentials in step 6. Changing the master key today requires a new store and fresh enrollments.
- Connection limits and server timeouts belong to the step 6 listener.

## Provider compatibility findings

- **Payload fields matched.** The loopback providers received the production and sandbox APNs alert, the APNs badge clear to zero, the FCM alert with its channel and room tag, and the data-only room-read clear.
  The only JSON difference from the step 1 fixtures was lowercase Android priority, which the Firebase Admin Go SDK requires.
  The silent APNs enrollment challenge used `content-available: 1`, background push type, and priority 5 with no alert, badge, or sound.
  FCM enrollment was also data-only. [Step 1 fixtures](../tests/fixtures/mobile-push-delivery.json) · [Firebase Admin Go SDK AndroidConfig](https://pkg.go.dev/firebase.google.com/go/v4@v4.23.0/messaging#AndroidConfig)
- **Gorush loses structured verdicts.** A fake APNs `410 Unregistered` with `timestamp: 2456` left Gorush as an error string with no timestamp.
  The v1 response carried the exact millisecond value when the test supplied a structured verdict.
  Gorush's APNs and FCM send functions expose failure log entries with diagnostic strings in place of structured provider status and reason pairs.
  The adapter returns `provider_failure` for these ambiguous results, including confirmed invalid tokens it cannot distinguish safely from configuration or transient failures. [Gorush APNs send](https://github.com/appleboy/gorush/blob/v1.23.0/notify/notification_apns.go#L486-L565) · [Gorush FCM send](https://github.com/appleboy/gorush/blob/v1.23.0/notify/notification_fcm.go#L254-L346)
- **A provider retry can happen below Gorush.** Stalled APNs and FCM requests returned `temporary_failure` within the adapter deadline.
  The Firebase Admin Go SDK retries HTTP `503` responses and low-level network errors up to four times, for up to five attempts, even with Gorush retries disabled.
  The fake returned `503` on the first attempt and succeeded on the second.
  If the connection drops after FCM accepts a send, a retry can duplicate an alert or replay a read clear. [Firebase Admin SDK retry defaults](https://github.com/firebase/firebase-admin-go/blob/v4.23.0/internal/http_client.go#L70-L90)
- **Diagnostics stay inside the prototype.** The adapter discards both upstream log streams even at debug level and emits only enumerated gateway results.
  The tests inject synthetic tokens, credentials, routing data, and a challenge into provider errors and check that those values stay out of the response.

**Enablement is blocked on a separate provider PR.**
A provider patch or a shared Axon sender must preserve structured APNs and FCM verdicts, carry Apple's exact invalidation timestamp, and prevent ambiguous sends from being replayed.
Disable automatic FCM send retries for both HTTP `503` responses and network errors.
Read the raw integer from the APNs response and test a timestamp with nonzero milliseconds, such as `2456`.
apns2 v0.25.0 truncates that value to whole seconds during decoding. [apns2 timestamp decoder](https://github.com/sideshow/apns2/blob/v0.25.0/response.go#L150-L163)
The same provider fakes should then validate the structured outcomes through the v1 handler.
