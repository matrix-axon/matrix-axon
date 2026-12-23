# Private mobile push gateway prototype

This Go module exercises [ADR 0151 step 2](../docs/adr/0151-hosted-mobile-push-gateway.md) with unmodified [Gorush v1.23.0](https://github.com/appleboy/gorush/releases/tag/v1.23.0).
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

| Outcome                 | Meaning                                                                        |
| ----------------------- | ------------------------------------------------------------------------------ |
| `accepted`              | The provider accepted the push.                                                |
| `invalid_target`        | The provider definitively rejected the device token.                           |
| `apns_unregistered`     | APNs returned 410 with reason `Unregistered`.                                  |
| `binding_unavailable`   | The resolver could not authorize a current binding.                            |
| `temporary_failure`     | Delivery timed out or the provider reported a transient failure or rate limit. |
| `configuration_failure` | The provider or operation configuration could not deliver the push.            |
| `provider_failure`      | The available evidence could not safely classify the provider result.          |

The table describes the target contract.
The Gorush prototype returns `temporary_failure` when the send context is canceled or its deadline expires.
A provider rate limit, server error, or connection failure that ends before the context is done returns `provider_failure`.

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
