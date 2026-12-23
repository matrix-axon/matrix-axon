# ADR 0152 — Set up and reset account encryption recovery

**Status** — Accepted.
Implements [MSC4153 Phase 3](https://github.com/matrix-axon/matrix-axon/issues/1067) from [ADR 0136](0136-exclude-insecure-devices-msc4153.md).

## Account operations

Axon can set up cross-signing and Secret Storage for its Matrix account, and explicitly reset an identity when the existing keys cannot be recovered.
The server implements the flows through matrix-sdk 0.21.0.
Clients can build on the additive REST API after the server contract settles.

Setup checks the current homeserver identity and default Secret Storage key.
It only creates a signing identity on positive absence and refuses to replace existing Secret Storage or take over a backup it cannot use.
An account with an existing identity can finish setting up recovery if this device already has the complete private cross-signing identity and is verified.
This also lets setup resume when the signing identity was uploaded before a failed backup or Secret Storage operation.
Use the SDK's uncommitted signing upload handle after establishing absence, so cancelling a first-time authorization leaves no locally committed new identity.

Reset starts with an explicit, single-use confirmation tied to the current master key.
It replaces cross-signing, discards the homeserver's existing Megolm backup versions, and replaces Secret Storage.
Other devices may need to verify again, and history whose only keys were in the deleted backup may be lost.
Use `Recovery::reset_identity` only from this confirmed path.
Version 0.21.0 performs the destructive steps after the signing upload succeeds, including when that upload requires user-interactive authentication.
This is the explicit reset exception to [ADR 0098](0098-originating-megolm-key-backup.md).
Recovery by key and ordinary backup enable keep their existing contracts.

## Authorization and flow lifetime

Use the existing Axon fresh-sign-in check for recovery mutations.
A flow belongs to an Axon account, the initiating credential session, and the installed Matrix client generation.
Taking or evicting that client drops its waiting step and SDK handle under the slot lock.
A password challenge accepts only a Matrix password for the account's own user ID.
An OAuth challenge returns the upstream approval URL, and the client resumes the flow after the user approves it in a browser.
Approval URLs must use HTTPS and have no embedded credentials.
An HTTP loopback homeserver can supply an HTTP loopback URL for a local deployment.
The server keeps the upstream session and SDK handle in memory.

Only one flow per account can wait for input.
Unsubmitted steps expire after five minutes and can be cancelled.
An attempt to start while a step is waiting gets a conflict with the remaining lifetime in `Retry-After`.
Completion consumes the step before contacting the homeserver.
The account lifecycle lock and installed-client lease serialize mutations against each other and against logout, deletion, backup enable, recovery import, and policy-driven client replacement.
An expired, cancelled, superseded, or consumed step cannot be replayed.
Preflight and backup preparation have independent deadlines.
Secret Storage preparation and default-key publication each have a 30-second deadline in the detached request task.
Preparation uploads the key description and encrypted secrets without changing the default key.
The final PUT has a 10-second transport deadline and disables SDK retries after transport errors or throttling.
SDK reset authorization reserves two minutes for approval polling and a separate allowance for the SDK to commit the identity and clean up the old backup.
Once a mutation is submitted, it can settle even if its HTTP caller disconnects.

## Recovery and delivery

Axon uses the SDK to ensure a usable backup and export the secrets under a new recovery key.
It returns the key as soon as the SDK publishes the default key, and sync updates the SDK's recovery observation.
If the final PUT fails or times out, Axon checks whether the homeserver selected this attempt's key.
It retries the read with a short backoff within a separate 30-second deadline.
Return the key in the successful response with `Cache-Control: no-store`.
There is no status call that can replay the key.
Axon does not store the plaintext password, approval URL or generated recovery key on disk or include them in logs or upstream error details.
If the SDK’s best-effort keys query leaves the device signature stale, Axon refreshes it before storing secrets.
For reset, the homeserver must report a different master key before Axon enables recovery.
Axon records the observed verification state before enabling recovery, and the verification watcher keeps that state current.

No transaction spans cross-signing, backup, Secret Storage and HTTP delivery.
Axon never resumes destructive work automatically after restart or an ambiguous failure.
Start setup again if Secret Storage still has no active key and the device holds the complete current identity.
If a key was published but its only response was lost, recover from a device that has the key or deliberately start a new reset.
If reset failed while the old recovery configuration was still present, inspect recovery from another device or explicitly authorize a new reset.
