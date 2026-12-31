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

## Amendment, 2026-12-30: backup coverage before a reset

A reset deletes every backup version, and Axon could not say what that would lose.
`GET /v1/accounts/{id}/backup/coverage` now compares those versions with the local crypto store, and `POST /v1/accounts/{id}/backup/import` brings in what Axon lacks.
Both are separate from the reset, which keeps its own confirmation.

**Which versions.**
The SDK deletes the current version repeatedly until none is left, so a reset also deletes older versions that were never removed.
The client-server API cannot list versions.
Synapse numbers an account's versions from 1, so Axon tries the numbers below the current one, up to 50, five at a time.
For other numbering, a failed read, or a longer history, the report sets `versions_complete` to `false` and its outcome cannot be `covered`.

**What counts as covered.**
Axon downloads a version whole and decrypts each entry with the backup key in its crypto store.
It checks that the decrypted session has the id it is filed under, then compares ratchets at the later of the two first message indexes.
A local copy covers the backed-up one if the ratchets match and it starts no later.
The comparison ignores recorded sender keys, which do not affect decryption and can differ between clients.
Without the backup's key, only the unencrypted session ids and indexes can be compared.
Those counts are returned as `metadata`, and the outcome is `uncertain` however well they match.
An entry that cannot be decrypted, parsed or matched, or that the homeserver counted without returning, is `unverified`.

**Scope and change.**
Each download sits between two reads of the version's metadata, and is repeated once if they differ.
The `revision` is a hash of every inspected version's number, count, etag, algorithm and `auth_data`.
`prepare_reset` accepts it as `backup_revision`.
Axon checks it at each step, last before the SDK call that can delete the backups, and answers `409 backup_changed` if it no longer matches.
It reads the current version last, because that is the only one clients upload keys to.
A busy account uploads keys often, so a client should expect this and read the coverage again.
If the backups cannot be read at that point, the answer is `502 backup_check_failed`, which also means nothing was reset.
The same answer is given for a report that itself missed a version because of a failed read, since the difference is then no evidence of a change.
Either answer ends the waiting step, and the client starts over with `prepare_reset`.
An approval in the browser usually outlasts that, because the homeserver keeps it for some minutes.

A key uploaded after the last check is still lost.
Matrix has no conditional deletion, and the SDK replaces the signing identity before it deletes the backups.
Checking again between those two steps would stop a reset halfway, with a new identity and the old backups.
With browser approval, the SDK can wait two minutes for the user, so a client should send `authenticate` only after they approve.

The revision is optional, because an account whose backup cannot be read must still be able to reset.

**Import.**
Import uses the SDK's per-room backup download, which keeps the better copy of each session and retries the room's undecrypted events.
It works only for the version stored next to this device's backup key.
Axon then compares the same downloaded contents again, so `imported` and `failed` describe what the crypto store holds and not what the SDK reported.
The SDK discards a backed-up copy whose recorded sender or signing keys differ from the local ones.
Such a key is reported as `narrower`, but not as importable.
Import holds the account lifecycle lock, so a reset cannot delete the backup during it.
Logout, deletion, a client restart and shutdown end the import instead of waiting for it.
Each room's keys are stored at once, so what was imported by then stays.
It needs an ordinary bearer, like recovery by key and manual re-decryption, because it changes no credential and nothing on the homeserver.

**Limits.**
One check or import runs at a time in the process.
A check downloads at most 128 MiB of key data, counting downloads it has to discard, and takes at most two minutes after connecting.
A version past either limit is reported as not compared, so `too_large` can describe a small version that follows large ones.
The homeserver returns a version's keys in one unpaged response, so there is no cheaper complete read.

The report describes the backups it inspected.
Other devices and key exports may hold more copies, and Axon does not estimate which messages a lost key would affect.

## Amendment, 2026-12-30: approval given to the wrong account

With delegated authentication, the approval is an action on the authorization server's account page.
It applies to whichever account that browser is signed in as.
Matrix Authentication Service (MAS) does not show that account on its reset page, and the approval URL from Synapse does not say which account the reset is for.
A user with several accounts can therefore approve the wrong one, and the homeserver goes on refusing the upload for the right one.

Axon cannot see which account the browser is signed in as.
MAS accepts a login hint on that URL, but ignores it when the browser already has a session, which is the case that matters.
The only evidence is the homeserver's answer: once the user says they approved, a refused upload means that this account has no approval.

- Clients name the account before the user opens the approval page.
- If `authenticate` does not settle promptly after an approval, clients say that the approval may have gone to another account. They keep the link available, because Axon polls for two minutes and a correct approval still completes the step.
- When that wait ends, Axon reads the account's master key again. If it has not changed, the answer is `403 approval_not_received`, which means nothing was changed. If it has changed or cannot be read for any reason, the outcome stays ambiguous, because the SDK's deadline can cut off an upload that the homeserver accepted.
- That code applies only to a browser approval. If a password step runs out of time, the outcome stays ambiguous.

Two limits remain.
The SDK's client retries throttling and server errors during the same wait, so a homeserver that keeps failing the upload is also reported as a missing approval.
The homeserver can also accept a cut-off upload just after Axon reads the key, and the user is then told that nothing was changed.
A new reset recovers from that, because it starts from the identity that is current then.
