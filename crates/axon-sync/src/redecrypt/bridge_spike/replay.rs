//! Exercise the boundary between the signed SQLite fixture and PostgreSQL.
//! No production receive path calls this.

use axon_core::LiveFrame;
use axon_store::megolm_replay::{Admission, BridgeMessage, Destination};
use axon_store::{NewEvent, Store, StoreError};
use matrix_sdk::deserialized_responses::TimelineEvent;
use matrix_sdk::ruma::UserId;
use matrix_sdk::Room;
use matrix_sdk_base::crypto::vodozemac::megolm::GroupSession;
use serde_json::{json, Value};
use sqlx_core::{query::query, query_scalar::query_scalar};
use tokio::sync::broadcast;
use uuid::Uuid;

use super::{decrypt_bridge_message, encrypted_event, MISMATCHED_SENDER};
use crate::client::AccountClient;
use crate::redecrypt::{extract_decrypted, publish_decrypted};

struct Receiver<'a> {
    room: &'a AccountClient<Room>,
    account: Uuid,
    store: Store,
    live: broadcast::Sender<LiveFrame>,
}

impl Receiver<'_> {
    async fn deliver(
        &self,
        envelope: &Value,
        requested: Option<&str>,
    ) -> Result<(Admission, Option<TimelineEvent>), StoreError> {
        let denied = (Admission::Ineligible, None);
        let room_id = self.room.room_id().as_str();
        let Some(bot) = self.store.room_bridge(self.account, room_id).await? else {
            return Ok(denied);
        };
        let Ok(bridge) = UserId::parse(bot) else {
            return Ok(denied);
        };
        let Ok(raw) = serde_json::from_value(envelope.clone()) else {
            return Ok(denied);
        };
        let Ok(refused) = self.room.decrypt_event(&raw, None).await else {
            return Ok(denied);
        };
        let Some(candidate) = decrypt_bridge_message(self.room, &bridge, &refused).await else {
            return Ok(denied);
        };
        let timeline = &candidate.timeline;
        let event_id = timeline.event_id().unwrap().as_str();
        if requested.is_some_and(|id| id != event_id) {
            return Ok(denied);
        }
        let info = timeline.encryption_info().unwrap();
        let meta = crate::meta::crypto_meta(info);
        let client = self.room.client();
        let message = BridgeMessage {
            crypto: meta.as_event_crypto(self.account, event_id),
            recipient: client.user_id().unwrap().as_str(),
            recipient_device: client.device_id().unwrap().as_str(),
            room_id,
            bridge: bridge.as_str(),
            sender: info.sender.as_str(),
            origin_ts: candidate.envelope["origin_server_ts"].as_i64().unwrap(),
            message_index: candidate.index,
            message: &candidate.message,
        };
        let (content, _) = extract_decrypted(timeline).unwrap();
        let destination = if requested.is_some() {
            Destination::Linked
        } else {
            Destination::Pending {
                envelope: &candidate.envelope,
                content: &content,
            }
        };
        let result = self
            .store
            .admit_bridge_message(&message, destination)
            .await?;
        match result {
            Admission::Linked => return Ok((result, Some(candidate.timeline))),
            Admission::Recovered(order) => {
                publish_decrypted(&self.live, self.account, room_id, event_id, order)
            }
            _ => {}
        }
        Ok((result, None))
    }

    async fn card(&self, envelope: &Value) -> Admission {
        let (decision, card) = self
            .deliver(envelope, envelope["event_id"].as_str())
            .await
            .unwrap();
        assert_eq!(card.is_some(), decision == Admission::Linked);
        if let Some(card) = card {
            let display: Value = serde_json::from_str(card.raw().json().get()).unwrap();
            assert!(display.get("unsigned").is_none());
            assert!(display.get("sticky").is_none());
            assert_eq!(
                crate::meta::sender_trust(&card.encryption_info().unwrap().verification_state),
                MISMATCHED_SENDER
            );
        }
        decision
    }

    async fn persist(&self, raw: &Value) -> i64 {
        let encrypted = raw["type"] == "m.room.encrypted";
        self.store
            .upsert_event(&NewEvent {
                account_id: self.account,
                room_id: self.room.room_id().as_str(),
                sender: raw["sender"].as_str().unwrap(),
                event_id: raw["event_id"].as_str().unwrap(),
                origin_ts: raw["origin_server_ts"].as_i64().unwrap(),
                event_type: raw["type"].as_str().unwrap(),
                raw_event: raw.clone(),
                content: (!encrypted).then(|| raw["content"].clone()),
                megolm_session_id: crate::redecrypt::megolm_session_id(raw),
                redacts: crate::meta::redacts(raw),
                relates_to: None,
                decrypted_body_text: None,
            })
            .await
            .unwrap()
    }

    async fn counts(&self) -> (i64, i64) {
        sqlx_core::query_as::query_as(
            "SELECT (SELECT count(*) FROM megolm_replay WHERE account_id=$1), \
                    (SELECT count(*) FROM search_outbox WHERE account_id=$1)",
        )
        .bind(self.account)
        .fetch_one(self.store.pool())
        .await
        .unwrap()
    }
}

pub(super) async fn recipient(
    app: &axum::Router,
    config: &matrix_sdk::SqliteStoreConfig,
) -> (AccountClient, Store, Uuid) {
    let store = Store::connect(&std::env::var("DATABASE_URL").unwrap(), 3)
        .await
        .unwrap();
    let account = store
        .upsert_account(
            "@backup:localhost",
            &format!("https://{}.example.org", Uuid::new_v4()),
        )
        .await
        .unwrap()
        .account_id;
    let builder = super::homeserver_builder(super::strict_builder(), app.clone()).await;
    let client = super::build_account_client(
        builder,
        config,
        crate::megolm_replay::guard(account, &store),
    )
    .await
    .unwrap();
    super::restore_test_session(&client).await;
    query("UPDATE accounts SET device_id=$2, exclude_insecure_devices=true WHERE account_id=$1")
        .bind(account)
        .bind(client.device_id().unwrap().as_str())
        .execute(store.pool())
        .await
        .unwrap();
    (client, store, account)
}

pub(super) async fn exercise(
    room: &AccountClient<Room>,
    bridge: &UserId,
    raw: &Value,
    outbound: &mut GroupSession,
    store: Store,
    account: Uuid,
) {
    let url = std::env::var("DATABASE_URL").unwrap();
    let (live, mut frames) = broadcast::channel(8);
    let mut receiver = Receiver {
        room,
        account,
        store,
        live,
    };
    let room_id = room.room_id();
    let sender_key = raw["content"]["sender_key"].as_str().unwrap();
    let pending = encrypted_event(room_id, "$pending", outbound, sender_key);
    receiver.persist(&pending).await;
    assert_eq!(receiver.card(raw).await, Admission::Ineligible);
    assert!(receiver
        .store
        .set_room_bridge(account, room_id.as_str(), bridge.as_str())
        .await
        .unwrap());

    receiver
        .store
        .set_exclude_insecure_devices(account, false)
        .await
        .unwrap();
    assert_eq!(receiver.card(raw).await, Admission::Ineligible);
    receiver
        .store
        .set_exclude_insecure_devices(account, true)
        .await
        .unwrap();
    for field in ["state_key", "redacts", "room_id"] {
        let mut altered = raw.clone();
        altered[field] = json!("!other:localhost");
        assert_eq!(receiver.card(&altered).await, Admission::Ineligible);
    }
    let mut pruned = raw.clone();
    pruned["unsigned"] = json!({"redacted_because":{"event_id":"$gone"}});
    assert_eq!(receiver.card(&pruned).await, Admission::Ineligible);

    // Real ciphertext through the SDK refusal path. A user-visible edit
    // fallback body must never turn into a standalone bridge message.
    let mut child = raw.clone();
    child["event_id"] = json!("$child");
    for (kind, content) in [
        (
            "m.room.message",
            json!({
                "msgtype":"m.text", "body":"* edited",
                "m.new_content":{"msgtype":"m.text","body":"edited"},
                "m.relates_to":{"rel_type":"m.replace","event_id":"$bridge"}
            }),
        ),
        (
            "m.reaction",
            json!({"m.relates_to":{"rel_type":"m.annotation","event_id":"$bridge","key":"ok"}}),
        ),
        ("m.room.redaction", json!({"redacts":"$bridge"})),
    ] {
        let payload = json!({"room_id":room_id,"type":kind,"content":content});
        child["content"]["ciphertext"] = json!(outbound.encrypt(payload.to_string()).to_base64());
        assert_eq!(receiver.card(&child).await, Admission::Ineligible);
    }
    let mut next = |id| encrypted_event(room_id, id, outbound, sender_key);

    // An injected outer reply used to be copied into the decrypted message.
    let mut injected = raw.clone();
    injected["content"]["m.relates_to"] = json!({"m.in_reply_to":{"event_id":"$victim"}});
    assert_eq!(receiver.card(&injected).await, Admission::Ineligible);
    assert_eq!(
        receiver.deliver(raw, Some("$wrong")).await.unwrap().0,
        Admission::Ineligible
    );
    assert_eq!(receiver.counts().await.0, 0);
    assert_eq!(receiver.card(raw).await, Admission::Linked);
    assert!(receiver
        .store
        .get_event(account, "$bridge")
        .await
        .unwrap()
        .is_none());
    let mut duplicate = raw.clone();
    duplicate["sticky"] = json!(true);
    duplicate["unsigned"] =
        json!({"age":5, "m.relations":{"m.replace":pending,"m.thread":{"latest_event":pending}}});
    assert_eq!(receiver.card(&duplicate).await, Admission::Linked);

    // Listing controls new selections. Hiding a room does not revoke the
    // existing selection for otherwise authorized reads of retained history.
    for (left, tombstoned) in [(true, false), (false, true), (false, false)] {
        query(
            "UPDATE room_summaries SET hidden_left=$3, hidden_tombstoned=$4 \
               WHERE account_id=$1 AND room_id=$2",
        )
        .bind(account)
        .bind(room_id.as_str())
        .bind(left)
        .bind(tombstoned)
        .execute(receiver.store.pool())
        .await
        .unwrap();
        assert_eq!(receiver.card(raw).await, Admission::Linked);
    }
    assert!(receiver
        .store
        .clear_room_bridge(account, room_id.as_str())
        .await
        .unwrap());
    assert_eq!(receiver.card(raw).await, Admission::Ineligible);
    assert!(receiver
        .store
        .set_room_bridge(account, room_id.as_str(), bridge.as_str())
        .await
        .unwrap());

    // Reopen through a new pool. Only the committed fingerprint survives.
    receiver.store = Store::connect(&url, 3).await.unwrap();
    let mut replay = raw.clone();
    replay["event_id"] = json!("$replay");
    assert_eq!(receiver.card(&replay).await, Admission::Conflict);
    for (field, value) in [
        ("sender", json!("@other:localhost")),
        ("origin_server_ts", json!(2)),
    ] {
        let mut altered = raw.clone();
        altered[field] = value;
        assert_eq!(receiver.card(&altered).await, Admission::Conflict);
    }
    assert_eq!(receiver.card(&next("$bridge")).await, Admission::Conflict);
    assert_eq!(receiver.counts().await.0, 1);

    receiver.persist(&replay).await;
    assert_eq!(
        receiver.deliver(&replay, None).await.unwrap().0,
        Admission::Conflict
    );
    assert!(receiver
        .store
        .get_event(account, "$replay")
        .await
        .unwrap()
        .unwrap()
        .content
        .is_none());
    assert!(frames.try_recv().is_err());

    // The first history/live writer after a card still owes the transition.
    let order = receiver.persist(raw).await;
    let before = receiver.counts().await;
    let (a, b) = tokio::join!(
        receiver.deliver(raw, None),
        receiver.deliver(&duplicate, None)
    );
    let decisions = [a.unwrap().0, b.unwrap().0];
    assert!(decisions.contains(&Admission::Recovered(order)));
    assert!(decisions.contains(&Admission::Duplicate));
    assert_eq!(receiver.counts().await, (1, before.1 + 1));
    assert!(
        matches!(frames.try_recv(), Ok(LiveFrame::EventDecrypted(frame)) if frame.arrival_order == order)
    );
    let event = receiver
        .store
        .get_event(account, "$bridge")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.sender_trust.as_deref(), Some(MISMATCHED_SENDER));
    assert_eq!(
        event.decrypted_body_text.as_deref(),
        Some("encrypted fixture")
    );
    let trust = receiver
        .store
        .event_sender_trust(account, "$bridge")
        .await
        .unwrap()
        .unwrap();
    assert!(trust.device_id.is_none());
    assert_eq!(
        trust.session_id.as_deref(),
        raw["content"]["session_id"].as_str()
    );

    // Immutable verdict conflict after the content write must roll back the
    // claim, both crypto writes, summary, content and search fanout.
    query("INSERT INTO event_sender_device_keys (account_id,event_id,verification_state,sender_trust) \
           VALUES ($1,'$pending','verified','verified')")
        .bind(account).execute(receiver.store.pool()).await.unwrap();
    let before = receiver.counts().await;
    assert_eq!(
        receiver.deliver(&pending, None).await.unwrap().0,
        Admission::Ineligible
    );
    assert_eq!(receiver.counts().await, before);
    assert!(receiver
        .store
        .get_event(account, "$pending")
        .await
        .unwrap()
        .unwrap()
        .content
        .is_none());
    assert!(receiver
        .store
        .event_sender_trust(account, "$pending")
        .await
        .unwrap()
        .unwrap()
        .session_id
        .is_none());
    assert!(frames.try_recv().is_err());

    let race = next("$race");
    let mut other = race.clone();
    other["event_id"] = json!("$other");
    let (a, b) = tokio::join!(receiver.card(&race), receiver.card(&other));
    assert!(matches!(
        (a, b),
        (Admission::Linked, Admission::Conflict) | (Admission::Conflict, Admission::Linked)
    ));
    // The lower index is still admissible after the higher index won.
    query("DELETE FROM event_sender_device_keys WHERE account_id=$1 AND event_id='$pending'")
        .bind(account)
        .execute(receiver.store.pool())
        .await
        .unwrap();
    assert!(matches!(
        receiver.deliver(&pending, None).await.unwrap().0,
        Admission::Recovered(_)
    ));

    // A later authorized redaction masks an already accepted message
    // without freeing the index for reuse.
    receiver
        .persist(&json!({
            "type":"m.room.redaction", "event_id":"$later", "sender":raw["sender"],
            "origin_server_ts":2, "redacts":"$bridge", "content":{}
        }))
        .await;
    assert!(receiver
        .store
        .get_event(account, "$bridge")
        .await
        .unwrap()
        .unwrap()
        .content
        .is_none());
    assert_eq!(
        receiver.deliver(raw, None).await.unwrap().0,
        Admission::Ineligible
    );
    assert_eq!(receiver.card(&replay).await, Admission::Conflict);
    let redacted = next("$gone");
    receiver
        .persist(
            &json!({"type":"m.room.redaction","event_id":"$redact","sender":raw["sender"],
        "origin_server_ts":2,"redacts":"$gone","content":{}}),
        )
        .await;
    // A strict SDK success by the bot and a mismatch by a puppet can
    // authenticate under the exact same session and ratchet index.
    let ordinary = |mut packet: Value| {
        packet["sender"] = json!(bridge);
        packet["event_id"] = json!("$bot");
        packet
    };
    let decrypt = |packet: Value| async move {
        crate::backfill::decrypt_paged_event(room, serde_json::from_value(packet).unwrap())
            .await
            .unwrap()
    };
    // Fallback won earlier. A different bot event must not release plaintext.
    let conflict = decrypt(ordinary(raw.clone())).await;
    assert!(extract_decrypted(&conflict).is_none());
    assert_eq!(
        super::super::utd_reason(&conflict).unwrap().kind,
        axon_core::UtdReasonKind::Other
    );
    // SDK wins first. A repeat remains readable even across mutable unsigned changes.
    let puppet = next("$puppet");
    let bot = ordinary(puppet.clone());
    assert!(extract_decrypted(&decrypt(bot.clone()).await).is_some());
    let mut again = bot.clone();
    again["unsigned"] = json!({"age":50});
    assert!(extract_decrypted(&decrypt(again).await).is_some());
    assert_eq!(receiver.card(&puppet).await, Admission::Conflict);
    let mut altered = bot.clone();
    altered["origin_server_ts"] = json!(2);
    assert!(extract_decrypted(&decrypt(altered).await).is_none());
    assert!(extract_decrypted(&decrypt(ordinary(next("$new"))).await).is_none());
    let race = next("$concurrent");
    let mut competing = ordinary(race.clone());
    competing["event_id"] = json!("$concurrent-bot");
    let (sdk, fallback) = tokio::join!(decrypt(competing), receiver.card(&race));
    assert!(matches!(
        (extract_decrypted(&sdk).is_some(), fallback),
        (true, Admission::Conflict) | (false, Admission::Linked)
    ));
    let count = receiver.counts().await.0;
    assert_eq!(receiver.card(&redacted).await, Admission::Ineligible);
    receiver.persist(&redacted).await;
    assert_eq!(
        receiver.deliver(&redacted, None).await.unwrap().0,
        Admission::Ineligible
    );
    assert_eq!(receiver.counts().await.0, count);

    receiver
        .store
        .purge_room(account, room_id.as_str())
        .await
        .unwrap();
    assert_eq!(receiver.counts().await.0, count);
    receiver.persist(&redacted).await;
    assert!(receiver
        .store
        .set_room_bridge(account, room_id.as_str(), bridge.as_str())
        .await
        .unwrap());
    assert_eq!(receiver.card(&replay).await, Admission::Conflict);
    assert!(extract_decrypted(&decrypt(bot.clone()).await).is_some());
    assert_eq!(receiver.card(&puppet).await, Admission::Conflict);
    receiver.store.delete_account_row(account).await.unwrap();
    assert!(extract_decrypted(&decrypt(bot).await).is_none());
    let remaining: i64 = query_scalar("SELECT count(*) FROM megolm_replay WHERE account_id=$1")
        .bind(account)
        .fetch_one(receiver.store.pool())
        .await
        .unwrap();
    assert_eq!(remaining, 0);
}
