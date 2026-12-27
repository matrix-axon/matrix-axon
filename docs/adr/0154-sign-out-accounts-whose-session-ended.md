# ADR 0154 — Sign out accounts whose homeserver ended the session

**Status** — Accepted.
Supersedes the recovery decision in [ADR 0010](0010-access-token-lifecycle.md).
Builds the "internal token failure" transition that [ADR 0022](0022-account-lifecycle-state-machine.md) names.
Server part of [issue 766](https://github.com/matrix-axon/matrix-axon/issues/766).

## Context

A homeserver can end Axon's session: someone signs the device out from another client, an admin deletes it, or the authentication service forgets it.
Only a new sign-in fixes that, and Axon neither noticed nor said so.

- **An OAuth account never stopped asking.**
  matrix-sdk reports a refused token refresh as a lost connection.
  Its offline mode asks `/versions`, gets an answer, resumes sync, and is refused again, about ten times a second for as long as Axon runs.
- **A password account restarted forever**, with the supervisor's backoff of up to a minute.
- **The user could not repair it.**
  The account stayed `active`, and signing in to an `active` account does nothing or is refused.
  They had to log out first, and nothing told them to.

ADR 0010 planned to log in again with the provisioned credential.
Axon has not stored one since ADR 0024, so the user has to act.

## Decision

**When the homeserver ends an account's session, Axon signs the account out, records why, and tells its clients.**

### Detection

matrix-sdk broadcasts `SessionChange::UnknownToken` when a request is refused with `M_UNKNOWN_TOKEN`, and when a token refresh is refused rather than merely failing.
The supervised task listens for it on every account, whatever its kind of session.

1. The first refusal ends the run.
   That stops the requests, whatever the next step finds.
2. After five seconds, with sync stopped, Axon asks `whoami` once more.
   Signing out costs the user a new device, so one refusal is not enough: a homeserver can give a wrong answer while it restarts.
3. Only a second refusal counts.
   If the homeserver accepts the session, fails, or does not answer within 15 seconds, the account stays signed in and the supervisor retries with its usual backoff.

One case is left out on purpose: the homeserver refuses the access token, but the authorization server keeps issuing new ones.
matrix-sdk does not report that as a refused session, and the authorization server says that the session is still there, so a new sign-in might not help.
The account stays signed in, and the bound on the offline loop below limits how often Axon tries.

The writer that stores rotated OAuth tokens runs until step 3 is over, because `whoami` may refresh the token.
Every run of an OAuth account also waits for a refresh that is still in progress before that writer stops.
matrix-sdk refreshes in a task of its own, so the server may already have replaced a token that Axon still has stored, and may end the session when it sees the old one.
The wait lasts as long as the SDK allows the request, or five seconds once a logout or a shutdown is waiting.

### Signing out

The account becomes `deactivated`, as after a logout, and keeps its rooms, messages and settings.
The steps are those of a logout, except that Axon does not ask the homeserver to end the session or wait for pending media sends to come back through sync.
As after a logout, signing in again reactivates the same account on a new Matrix device, which has to be verified again.

A separate task does this, because a sign-out waits for the supervised task to stop.
The report carries that task's cancellation token, and the sign-out checks it while holding the account's identity lock.
A logout or a new sign-in cancels the token first, so a late report cannot end a newer session.
A report that is lost, or a sign-out that fails, is repeated after the supervisor's next attempt or after a restart.

### What clients see

- `session_rejected_at` on the account DTO is the time of the sign-out, or null.
  It is set only by this path, and cleared when the account is signed in again.
  It is always present; if it is absent, the server is older than this ADR.
- `account.state_changed` on `/v1/ws` carries `state` and `session_rejected_at`.
  It is sent for every change of lifecycle state, including login, logout and deletion, because a client in another window has the same need for those.
  Clients should read the accounts again when it arrives, and on reconnecting.

A client should show the reason somewhere the user will see it without looking.
A signed-out account's rooms leave the room list, so without a message they just disappear.

### Bounding the offline loop

The loop above does not need an ended session.
If the authentication service is down while the homeserver is up, every refresh fails, and offline mode retries without a pause.
A stub homeserver took about a thousand requests a second.
So a run that goes offline five times in ten seconds ends, and the supervisor's backoff takes over.
In a real outage the account goes offline once and stays there, which is not affected.

## Alternatives rejected

**Stop syncing but leave the account `active`.**
Every sign-in path treats `active` as "nothing to do", and each would need an exception.
`deactivated` already means what is needed.

**Add a fourth lifecycle state.**
It would behave exactly like `deactivated` everywhere except in the message shown.
A nullable timestamp carries that without touching each match on the state.

**Sign out on the first refusal.**
Simpler, but one wrong answer from a homeserver would cost the user their device and its verification.

**Turn offline mode off.**
It is what makes a real outage quiet: one `/versions` request every so often in place of a full restart.

## Consequences

- Requests stop at the first refusal, apart from the one that confirms it. The account is signed out a few seconds later.
- A refused session at startup is handled the same way.
- Axon still does not know *why* the homeserver ended a session. The log line names the device, so the cause can be looked up there.
- A phone whose app is suspended learns of the sign-out when it is next opened. No push is sent for it.
