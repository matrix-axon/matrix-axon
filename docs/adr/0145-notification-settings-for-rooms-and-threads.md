# ADR 0145 — Notification settings for rooms and threads

**Status:** Proposed. Revisits [ADR 0096](0096-thread-replies-and-read-receipts.md)'s choice to keep `ThreadingSupport` disabled; builds on [ADR 0070](0070-server-derived-unread-counts.md) and [ADR 0113](0113-remote-push-for-suspended-mobile-clients.md).
Design issue [1298](https://github.com/matrix-axon/matrix-axon/issues/1298); the matrix-sdk 0.20.0 bump it waits on is issue [1266](https://github.com/matrix-axon/matrix-axon/issues/1266).

## Context

Axon has no way to mute a room.
Nor can a user say how a room's threads should notify.
Issue 1298 asks for both, including six thread behaviors:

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
The account-data writes that do exist are:
- `m.tag`, through the tag routes (ADR 0103);
- the private `m.fully_read` marker, on the read-markers request (ADR 0067);
- global `m.direct`, when a direct room is created.

The engine keeps raw `m.push_rules` off the live bus on purpose.
`account_data_type_is_live` in `engine.rs` lets only `m.tag` and `m.direct` through.

### What Matrix provides

- **Room modes.**
  matrix-sdk's `NotificationSettings` maps push rules onto four room modes: all messages, mentions and keywords only, mute, and "no rule of my own, use the default".
  It writes the rules as follows (`notification_settings/mod.rs`, unchanged in 0.20.0):
  - **Mute** is an `override` rule with an `event_match` condition on `room_id` and no actions.
  - **All messages** is a `room` rule that notifies.
  - **Mentions and keywords** is a `room` rule that does not notify.

  The account defaults are four `underride` rules: group or one-to-one rooms, each encrypted or not.
  Each holds one of only two modes, all messages or mentions and keywords.
  `set_default_room_notification_mode` writes every other mode as "no actions", so a default of mute cannot be stored.
- **The SDK finds a room's rules by one exact shape.**
  Several helpers in `notification_settings/rules.rs` look in `override` and `underride` rules for either an `event_match` condition on `room_id` whose pattern is byte-for-byte the room ID, or a `rule_id` equal to the room ID:
  - `get_user_defined_room_notification_mode` (it reports any such no-action `override` as mute);
  - `get_custom_rules_for_room` (whose results `set_room_notification_mode` and `delete_user_defined_room_rules` delete);
  - `get_rooms_with_user_defined_rules`.

  A rule whose pattern is a glob that matches the room, rather than the room ID itself, is invisible to the first two.
  `get_rooms_with_user_defined_rules` returns any `room_id` pattern as though it were a room ID.
  Axon does not call it.
- **Ruma takes `room_id` from the room, not from the event.**
  For `event_match` only, `check_event_match` (`ruma-common`'s `push/condition.rs`, 0.20.2 and 0.21.0) reads `room_id` from the `PushConditionRoomCtx`.
  `event_property_is` has no such case and reads the event JSON.
  Synced events carry no `room_id`, from both `/v3/sync` and simplified sliding sync, while `/messages` events do (verified against Synapse).
  So in the SDK, an `event_property_is` condition on `room_id` never matches a synced event, and synced events are what feed badges, toasts and push.
  It does match a backfilled one.
- **Thread replies are matchable with stable rules.**
  `event_property_is` on `content.m\.relates_to.rel_type == "m.thread"` selects them.
  The relation is cleartext even in an encrypted room, so the homeserver and the SDK both see it.
  An `m.mentions` block is not: in an encrypted room it is inside the Megolm payload, so only the SDK can match it.
- **Thread subscriptions are [MSC4306](https://github.com/matrix-org/matrix-spec-proposals/pull/4306).**
  It adds:
  - per-thread subscribe and unsubscribe, held on the homeserver;
  - a `thread_subscription` push condition;
  - a new rule kind, `postcontent`, evaluated after `content` (keyword) rules and before `room` rules.
    It holds two server-default rules:
    - `.io.element.msc4306.rule.unsubscribed_thread` matches an unsubscribed thread with no actions;
    - `.io.element.msc4306.rule.subscribed_thread` matches a subscribed one and notifies with sound;
  - **automatic** subscriptions.
    A client subscribes on the user's behalf, naming the event that caused it.
    The homeserver refuses an automatic subscription older than the user's last manual unsubscribe.

  It also prescribes two client behaviors (proposal text as of 2026-07-15):
  - **Subscribe when sending in a thread.**
    The client SHOULD make a *manual* subscription when the user sends a message in a thread, concurrently with the send.
    It MUST do so only for messages that client sends, at the time it sends them, never for existing messages or messages from other devices.
    It MAY let the user turn this off.
  - **Subscribe on mention.**
    The client makes an *automatic* subscription, naming the event as the cause, when another user mentions the user in a thread.
    It skips this when the sender is banned or ignored.
    A "mention" here is any event for which the push rules produce `notify`, so keyword matches and `@room` count.
    The MSC orders `.unsubscribed_thread` before `room` rules so that, among other things, an all-messages room does not cause a subscription to every thread.

  MSC4306 is unstable (`io.element.msc4306` prefix).
  Synapse supports it behind `experimental_features.msc4306_enabled`, which is being enabled on the production homeserver.
  matrix-sdk has `Room::subscribe_thread`, `subscribe_thread_if_needed`, `unsubscribe_thread` and `fetch_thread_subscription` in both 0.19.1 and 0.20.0, with unchanged signatures.
  Ruma evaluates `postcontent` in the same position as Synapse does (`RulesetIter` in `ruma-common`'s `push/iter.rs`).
  `RoomListService` keeps the local subscription store current through the [MSC4308](https://github.com/matrix-org/matrix-spec-proposals/pull/4308) sliding-sync extension, once `Client::enabled_thread_subscriptions()` is true.
  Axon syncs through `RoomListService`.

### Verified against Synapse

These were tested against a throwaway `matrixdotorg/synapse:v1.163.0` with `msc4306_enabled`, using two local users.
Each row is that Synapse's own `/notifications` answer.

| Setup                                                                       | Result                                                     |
| --------------------------------------------------------------------------- | ---------------------------------------------------------- |
| No room rule, unsubscribed thread                                           | silent; subscribed thread notifies                         |
| Mentions-and-keywords `room` rule, subscribed thread                        | **notifies**: `postcontent` outranks `room` rules          |
| All-messages `room` rule, unsubscribed thread                               | **silent**, for the same reason                            |
| Keyword (`content`) rule, unsubscribed thread                               | notifies: `content` outranks `postcontent`                 |
| `m.mentions` of the user, unsubscribed thread                               | notifies: `.m.rule.is_user_mention` is an `override`       |
| `m.notice` in a subscribed thread                                           | silent: `.m.rule.suppress_notices` is an `override`        |
| User `override` with a `thread_subscription` condition                      | accepted and evaluated                                     |
| User `override` naming its room by `event_match` on `room_id`, with `?` in place of the leading `!` | accepted and evaluated, and scoped to that room |
| User-defined `postcontent` rule                                             | **refused**: `user-defined rules using postcontent are not accepted` |
| Automatic subscription caused by an event older than a manual unsubscribe   | `409` `IO.ELEMENT.MSC4306.M_CONFLICTING_UNSUBSCRIPTION`    |
| `override` written with neither `before` nor `after`, new or re-`PUT`        | placed **first** among the user overrides                  |
| `override` written with `after` another user rule                           | placed directly below it                                   |
| Thread-`all` `override` for a room, then an SDK-shaped mute written unpositioned | silent: the mute lands above it                        |
| SDK-shaped mute, then a thread-`all` `override` written unpositioned        | **notifies**: the thread rule lands above the mute         |
| Thread-`all` `override` with `thread_subscription { subscribed: false }`, mentions-only room | unwatched reply notifies; watched reply notifies through `.subscribed_thread`; main-timeline message silent |

So MSC4306's defaults already give one consistent thread behavior whatever the room's mode.
A user's own rules can only sit above them (`override`) or below them (`underride`).

The SDK side was checked with a scratch program against `ruma-common` 0.20.2, the version Axon builds with.
It ran one thread reply through `Ruleset::get_match` in two shapes, as synced (no `room_id`) and as `/messages` returns it:

| Room condition on a no-action `override`        | Synced shape                    | `/messages` shape |
| ----------------------------------------------- | ------------------------------- | ----------------- |
| `event_property_is`, exact room ID              | **no match** (`.m.rule.message`) | match            |
| `event_match`, exact room ID                    | match                           | match             |
| `event_match`, `?` glob of the room ID          | match                           | match             |
| `event_match`, `?` glob of another room's ID    | no match                        | no match          |

### The SDK honors thread subscriptions only with threading support on

`Client::enabled_thread_subscriptions()` returns `false` unless the client was built with `ThreadingSupport::Enabled { with_subscriptions: true }`.
The homeserver must also advertise `org.matrix.msc4306`.
When it is `false`, `Room::push_context` installs no `has_thread_subscription_fn`.
Ruma's `ThreadSubscriptionConditionData::applies` returns `false` for a missing function.
So **neither** MSC4306 rule ever matches in the SDK.
Every thread reply falls through to the `room` and `underride` rules, and to Axon's counters it is an ordinary notifying message, whatever the user subscribed to.
That would also disagree with Synapse, which does evaluate the rules.

Turning the flag on has two further effects.

1. **The room counter drops thread replies.**
   `RoomReadReceiptEventFilter` (`event_cache/caches/read_receipts.rs`) skips every event with a thread root once threading support is on.
   ADR 0096 kept the flag off for exactly this reason, because the room list had nothing else to badge from.
   matrix-sdk 0.20.0 provides that something else.
   `EventCache::thread_info` (sdk PR [7034](https://github.com/matrix-org/matrix-rust-sdk/pull/7034)) is public, and `ThreadInfo` carries the thread's own `read_receipts`, with `num_notifications` and `num_mentions`.
   But `ThreadReadReceiptEventFilter::receipt_thread_matches` admits only `ReceiptThread::Thread` for that root, in 0.19.1 and in 0.20.0.
   An unthreaded receipt never clears a thread's count.
   The Matrix spec says the opposite: an unthreaded receipt is "a read-up-to receipt regardless of threads", and its worked example marks thread events read with one (client-server API, Receipts, "Threaded read receipts").
   Today `POST …/read` (`ReadReceiptRequest`) carries only an `event_id`, and `Gateway::send_read_receipt` sends an unthreaded receipt.
2. **The SDK starts subscribing to threads by itself.**
   In 0.20.0, `EventCache` spawns `thread_subscriber_task` (`event_cache/tasks.rs`) whenever `enabled_thread_subscriptions()` is true, and nothing turns it off.
   For each new event in a thread's linked chunk, it computes push actions with the subscription conditions forced off.
   If any action notifies, it calls `subscribe_thread_if_needed` with that event as the automatic cause.
   Its comment says it is looking for mentions, and its `should_notify` test is the MSC's own definition of one.
   What departs from the MSC is forcing the subscription conditions off.
   With them off, `.unsubscribed_thread` never matches, so in a room where an ordinary message notifies, every thread reply qualifies.
   It also subscribes when the user sends an in-thread event through `RoomSendQueue`, but automatically, with the sent event as the cause, where the MSC asks for a manual subscription.
   Axon sends with `Room::send_raw`, not the send queue, and Ruma never computes notifying actions for the user's own events (`Ruleset::get_match` returns no rule for an event whose `sender` is the user).
   So this subscriber never fires for the user's own replies through Axon.

## Decision

**Notification settings are Matrix push rules and MSC4306 subscriptions, written by `axon-sync` and exposed through `/v1/`.
Room modes ship first, on the current SDK.
Thread settings follow the matrix-sdk 0.20.0 bump.
They require turning threading support on, which replaces most of ADR 0096, and they are blocked until thread counts honor unthreaded receipts.**

### 1. Room modes come straight from `NotificationSettings`

Axon exposes the SDK's room modes unchanged.
Wire names are `all`, `mentions_and_keywords`, `mute` and `default`.
`default` deletes the room's user-defined rules.
`axon-sync` calls `NotificationSettings` and never edits `m.push_rules` by hand for room modes, so Axon and Element read and write the same rule shapes.

- `GET /v1/accounts/{account_id}/rooms/{room_id}/notification-mode` returns `{ mode, effective_mode }`.
  `mode` is the user-defined mode or `default`.
  `effective_mode` is `mute`, `all` or `mentions_and_keywords`.
  For a room on `default`, it is the account default for that room's kind (group or one-to-one, encrypted or not), from `get_default_room_notification_mode`.
- `PUT` on the same path takes `{ mode }` and returns the same shape.
- `RoomDto` gains `notification_mode` and `effective_notification_mode`, both additive.
  The room list can then show a muted or mentions-only indicator without a request per room.
  The sync engine stores them per room in `room_notification_modes`, so a room-list delta ([ADR 0134](0134-incremental-room-list-reads.md)) carries a change.
  Both are `null` until the engine has captured the room.
  `effective_notification_mode` is also `null` for a room on `default` while Axon does not know whether the room is encrypted and the account's defaults differ on that.
  The list never asks the homeserver, which could cost one request per room; the route above does.
- `GET` / `PUT /v1/accounts/{account_id}/notification-settings` read and set the account defaults:

  ```json
  {
    "defaults": {
      "group": { "encrypted": "all", "unencrypted": "all" },
      "one_to_one": { "encrypted": "all", "unencrypted": "all" }
    },
    "all_disabled": false
  }
  ```

  Each value is `all` or `mentions_and_keywords`, the only two modes the SDK can store as a default.
  `mute` and `default` are `400`.
  Mention and keyword rules rank above the defaults and apply to the whole account, so no default can silence them.
- The same route reads and sets `all_disabled`, the `.m.rule.master` push rule.
  While it is on nothing notifies, whatever the defaults and room modes say, and new messages raise no notification or mention counts.
  Room modes and `effective_mode` still report the settings that apply once it is off.
- The same route lists the account's `keywords`, and `PUT` takes `add_keyword` or `remove_keyword`, one keyword at a time (issue [1598](https://github.com/matrix-axon/matrix-axon/issues/1598)).
  - A keyword is an enabled user-defined `content` rule with a `notify` action.
    It notifies in every room that is not muted, and does not while `all_disabled` is on.
  - One change at a time means a client holding a stale list cannot drop a keyword another client added.
  - Both are body fields rather than a `…/keywords/{keyword}` path, because Axon and reverse proxies log request paths, and a user's keywords are private.
    Axon's own logs and error messages leave the keyword out.
    matrix-sdk logs the URL of a failed request, which ends in the keyword, so the vendored SDK is patched to leave it out too.
  - An added keyword is trimmed and has at most 100 characters.
    A control character, a leading `.`, `/` and `\` are refused: the SDK uses the keyword as the rule id, and Ruma refuses the last three there.
  - `*` and `?` are wildcards in the rule's pattern and are allowed, but not alone, since `*` matches every message.
  - An account with 100 or more keywords cannot add another, because each is a push rule and homeservers limit those (issue [1514](https://github.com/matrix-axon/matrix-axon/issues/1514)).
  - Push rules ignore case, so adding a keyword the account has in another case changes nothing.
  - A removed keyword is matched exactly as listed and is not checked against these rules, so one that another client made can always be removed.
  - A removed keyword that the homeserver no longer has counts as removed.
  - A rule that another client disabled is not listed.
    Adding its keyword, in any case, enables it, or writes a new rule if the homeserver no longer has it.
  - A rule without a `notify` action is not listed either, and adding its keyword replaces it.
    The first rule that matches decides, so an enabled one also hides later rules for the same keyword.
  - A new rule's id is its keyword.
    If another client gave that id to a rule for a different keyword, adding is refused with `400`, because the write would replace that rule.
  - The SDK's keyword rule notifies without a highlight, so a match raises the notification count and not the mention count.
- The engine subscribes to `NotificationSettings::subscribe_to_changes()` and fans out `notification_settings.changed { account_id }`.
  A change made in Element then reaches open clients.
  Raw `m.push_rules` stays off the live bus.
  The frame is a derived signal, and clients refetch what they display.
  It is sent after the room list's modes are stored.
  It is also sent when those modes change without a push rule changing, as when a third member joins a one-to-one room on `default`.

Nothing in the counting, toast or push paths changes.
They already follow the rules.

### 2. Thread replies get their own counts, in an order that never strands a badge

The room badge becomes main-timeline count plus thread counts.
Each of the four steps below can ship alone without leaving a badge that a shipped client cannot clear.

1. **Server: threaded receipts.**
   `POST …/read` gains an optional `thread_id`, either `main` or a thread root.
   With it, Axon sends an MSC3771 receipt for that thread.
   Without it, behavior is unchanged: an unthreaded receipt plus `m.fully_read`.
   `GET /v1/capabilities` advertises `threaded_read_receipts`.
2. **Web and TUI: send them.**
   A thread view sends a threaded receipt for its thread, and also the gated unthreaded receipt it sends today.
   Nothing else changes yet.
   With threading support off, the SDK's room counter admits only unthreaded and `main` receipts (`RoomReadReceiptEventFilter::receipt_thread_matches`, in 0.19.1 and 0.20.0).
   A threaded receipt alone would therefore leave the thread's replies on the room badge.
   So ADR 0096's gated extension of the unthreaded receipt stays in place until step 4.
3. **SDK: thread counts honor unthreaded receipts.**
   This is a blocker, not a step Axon can take alone.
   An independently distributed older TUI, any thread-unaware client, and ADR 0096's room-view receipt all send unthreaded receipts.
   Under today's `ThreadReadReceiptEventFilter`, none of them would ever clear a thread's count.
   The fix belongs upstream, because the SDK is not following the spec here.
   Upstream already tracks it in matrix-rust-sdk issue [7480](https://github.com/matrix-org/matrix-rust-sdk/issues/7480), which names unthreaded receipts not reaching thread caches as an open problem and sketches a fix.
   Axon adds its case there.
   Until it lands, step 4 does not ship.
4. **Server: threading support on.**
   Clients are built with `ThreadingSupport::Enabled { with_subscriptions: true }`.
   `notification_count` and `highlight_count` on `RoomDto`, the `unread_counts.changed` frame and the push router's observations become the sum of:
   - the room's own counter, which now excludes thread replies;
   - the `ThreadInfo.read_receipts` counts of the room's threads.

   The breakdown is additive, as `thread_notification_count` and `thread_highlight_count`.
   Older clients keep reading one number that still includes threads, and step 3 means their unthreaded receipts still clear it.
   On a homeserver that does not advertise MSC4306, every thread reply notifies under the ordinary rules, and the count assembly is the same.
   Axon writes none of § 3's subscription-dependent rules there.

Step 4 supersedes ADR 0096 § 1, § 2, § 2b and § 3, and the last paragraph of its § 6.
The four sections are the unthreaded receipt that spans thread replies, its gate, and the room view's close-out over read threads.
ADR 0096 § 6 set two conditions for this step:
- **A per-room thread-unread signal for the room list.**
  This is step 4's sum of `ThreadInfo` counts, and steps 1-3 make it safe to ship.
- **No reliance on unstable endpoints.**
  The last paragraph of § 6 said MSC4306 and MSC4308 were no shortcut, because Axon's unread accounting should not rest on an unstable endpoint.
  Step 4 reverses that.
  With subscriptions on, an unsubscribed thread's replies get no notifying action, so badge counts depend on MSC4306.

The reversal is acceptable because MSC4306 fails toward noise, not toward stuck badges:
- If the homeserver stops advertising it, or renames the condition the SDK knows, neither MSC4306 rule matches in the SDK.
- Thread replies then count under the ordinary rules, as they do today.
- This holds only while Axon removes its `quiet` rules once the capability goes away (§ 3); otherwise those rules would silence every thread reply instead.

Step 4 must also wait for a spike on § Open questions 1-2.
It is the one change here that can break badges that work today.

### 3. Thread policy: MSC4306 by default, with Axon rules only where it is not enough

The six requested behaviors reduce to one per-room policy, per-thread watching, and one account-wide trigger.

| Requested behavior                      | Expressed as                                                                                  |
| --------------------------------------- | --------------------------------------------------------------------------------------------- |
| 1. Never notify for thread posts        | policy `none`                                                                                 |
| 2. Always notify for thread posts       | policy `all`                                                                                  |
| 3. / 4. Watch / unwatch a thread        | MSC4306 manual subscribe / unsubscribe                                                        |
| 5. Threads the user has participated in | policy `watched` + auto-watch on reply (§ 4); a reply from another client is watched only if that client subscribes, as MSC4306 requires |
| 6. Threads where the user is mentioned  | policy `watched`; a mention notifies, and the SDK then watches the thread itself (§ 4); not under a `none` account default (below) |

Policy `watched` is MSC4306's own model, and the table in § Context shows it is already consistent whatever the room's mode.
Under the `watched` account default, only these notify in a `watched` room:
- watched threads;
- mentions;
- keyword matches.

Thread notices stay silent.
So `watched` needs no rule of its own on the homeserver.

`all` and `none` must outrank the `postcontent` defaults.
Synapse refuses user `postcontent` rules, so they are `override` rules.
An `override` also outranks the server's mention rule.
So `none` is strict: it silences mentions and keyword matches in that room's threads too, and a watched thread there stays silent.
A softer `none` would need a copy of the mention rule above it.
That copy would match `m.mentions`, which the homeserver cannot see in an encrypted room, so Synapse's pushers and Axon would disagree about it.
For the same reason, `all` lets a bot's notices in unwatched threads through, because the user override outranks `.m.rule.suppress_notices`.

Every Axon rule names its room with `event_match` on `room_id`, with a pattern that replaces the room ID's leading `!` by `?`, the one-character glob.
Every room ID starts with `!`, so the pattern matches that room and no other.
Ruma and Synapse both evaluate it (§ Context).
Because it is not byte-equal to the room ID, `NotificationSettings` does not see it.
A mode write, including `default`, never deletes a thread rule.
No thread rule ever reads back as mute, in Axon or in Element's SDK-based clients.
`event_property_is` on `room_id` would hide the rule as well, but the SDK never matches it on a synced event.
Glob matching ignores case, so two room IDs that differed only in letter case would share a rule; Axon accepts that.
Each rule id starts with `org.matrixaxon.thread.`, so Axon can find its own rules and never touches anyone else's.

**Order.** Axon's overrides sit together, below every user `override` that Axon did not write.
That includes the SDK's mute rule, so a muted room stays silent in its threads whatever its thread policy.
Synapse places a rule written with neither `before` nor `after` first among the user overrides, even when it re-`PUT`s an existing rule (§ Context).
The SDK writes its mute rule that way, so a mute set after a thread policy lands above it.
Axon's own writes must never be unpositioned while the account has another user override.
Each one passes `after` the last user override that Axon did not write, or `before` or `after` one of Axon's own rules.
Inside the block:
1. per-room `all` and `watched` rules;
2. per-room `none` rules;
3. `org.matrixaxon.thread.default.none`.

If Axon finds another writer's override below one of its own, it deletes its rules and writes them again beneath it.
While a room's effective mode is `mute`, its effective thread policy reads as `none`.

**Per room**, as `override` rules:

| Policy    | Rule                                                                                                                             |
| --------- | -------------------------------------------------------------------------------------------------------------------------------- |
| `all`     | `org.matrixaxon.thread.all.<room_id>`: room, `rel_type == m.thread`, `thread_subscription { subscribed: false }` → `notify`; under a `none` default, also the `watched.<room_id>` rule below |
| `none`    | `org.matrixaxon.thread.none.<room_id>`: room, `rel_type == m.thread` → no actions                                                |
| `watched` | none on the homeserver while the account default is `watched`; under a `none` default, `org.matrixaxon.thread.watched.<room_id>`: room, `thread_subscription { subscribed: true }` → `notify` |
| `default` | none                                                                                                                             |

`all` matches only unwatched threads.
Watched ones already notify through `.io.element.msc4306.rule.subscribed_thread`, or, under a `none` default, through `watched.<room_id>`.
The condition exists for the SDK's subscriber.
It evaluates with the subscription conditions forced off, and Ruma then answers `false` for either value of `subscribed` (§ Context).
So the subscriber never sees `all` notify, and it does not watch every thread that is active while the room is `all`.
An unconditional `all` rule would let it.
After a switch back to `watched`, every one of those threads would then stay watched, and nothing could tell those subscriptions from deliberate ones.
Synapse evaluates the rule as intended (tested, § Context).
This depends on the SDK's departure from the MSC.
If the SDK evaluates with the conditions on, the `all` rule counts as a mention, which is § Open questions 3.

**Account default**: `watched` or `none`.
- `watched` writes no `override`.
- `none` writes `org.matrixaxon.thread.default.none` (`rel_type == m.thread` → no actions) as the last rule of Axon's block, so every per-room rule outranks it.

A per-room `watched` room under a `none` default gets its watched threads back, and nothing more:
- The global rule still silences mentions and keyword matches in that room's unwatched threads.
- The SDK's subscriber sees no notifying action there, so it does not watch those threads either.
- So under a `none` default, behaviors 5 and 6 come down to threads already watched, plus Axon's auto-watch on reply.

A user who wants mentions in unwatched threads keeps the `watched` default and sets noisy rooms to `none`.
`org.matrixaxon.thread.watched.<room_id>` also outranks `.m.rule.suppress_notices`, so in that combination a notice in a watched thread notifies, as it does under `all`.
An account-wide `all` is left out, because a `watched` exception beneath it would need the mention copy rejected above.

**Below the defaults**, as `underride` rules that the homeserver never reaches for a thread event (verified: they change no answer in the table):
- `org.matrixaxon.thread.quiet` (`rel_type == m.thread` → no actions) while the account default is `watched`;
- `org.matrixaxon.thread.quiet.<room_id>` for an explicit `watched` room.

They exist for the SDK's automatic subscriber, which evaluates with the MSC4306 conditions forced off (§ Context).
Without them, a thread reply falls through to `.m.rule.message`, so the subscriber would watch every active thread in an all-messages room.
With them, it watches only on a mention or keyword match.
They cannot outrank a room's own all-messages `room` rule.
In a room explicitly set to all messages, the SDK still watches every thread that reaches the account (§ Open questions 3).
Policy `all` is not such an exception, because of its subscription condition.
The cost to clients that do not evaluate MSC4306 is under § Consequences.

They are written only while the account's `thread_subscriptions` is true (§ 4).
On a homeserver without MSC4306, no subscription rule outranks them.
They would then silence every thread reply, both in the SDK and on the homeserver.
An account without the capability therefore gets no `quiet` rule and no `watched.<room_id>` rule, and Axon deletes any it finds there.
On such an account, a per-room `watched` is refused with `409` `thread_subscriptions_unsupported`.
`none` still works.
`all` is written without its subscription condition, since no subscriber runs there.
Axon rewrites both forms when the capability changes.

Automatic and manual subscriptions match the same `thread_subscription` condition, and nothing in a push rule can tell them apart.
So an automatic subscription notifies wherever a manual one would.
It is inert only where `none` already silences watched threads.

The room-mode routes in § 1 gain a `threads` field (`default`, `all`, `watched` or `none`) with its effective value.
The account route gains `threads_default` (`watched` or `none`).

### 4. Watching is MSC4306, and auto-watch has two sources

- `PUT /v1/accounts/{account_id}/rooms/{room_id}/threads/{thread_root}/subscription` subscribes manually, and `DELETE` unsubscribes.
  `GET` returns `{ subscribed, automatic }`.
  Thread summaries on the API gain the same `subscription` field.
  A `thread_subscription.changed` frame is emitted from the SDK's subscription store, so a watch made in Element shows up.
- **Auto-watch on mention or keyword is the SDK's, and it is not optional.**
  `thread_subscriber_task` runs whenever `with_subscriptions` is on.
  § 3's `underride` rules confine it to mentions and keyword matches, except in a room explicitly set to all messages.
  Thread policy `all` does not trigger it, because of that rule's subscription condition.
  There is no `on_mention` setting, because Axon cannot switch the SDK's behavior off.
- **Auto-watch on reply is Axon's, and it is a setting.**
  The SDK's own path never sees Axon's sends (§ Context).
  As MSC4306 prescribes, `axon-sync` makes a *manual* subscription, `subscribe_thread_if_needed(root, None)`, alongside each in-thread send through Axon.
  It does not wait for the send to finish.
  A reply is the user's own action, so it re-subscribes even after a manual unwatch, which is what the MSC intends.
  It skips rooms whose effective policy is `none` or `all`.
  A subscription changes nothing there, and in an `all` room it would outlive a later switch to `watched`.
  The MSC's SHOULD allows that, as it allows the setting below.
  It does not act on the user's replies from other clients, because the MSC forbids subscribing for other devices' messages or existing ones.
  Element X subscribes for its own sends, and a reply from a thread-unaware client stays unwatched.
  The setting is `on_reply`, on by default, stored in account data as `org.matrixaxon.thread_auto_watch`.
  That type joins `account_data_type_is_live`'s allowlist, and a change to it fans out the same `notification_settings.changed` frame.
  It is read and written through the `notification-settings` route.
- After a manual unwatch, the SDK's automatic subscriptions on mention can be refused with `409` `M_CONFLICTING_UNSUBSCRIPTION`.
  That is expected, and it is logged at `debug`.
  Axon's own subscriptions are manual and never get this answer.
- Every thread-subscription route answers `409` with `thread_subscriptions_unsupported` when `enabled_thread_subscriptions()` is `false` for that account.
  `AccountDto` gains `thread_subscriptions: bool`, so clients hide watch controls per account.
  Two accounts on different homeservers can differ.

### 5. Clients

- **Web.**
  - A Notifications section in Room Information (ADR 0133), next to the existing room settings (ADR 0100): mode and thread policy.
  - A muted or mentions-only glyph on the room-list row.
  - A quick mute reachable from the room list.
    The room list had no per-row menu, so the web client adds one: right-click, a long press, or the hovered row's ⋯ button.
    It also holds Favorite, Low priority, Direct message, Copy link (a `matrix.to` link), and Leave room.
  - Watch / Unwatch in the thread panel header, disabled with an explanation in a `none` room.
  - Account defaults, the thread default and the auto-watch-on-reply toggle in Settings, beside the existing message-notification controls.
    Each account gets one choice for rooms with two people and one for all other rooms, not the four stored defaults: a choice writes the encrypted and unencrypted defaults together.
    When another client has set the two differently, neither choice is selected and Settings names both modes.
    Each account also gets **Disable all notifications** (`all_disabled`, § 1), which hides its two choices while it is on, because they change nothing then.
    With several accounts, an **All accounts** group writes a choice to each of them. It stores nothing of its own, and reads as mixed when they differ.
    Each account also lists its keywords, with a field to add one and a button to remove each.
    **All accounts** lists those of every account, and adds to or removes from all of them: an account whose notifications are off hides its own list.
    A keyword that accounts spell with different capitals is listed there once, and removing it removes every spelling.
    Both also have **Remove all**, which asks first and sends one removal per keyword the account lists.
    It stops at the first failure, or when the page is left.
- **TUI.**
  - `/notify all|mentions|mute|default`;
  - `/threads all|watched|none|default`;
  - `/watch` and `/unwatch` in a thread view;
  - `/keyword [add|remove <keyword>]`;
  - the same muted glyph in the room list.
- `docs/client-parity.md` gains rows for room modes, thread policy and watching.

### 6. Delivery

Each phase lands as separate server, web and TUI PRs, per the one-silo rule:

1. **Room modes (§ 1).** Independent of the SDK bump and of MSC4306.
2. **Thread counts (§ 2).** Steps 1-2 can start any time. Step 4 waits for issue 1266, the upstream fix in step 3, and the spike.
3. **Thread policy and watching (§ 3-§ 4).** After phase 2, behind the per-account capability.
   The server PR runs each rule shape through Ruma's `Ruleset::get_match` on a synced-shape event (no `room_id`).
   It also covers Axon's rule order next to an SDK mute rule.
   It settles the order-keeping procedure that § 3 states only as an outcome:
   - what triggers the check: every change seen through `subscribe_to_changes`, or only Axon's own writes;
   - the window between deleting a rule and writing it again, when a room's threads follow the ordinary rules;
   - how two Axon processes, or another client that keeps writing unpositioned rules, avoid a rewrite loop.

## Consequences

- Mute and the other modes work everywhere the account is used, not only in Axon.
  A mode set in Element appears in Axon, and the reverse.
- Badges, toasts and mobile push need no new filtering code for any of this.
  The cost is that every setting must be expressible as a push rule.
  Synapse's refusal of user `postcontent` rules is why `none` is strict, and why `all`, and `watched` under a `none` default, let notices through.
- Axon starts writing push rules it owns.
  Another client's notification editor may show the `org.matrixaxon.thread.*` rules as unfamiliar custom rules, or delete them.
  Axon treats the rules on the homeserver as the truth and recomputes the effective policy from them, so a deleted rule reads back as `default` rather than as a stale setting.
  Axon's own mode routes never delete them (§ 3).
  Their position matters as much as their content: every write must name its place below other writers' overrides.
- The `quiet` rules, and `all`'s subscription condition, change what clients that do not evaluate MSC4306 compute locally.
  Two kinds of client are affected:
  - matrix-js-sdk's `PushProcessor` (`develop`, last changed 2026-11-10) evaluates only `override`, `content`, `room`, `sender` and `underride` rules, and an unknown condition never matches;
  - a matrix-rust-sdk client built without `with_subscriptions` gets `false` from both MSC4306 rules (§ Context).

  For those clients a thread reply used to reach `.m.rule.message`.
  Now it stops at `org.matrixaxon.thread.quiet` and is silent in their own badges and notifications.
  That includes watched threads, and in an `all` room it includes every thread.
  The homeserver's pushers are unaffected, because `postcontent` matches first there.
  Before, those clients notified for every thread reply, which disagreed with the homeserver in the other direction.
  An upstream fix for § Open questions 3 would remove the `quiet` rules and this effect.
- Phase 2 retires the most intricate part of ADR 0096, the gated cross-thread receipt.
  In exchange it depends on matrix-sdk's per-thread receipt bookkeeping, which Axon has not exercised yet, and on an upstream fix.
  The stuck-badge history (issues 207, 337, 1273) says to treat that dependency with suspicion and to test it on production data before shipping.
- MSC4306 can still change before it is merged.
  A rename of the unstable prefix, the `postcontent` kind or the condition shape would have to be followed, both in the SDK and in Axon's rules.
  Only the `watched.<room_id>` and `all.<room_id>` rules name the MSC4306 condition.

## Open questions

These must be answered, by reading the code or by testing, before the phase that depends on them starts.

1. **(Phase 2)** Does the SDK maintain `ThreadInfo.read_receipts` for a thread whose thread event cache was never opened, from sync alone?
   If not, Axon needs a way to keep the active threads' caches warm, and that cost has to be measured on the production accounts.
2. **(Phase 2)** Does the sum stay correct across limited syncs and the ADR 0140 gap filler, which insert events out of arrival order?
3. **(Phase 3)** The SDK's automatic subscriber evaluates push rules with the subscription conditions forced off, which departs from MSC4306 (§ Context).
   Upstream tracks the all-messages case in matrix-rust-sdk issue [6735](https://github.com/matrix-org/matrix-rust-sdk/issues/6735), and has raised it on the MSC4306 PR.
   Axon asks there for evaluation with the conditions on, as the MSC describes, or for an opt-out.
   Evaluation with the conditions on would remove § 3's `underride` rules and the all-messages exception.
   It would also make policy `all` a mention under the MSC's definition, because the `all` rule notifies for unwatched threads.
   The subscriber would then watch every thread active while a room is `all`, and those threads would stay watched after a switch back.
   That follows from the MSC, and Axon accepts it rather than work around it; § 3's subscription condition on `all` would then no longer matter.
   § 3's account of the subscriber comes from reading the 0.20.0 source.
   A test on the SDK's mock server should confirm it before phase 3.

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
- **Axon thread rules keyed by the exact room ID in `event_match`.**
  `NotificationSettings` would read a `none` room as muted and delete its thread rules on any mode change (§ Context).
- **Axon thread rules keyed by `event_property_is` on `room_id`**, the round-1 choice.
  Synapse honors it and `NotificationSettings` cannot see it.
  But the SDK never matches it on a synced event, so Axon's badges, toasts and push would ignore every per-room rule (§ Context).
- **User `postcontent` rules**, which would have let `none` keep mentions and `all` keep notices suppressed.
  Synapse refuses them.
- **A copy of the mention rule above Axon's thread rules.**
  The homeserver cannot match `m.mentions` inside an encrypted event.
  Its pushers would silence what Axon's own counts notify, which is the split this ADR exists to avoid.

## Out of scope

- Editing sounds and other tweaks, and per-device notification preferences.
- Invite and call notifications.
- MSC4360 (the threads extension to sliding sync).
  Ruma 0.26 has it, but matrix-sdk 0.20.0 does not use it.
