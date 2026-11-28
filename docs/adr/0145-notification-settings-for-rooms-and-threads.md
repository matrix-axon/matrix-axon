# ADR 0145 — Notification settings for rooms and threads

**Status:** Proposed. Revisits [ADR 0096](0096-thread-replies-and-read-receipts.md)'s choice to keep `ThreadingSupport` disabled; builds on [ADR 0070](0070-server-derived-unread-counts.md) and [ADR 0113](0113-remote-push-for-suspended-mobile-clients.md).
Design issue [1298](https://github.com/matrix-axon/matrix-axon/issues/1298); the matrix-sdk 0.20.0 bump it waits on is issue [1266](https://github.com/matrix-axon/matrix-axon/issues/1266).

## Context

Axon has no way to mute a room.
Nor can a user say how a room's threads should notify.
Issue 1298 asks for both, including six thread behaviours:

1. never notify for thread posts;
2. always notify for thread posts;
3. watch a thread;
4. unwatch a thread;
5. notify for threads the user has participated in;
6. notify for threads where the user is mentioned.

### Every Axon notification already follows the push rules

Each notification surface in Axon takes its decision from matrix-sdk's push-rule evaluation, not from a rule of its own.

- **Badges** are matrix-sdk's client-side, receipt-derived `num_notifications` / `num_mentions` (ADR 0070, `UnreadCountsSnapshot::from_room` in `crates/axon-sync/src/engine.rs`).
  Those counters count events whose stored push actions notify.
  The SDK computes the actions locally, after decryption, from the account's `m.push_rules`.
- **Web toasts** post only when a room's count rises.
  `clients/web/src/services.ts` calls that count "the server's push-rule answer".
- **Mobile push** (ADR 0113) fires on the same rise, plus the event's own push-action class (`crates/axon-sync/src/push/message.rs`).

So a setting written as a push rule reaches every surface at once.
Element and any other client on the account follow it too.
A setting kept only in Axon would have to be re-applied on every one of those paths.
It would also make Axon's badges disagree with the homeserver's and with every other client's.

No `/v1/` route reads or writes push rules today.
The only account-data writes are `m.tag` (ADR 0103).
The engine keeps raw `m.push_rules` off the live bus on purpose (`account_data_type_is_live` in `engine.rs`).

### What Matrix provides

- **Room modes.**
  matrix-sdk's `NotificationSettings` maps push rules onto four modes: all messages, mentions and keywords only, mute, and "no rule of my own, use the default".
  It writes the rules as follows (`notification_settings/mod.rs`, unchanged in 0.20.0):
  - **Mute** is an `override` rule on the room with no actions.
  - **All messages** is a `room` rule that notifies.
  - **Mentions and keywords** is a `room` rule that does not notify.
  - It can also read and set the account defaults for group and one-to-one rooms, encrypted and not.
- **Thread replies are matchable with stable rules.**
  `event_property_is` on `content.m\.relates_to.rel_type == "m.thread"` selects them.
  The relation is cleartext even in an encrypted room, so the homeserver and the SDK both see it.
- **Thread subscriptions are [MSC4306](https://github.com/matrix-org/matrix-spec-proposals/pull/4306).**
  It adds:
  - per-thread subscribe and unsubscribe, held on the homeserver;
  - a `thread_subscription` push condition;
  - two default `underride` rules, evaluated before `.m.rule.message`:
    - `.io.element.msc4306.rule.unsubscribed_thread` matches an unsubscribed thread with no actions;
    - `.io.element.msc4306.rule.subscribed_thread` matches a subscribed one and notifies with sound;
  - **automatic** subscriptions.
    A client subscribes on the user's behalf when they post in, or are mentioned in, a thread, naming the event that caused it.
    The homeserver ignores an automatic subscription older than the user's last manual unsubscribe, so a client cannot resurrect a thread the user left.

  MSC4306 is unstable (`io.element.msc4306` prefix).
  Synapse supports it behind `experimental_features.msc4306_enabled`, which is being enabled on the production homeserver.
  matrix-sdk has `Room::subscribe_thread`, `subscribe_thread_if_needed`, `unsubscribe_thread` and `fetch_thread_subscription` in both 0.19.1 and 0.20.0, with unchanged signatures.
  `RoomListService` keeps the local subscription store current through the [MSC4308](https://github.com/matrix-org/matrix-spec-proposals/pull/4308) sliding-sync extension, once `Client::enabled_thread_subscriptions()` is true.
  Axon syncs through `RoomListService`.

### The SDK evaluates thread subscriptions only with threading support on

This is the constraint that shapes the thread half of this ADR.

`Client::enabled_thread_subscriptions()` returns `false` unless the client was built with `ThreadingSupport::Enabled { with_subscriptions: true }`.
The homeserver must also advertise `org.matrix.msc4306`.
When it is `false`, `Room::push_context` installs no `has_thread_subscription_fn`.
Ruma's `ThreadSubscriptionConditionData::applies` returns `false` for a missing function.
So **neither** MSC4306 rule ever matches.
Every thread reply falls through to `.m.rule.message`, and to Axon's counters it is an ordinary notifying message, whatever the user subscribed to.

Axon builds every client with the default `ThreadingSupport::Disabled`.
ADR 0096 kept it that way deliberately.
Enabling it makes the room's receipt counter skip every event with a thread root (`read_receipts.rs`, `RoomReadReceiptEventFilter`).
In 2026-09 the room list had nothing else to badge from, so a room whose only news was in a thread would have shown nothing.

matrix-sdk 0.20.0 changes the second half of that.
`EventCache::thread_info` (sdk PR [7034](https://github.com/matrix-org/matrix-rust-sdk/pull/7034)) is public, and `ThreadInfo` carries the thread's own `read_receipts`, with `num_notifications` and `num_mentions` scoped by threaded (MSC3771) receipts.
sdk PR [7478](https://github.com/matrix-org/matrix-rust-sdk/pull/7478) recomputes those counts when a back-pagination finds a receipt's target in the local store.
A room badge can therefore be assembled from the room's main-timeline count and the counts of its threads.
It does not need Axon to keep a read-position model of its own.

## Decision

**Notification settings are Matrix push rules and MSC4306 subscriptions, written by `axon-sync` and exposed through `/v1/`.
Room modes ship first, on the current SDK.
Thread settings follow the matrix-sdk 0.20.0 bump, and they require turning threading support on, which replaces part of ADR 0096.**

### 1. Room modes come straight from `NotificationSettings`

Axon exposes the SDK's four modes unchanged.
Wire names are `all`, `mentions_and_keywords`, `mute` and `default`.
`default` deletes the room's user-defined rules.
`axon-sync` calls `NotificationSettings` and never edits `m.push_rules` by hand for room modes, so Axon and Element read and write the same rule shapes.

- `GET /v1/accounts/{account_id}/rooms/{room_id}/notification-mode` returns `{ mode, effective_mode }`.
  `mode` is the user-defined mode or `default`.
  `effective_mode` is what applies after the account default for that kind of room.
- `PUT` on the same path takes `{ mode }` and returns the same shape.
- `RoomDto` gains `notification_mode` and `effective_notification_mode`, both additive.
  The room list can then show a muted or mentions-only indicator without a request per room.
- `GET` / `PUT /v1/accounts/{account_id}/notification-settings` read and set the account defaults.
  Those are the SDK's `get_default_room_notification_mode` / `set_default_room_notification_mode` for group and one-to-one rooms, encrypted or not.
- The engine subscribes to `NotificationSettings::subscribe_to_changes()` and fans out `notification_settings.changed { account_id }`.
  A change made in Element then reaches open clients.
  Raw `m.push_rules` stays off the live bus.
  The frame is a derived signal, and clients refetch what they display.

Nothing in the counting, toast or push paths changes.
They already follow the rules.

### 2. Thread replies get their own count, and threading support turns on

After the 0.20.0 bump, clients are built with `ThreadingSupport::Enabled { with_subscriptions: true }`.

- **The room badge becomes main plus threads.**
  `notification_count` and `highlight_count` on `RoomDto`, the `unread_counts.changed` frame and the push router's observations are the sum of:
  - the room's own counter, which now excludes thread replies;
  - the `ThreadInfo.read_receipts` counts of the room's threads.

  The breakdown is additive, as `thread_notification_count` and `thread_highlight_count`.
  Older clients and the TUI keep reading one number that still includes threads, so ADR 0096's room-list concern is met without a client change.
- **Receipts become thread-scoped.**
  A thread view sends an MSC3771 receipt for its thread, and the room view sends `main`.
  ADR 0096's gated extension of the unthreaded receipt over thread replies retires with this change.
  ADR 0096 § 2-§ 3 are superseded once this phase lands.
  This is the receipt shape Element already sends.
- **Without MSC4306 nothing else changes.**
  On a homeserver that does not advertise it, `enabled_thread_subscriptions()` is `false` and every thread reply notifies under the ordinary rules.
  The count assembly above works either way.

This phase must not start until a spike answers § Open questions 1-3.
It is the one change here that can break badges that work today.

### 3. Thread policy is a per-room setting written as Axon-owned rules

The six requested behaviours reduce to one per-room policy, a per-thread override and two account-wide triggers.

| Requested behaviour                     | Expressed as                                                                          |
| --------------------------------------- | ------------------------------------------------------------------------------------- |
| 1. Never notify for thread posts        | policy `none`                                                                         |
| 2. Always notify for thread posts       | policy `all`                                                                          |
| 3. / 4. Watch / unwatch a thread        | MSC4306 manual subscribe / unsubscribe                                                |
| 5. Threads the user has participated in | policy `watched` + auto-watch on reply                                                |
| 6. Threads where the user is mentioned  | policy `watched` (the mention itself) + auto-watch on mention (the rest of the thread) |

Policy `watched` is MSC4306's own model: only watched threads, and mentions, notify.
`default` writes no Axon rule.

`default` cannot simply be "MSC4306's defaults", because those defaults depend on the room mode.
A room set to all messages has a `room` rule that matches thread replies before either MSC4306 `underride` is reached.
Every thread in that room then notifies, subscribed or not.
A room left on the account default reaches the MSC4306 rules, and its unsubscribed threads stay silent.
Two rooms that both read "All messages" would behave differently.
So any policy other than `default` is written as `override` rules, which rank above `room` rules.
Each rule id starts with `org.matrixaxon.` so Axon can find its own rules and never touches anyone else's.

User-defined `override` rules, in this order:

1. The SDK's room-mute rule.
   It must stay first, because mute silences everything, a watched thread included.
   Axon inserts its rules after any mute rule (`after` on `PUT /pushrules`).
2. `org.matrixaxon.thread.watched`, which is global.
   It has a `thread_subscription { subscribed: true }` condition and actions `notify`, sound `default`.
   An explicit watch beats the room's policy and its mode.
3. `org.matrixaxon.thread.none.<room_id>`: `room_id`, plus `rel_type == m.thread`, with no actions.
   Mentions are silenced as well, because "never" means never.
4. `org.matrixaxon.thread.mention`, which is global.
   It copies `.m.rule.is_user_mention`'s condition with `rel_type == m.thread` and keeps its actions.
   Rule 5 would otherwise silence mentions, because user overrides rank above the server default the copy comes from.
5. `org.matrixaxon.thread.quiet.<room_id>`: `room_id`, plus `thread_subscription { subscribed: false }`, with no actions.
   This is policy `watched`.
6. `org.matrixaxon.thread.all.<room_id>`: `room_id`, plus `rel_type == m.thread`, with action `notify`.

Each room holds at most one of rules 3, 5 and 6.
Rules 2 and 4 exist only while some room needs them.

The room-mode routes in § 1 gain a `threads` field: `default`, `all`, `watched` or `none`.
Its effective value is reported alongside the mode.

### 4. Watching is MSC4306, and auto-watch is done by the server

- `PUT /v1/accounts/{account_id}/rooms/{room_id}/threads/{thread_root}/subscription` subscribes manually, and `DELETE` unsubscribes.
  `GET` returns `{ subscribed, automatic }`.
  Thread summaries on the API gain the same `subscription` field.
  A `thread_subscription.changed` frame is emitted from the SDK's subscription store, so a watch made in Element shows up.
- Auto-watch triggers are account-wide: `{ on_reply, on_mention }`.
  They are stored in account data as `org.matrixaxon.thread_auto_watch`, so they follow the account rather than the Axon instance.
  They are read and written through the `notification-settings` routes.
- `axon-sync` performs the automatic subscription on the live path with `subscribe_thread_if_needed(root, Some(event_id))`:
  - for every thread event from the account's own user, whichever client sent it;
  - for every decrypted thread event that mentions the user.

  MSC4306's ordering rule keeps this from undoing a later manual unwatch.
  No Axon client implements auto-watch.
- Every thread-subscription route answers `409` with `thread_subscriptions_unsupported` when `enabled_thread_subscriptions()` is `false` for that account.
  `AccountDto` gains `thread_subscriptions: bool`, so clients hide watch controls per account.
  Two accounts on different homeservers can differ.

### 5. Clients

- **Web.**
  - A Notifications section in Room Information (ADR 0133), next to the existing room settings (ADR 0100): mode and thread policy.
  - A muted or mentions-only glyph on the room-list row.
  - A quick mute reachable from the room list.
    The room list has no per-row menu today, so the web PR chooses the affordance.
  - Watch / Unwatch in the thread panel header.
  - Account defaults and auto-watch toggles in Settings, beside the existing message-notification controls.
- **TUI.**
  - `/notify all|mentions|mute|default`;
  - `/threads all|watched|none|default`;
  - `/watch` and `/unwatch` in a thread view;
  - the same muted glyph in the room list.
- `docs/client-parity.md` gains rows for room modes, thread policy and watching.

### 6. Delivery

Each phase lands as separate server, web and TUI PRs, per the one-silo rule:

1. **Room modes (§ 1).** Independent of the SDK bump and of MSC4306.
2. **Threading support and the count assembly (§ 2).** After issue 1266, and after the spike.
3. **Thread policy and watching (§ 3-§ 4).** After phase 2, behind the per-account capability.

## Consequences

- Mute and the other modes work everywhere the account is used, not only in Axon.
  A mode set in Element appears in Axon, and the reverse.
- Badges, toasts and mobile push need no new filtering code for any of this.
  The cost is that every setting must be expressible as a push rule, and § 3's rule list is the price of making thread policy deterministic.
- Axon starts writing push rules it owns.
  Another client's notification editor may show the `org.matrixaxon.*` rules as unfamiliar custom rules, or delete them.
  Axon treats the rules on the homeserver as the truth and recomputes the effective policy from them, so a deleted rule reads back as `default` rather than as a stale setting.
- Phase 2 retires the most intricate part of ADR 0096, the gated cross-thread receipt.
  In exchange it depends on matrix-sdk's per-thread receipt bookkeeping, which Axon has not exercised yet.
  The stuck-badge history (issues 207, 337, 1273) says to treat that dependency with suspicion and to test it on production data before shipping.
- MSC4306 can still change before it is merged.
  A rename of the unstable prefix or of the condition shape would have to be followed, both in the SDK and in Axon's rules.
  Rules 2 and 5 of § 3 are the only Axon rules that name the MSC4306 condition.

## Open questions

These must be answered, by reading the code or by testing against Synapse, before the phase that depends on them starts.

1. **(Phase 2)** Does the SDK maintain `ThreadInfo.read_receipts` for a thread whose thread event cache was never opened, from sync alone?
   If not, Axon needs a way to keep the active threads' caches warm, and that cost has to be measured on the production accounts.
2. **(Phase 2)** How do the per-thread counts treat a thread that has no threaded receipt at all?
   That is every thread read by a thread-unaware client, and every thread from before this change.
   An unthreaded receipt on the room should cover its replies; that needs confirming.
3. **(Phase 2)** Does the sum stay correct across limited syncs and the ADR 0140 gap filler, which insert events out of arrival order?
4. **(Phase 3)** Does Synapse evaluate a user-defined `override` with the MSC4306 `thread_subscription` condition, or only its own default rules?
   If only the defaults, Synapse would skip § 3's rules 2 and 5 when computing its own counts and pushes.
   Axon's counts would be unaffected, because the SDK evaluates them, but Element and the homeserver's pushers would disagree with Axon.
5. **(Phase 3)** Keyword (`content`) rules are evaluated after overrides, so rule 5 silences a keyword match in an unwatched thread.
   Copy keyword rules as rule 4 copies mentions, or accept and document it?
6. **(Phase 3)** Rule 2 outranks the server-default overrides that suppress `m.notice` messages.
   Edits and reactions carry their own `rel_type` and do not match.
   A bot's notices in a watched thread would therefore notify.
   Add a `msgtype` guard, or accept?

## Alternatives rejected

- **A client-side mute list** in `/v1/preferences` or per client.
  Remote push, which the server sends, and every other Matrix client would ignore it.
  Each Axon client would need its own filter.
- **Axon-side thread filtering over the SDK's counts.**
  Axon would subtract the events of unwatched threads itself.
  That is a second read-position model, which ADR 0070 exists to avoid, and it would drift from every other client.
- **Leaving threading support disabled and evaluating subscriptions in Axon.**
  The SDK computes push actions inside sync processing with its own `PushContext`, and Axon has no hook to supply the subscription lookup.
  Getting one would mean vendoring and patching `matrix-sdk` itself, not just `matrix-sdk-base`.
- **Relying on MSC4306's default rules with no Axon rules.**
  Thread behaviour would depend on whether the room has a `room` rule (§ 3).
  Watching a thread in a mentions-only room would do nothing, because that mode's `room` rule is reached before the `subscribed_thread` underride.

## Out of scope

- Editing keywords, sounds and other tweaks, and per-device notification preferences.
- Invite and call notifications.
- MSC4360 (the threads extension to sliding sync).
  Ruma 0.26 has it, but matrix-sdk 0.20.0 does not use it.
