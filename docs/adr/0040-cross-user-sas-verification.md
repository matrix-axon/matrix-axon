# ADR 0040 — Cross-user SAS verification

## Status

Accepted. **Supersedes the "Self-verification only" decision of ADR 0027 §2**, and
absorbs the abandoned ADR 0035 (incoming room-based verification), whose
implementation was cut from PR 119 for blast radius.

**Amended (#1384):** Axon no longer joins an invite to receive a verification
request. See [Amendment: the user accepts the invite](#amendment-the-user-accepts-the-invite),
which replaces the parts of §2 about joining and leaving.

**Amended (#306):** §4's "accept by default" no longer holds.
An incoming request waits until the user accepts it in a client, like any other
([ADR 0027, amendment](0027-interactive-sas-verification-boundary-and-contract.md#amendment-the-user-accepts-the-request)).
A client that hides requests from other users must not cancel them, because the user may want to accept on another device.

## Context

ADR 0027 (§2) scoped interactive SAS verification to **self-verification only**: axon
verifies the user's *own* devices, and the incoming to-device listener cancels anything
that is not `is_self_verification()`. Verifying *another* user was explicitly out of
scope.

We now want **cross-user verification** in both directions:

- **Sender** — the user runs `/verify @bob:hs` and axon initiates a verification of
  another user's identity.
- **Receiver** — another user (e.g. from Element Web) initiates a verification of the
  axon user, and axon can complete it.

An implementation landed once on branch `tui-sas-verification` (commit `7e005f5`,
recorded by the now-superseded ADR 0035) and was abandoned from PR 119. The SAS *driver*
logic there was generic and correct; what made it unmergeable was its **transport**: it
blanket-accepted *every* pending room invitation and explicitly subscribed *all*
~300–400 DM rooms into the sliding-sync window. That produced a ~700 KB sync request body
that caused the homeserver to return **zero** timeline events to *every* room — a
whole-account regression. This ADR keeps the driver model and replaces the transport.

### Two load-bearing facts

1. **Cross-user verification is room-based.** Per the Matrix spec (MSC2241), verifying
   another user travels as an `m.room.message` event with
   `msgtype: m.key.verification.request` in a shared DM room — *not* as a to-device
   message. The existing to-device handler `on_incoming_request`
   (`crates/axon-sync/src/verification.rs`) and its `is_self_verification()` guard are
   therefore the wrong lever; a cross-user request never arrives there. Receiving
   cross-user verification requires a **room-event** handler.

2. **The trust outcome is already wired.** `crates/axon-sync/src/trust.rs` already reads
   `get_user_identity(sender).is_verified()` and renders it as the per-message
   `✓ / ⚠ / ?` sender-trust glyph (ADR 0031). When a cross-user SAS completes, the SDK
   signs the peer's master key with our user-signing key and `identity.is_verified()`
   flips to `true` on its own. **No trust-persistence work is required** — verifying a
   user updates the glyph for free.

## Decision

### 1. Add cross-user verification; keep the self-verification fast path

Cross-user is added *alongside* self-verification, not by relaxing the to-device guard.

- The to-device handler `on_incoming_request` keeps its `is_self_verification()` guard:
  self-verification stays a clean, room-free path.
- A new room-event handler `on_incoming_room_request` handles `m.room.message` /
  `m.key.verification.request`. For a cross-user sender (`ev.sender != our user_id`) the
  SDK stores the request normally and `get_verification_request()` returns `Some`; the
  handler hands it to the existing `drive_request`, which waits for the user to accept it
  (see the #306 amendment above). A self-verification-by-room
  fallback is also supported for clients (e.g. Element) that send self-verification as a
  room event — the SDK's `event_sent_from_us` guard drops those, so the handler responds
  with an outgoing to-device request to the sending device (the workaround documented in
  the superseded ADR 0035). The two handlers share one `VerificationListenerCtx`, with a
  `handled_room_events` set for room-event dedup.
  A request whose `to` is another user is ignored, whoever sent it: when our user verifies
  someone from another client, answering would start a second verification with that client.
- The sender path (`VerificationEngine::start`) is generalized to accept a target
  *user* as well as a target *device*. A user target initiates via the SDK user-identity
  API (`get_user_identity(user)` → `request_verification_with_methods(sas_only())`),
  which creates/uses a DM room and sends the room event. The SAS-only method
  advertisement (ADR 0027) is unchanged — QR stays out of scope.

### 2. Transport: scoped, on-demand room subscription

The blast radius that sank the prior attempt was subscribing the *whole* DM list. We
subscribe **only the single room backing an active verification**, and tear it down when
the flow ends.

- When axon initiates a cross-user flow, or the user accepts a DM invite, the
  verification layer asks the sync engine to **`subscribe_to_rooms` for exactly that one
  room** so its timeline events are delivered regardless of the room's rank in the
  selective sliding-sync window.
- When the flow reaches a terminal state (done / cancelled / expired), the engine
  **unsubscribes** that room.
- The set of explicitly-subscribed rooms is therefore bounded by the number of
  *concurrently active* verifications (normally 0–1), never the DM count. The rejected
  "subscribe all DMs" approach is not reintroduced.

For an *incoming* request we cannot read event content before joining the room, and only
the user joins it. See the amendment below.

### 3. Flow model carries the peer user id

`FlowEntry` / `FlowState` (axon-sync), `FlowSummary` and the `start` port (axon-api), the
`VerificationFrame` bus type (axon-core) and its WS payload (axon-api), and the HTTP
`StartVerifyRequest` / `FlowDto` all gain a `target_user_id` / `user_id` field. The peer
user id already exists at the source (`ev.sender`, and the SDK request object) and was
simply discarded; threading it through lets a client show *who* it is verifying and lets
`POST .../verify` name a user target. The registry key stays `(account_id, flow_id)` —
the flow/transaction id is still unique per account.

### 4. Responder authorization: accept by default, client-gated

**Amended (#306):** the user accepts each request, and hiding one leaves it open instead of cancelling it.
The TUI's setting is named `accept_incoming_verification`.
The rest of this section is the original decision.

Incoming cross-user requests are accepted from **any** user by default. The user still
compares the emoji and presses confirm, so an unsolicited request can only *open a modal*
that the user can decline — it cannot complete a verification on its own. There is no
server-side allowlist.

Users who do not want unsolicited inbound requests suppress them **at the client**. The
TUI gains a config flag (`verification.accept_incoming_user_requests`, default `true`);
when `false`, an incoming *cross-user* `verification.requested` frame is not surfaced and
the client immediately cancels the flow via the existing `cancel` verb. Self-verification
(own-device) requests are never gated by this flag. The server keeps registering and
emitting the `requested` frame regardless — the client is the gate. We revisit a
server-side policy only if abuse surfaces.

## Amendment: the user accepts the invite

§2 first said that the engine joins an invite that looks like a verification DM, and leaves
again if no request arrives.
The implementation joined every direct invite from a user the account shared any joined room with, and never left (#1384).
Anyone in a large public room could thus put the account into a DM, and the inviter saw the invite as accepted.

**Axon never joins a room on its own to look for a verification request.**
The invite stays in `room_invites` (ADR 0091) until the user accepts or declines it, in Axon or in any other client.

When a pending DM invite turns into a joined room, the invite watcher (`watch_invites`) makes the room a candidate:
it is explicitly subscribed for 90 seconds, or for as long as a flow is active in it.
Without that, a DM outside the sliding-sync window delivers no timeline events, so the request would never reach the handler.
The trigger is the membership change and not the join route, so accepting in another client works too.

This is the behaviour the sources point to:

- The spec has the receiving client prompt the user, and says nothing about joining for them.
  MSC2241 has the requester create the DM when there is none.
- Element Web shows an ordinary invite, and the verification prompt after the user accepts it.

Alternatives we rejected:

- **A narrower gate**, such as an existing DM or a small shared room.
  It still joins without the user's consent, only for fewer inviters.
- **Joining only on evidence of a request.**
  A request to another user is a room event, so there is nothing to see before the join.
- **Joining, then leaving on a timeout**, as §2 first said.
  The inviter still sees a join, and the leave uses up an invite that may have been a real one.

What this costs:

- The first verification from a user without a DM takes one more step, and nothing in the invite says that it is about verification.
- The SDK drops a request older than 10 minutes.
  If the user accepts later than that, the peer has to ask again.
- An invite that was accepted elsewhere before Axon ever saw it is an ordinary joined DM, and gets no subscription.

## Consequences

- ADR 0027 §2's "self-verification only" is superseded; the rest of ADR 0027 (crate
  boundary, HTTP-only operations contract, SAS-only methods, read-on-reconnect, pre-7b
  threat posture) still holds. ADR 0035 is superseded by this ADR.
- Cross-user verification is delivered in phased, one-silo-per-PR changes: the wire model
  (axon-core + axon-api), the engine (axon-sync room transport + flow), and the TUI
  (`/verify @user`, user-aware modal, the inbound-acceptance config flag).
- Trust display needs no change — a completed cross-user verification flips the existing
  sender-trust glyph automatically (fact 2 above).
- The same pre-7b threat posture as ADR 0027 §3 applies: until the bearer gate lands the
  trust-bearing verbs are loopback-bound and the read/live surface is open.
