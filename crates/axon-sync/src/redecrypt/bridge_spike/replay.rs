//! Exercise the boundary between the signed SQLite fixture and PostgreSQL.
//! No production receive path calls this.

use axon_core::{LiveFrame, UtdReason, UtdReasonKind};
use axon_store::megolm_replay::Admission;
use axon_store::{NewEvent, PendingUtd, Store};
use matrix_sdk::deserialized_responses::TimelineEvent;
use matrix_sdk::ruma::UserId;
use matrix_sdk::Room;
use matrix_sdk_base::crypto::vodozemac::megolm::GroupSession;
use serde_json::{json, Value};
use sqlx_core::{query::query, query_scalar::query_scalar};
use tokio::sync::broadcast;
use uuid::Uuid;

use super::{encrypted_event, MISMATCHED_SENDER};
use crate::client::AccountClient;
use crate::redecrypt::{
    bridge, extract_decrypted, redecrypt_rows, redecrypt_session, RedecryptContext,
    RedecryptSummary,
};

struct Receiver<'a> {
    client: &'a AccountClient,
    room: &'a AccountClient<Room>,
    account: Uuid,
    store: Store,
    live: broadcast::Sender<LiveFrame>,
}

impl Receiver<'_> {
    fn context(&self) -> RedecryptContext<'_> {
        RedecryptContext {
            store: &self.store,
            account_id: self.account,
            index: None,
            live_tx: &self.live,
        }
    }

    async fn recover(&self, row: PendingUtd) -> RedecryptSummary {
        Box::pin(redecrypt_rows(
            self.client,
            &self.context(),
            vec![row],
            None,
            None,
        ))
        .await
    }

    async fn pending(&self, id: &str) -> PendingUtd {
        self.store
            .pending_utds_for_account(self.account)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.event_id == id)
            .unwrap()
    }

    async fn linked(
        &self,
        envelope: &Value,
        requested: &str,
    ) -> (Admission, Option<TimelineEvent>) {
        let raw = serde_json::from_value(envelope.clone()).unwrap();
        let refused = self.room.decrypt_event(&raw, None).await.unwrap();
        bridge::admit(
            self.room,
            &self.store,
            self.account,
            &refused,
            bridge::Target::Linked(requested),
        )
        .await
        .unwrap()
    }

    async fn card(&self, envelope: &Value) -> Admission {
        let (decision, card) = self
            .linked(envelope, envelope["event_id"].as_str().unwrap())
            .await;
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

    async fn with_locked_selection<T>(&self, check: impl std::future::Future<Output = T>) -> T {
        let mut lock = self.store.pool().begin().await.unwrap();
        query("SELECT 1 FROM room_bridges WHERE account_id=$1 AND room_id=$2 FOR UPDATE")
            .bind(self.account)
            .bind(self.room.room_id().as_str())
            .fetch_one(&mut *lock)
            .await
            .unwrap();
        let result = check.await;
        lock.rollback().await.unwrap();
        result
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
    let store = Store::connect_with_config(&axon_core::DatabaseConfig {
        url: std::env::var("DATABASE_URL").unwrap(),
        max_connections: 3,
        timeouts: axon_core::DatabaseTimeouts {
            lock_secs: 1,
            ..Default::default()
        },
    })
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

/// Exercise the same session drain the SDK key-arrival stream invokes.
pub(super) async fn late_key(
    client: &AccountClient,
    room: &AccountClient<Room>,
    bridge: &matrix_sdk_base::crypto::OlmMachine,
    raw: &Value,
    session: matrix_sdk_base::crypto::olm::InboundGroupSession,
    store: Store,
    account: Uuid,
) {
    use crate::homeserver_gate::{Caller, HomeserverGate};
    use crate::redecrypt::{sweep_pending_utds, BackupSource, SweepScope};
    use matrix_sdk::encryption::LocalTrust;
    use matrix_sdk_base::crypto::store::{types::Changes, CryptoStore};
    use tokio_util::sync::CancellationToken;

    let (live, mut frames) = broadcast::channel(8);
    let receiver = Receiver {
        client,
        room,
        account,
        store,
        live,
    };
    let order = receiver.persist(raw).await;
    let ctx = receiver.context();
    let room_id = room.room_id().as_str();
    let session_id = session.session_id().to_owned();
    let bot = bridge.user_id();
    let select = || ctx.store.set_room_bridge(account, room_id, bot.as_str());
    assert!(select().await.unwrap());
    let drain = || redecrypt_session(client, &ctx, room_id, &session_id);
    let read = async || {
        ctx.store
            .get_event(account, "$bridge")
            .await
            .unwrap()
            .unwrap()
    };
    drain().await;
    assert_eq!(
        read().await.utd_reason,
        Some(UtdReason::new(UtdReasonKind::MissingKey))
    );

    client
        .crypto_store_for_test()
        .save_changes(Changes {
            inbound_group_sessions: vec![session],
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(ctx.store.clear_room_bridge(account, room_id).await.unwrap());
    drain().await;
    let mismatch = Some(UtdReason::sender_not_trusted(MISMATCHED_SENDER));
    assert_eq!(read().await.utd_reason, mismatch);
    assert!(select().await.unwrap());

    // A fresh SDK decision and fresh ownership evidence are mandatory even
    // when a stored reason already names the mismatch.
    let device = client
        .encryption()
        .get_device(bot, bridge.device_id())
        .await
        .unwrap()
        .unwrap();
    device
        .set_local_trust(LocalTrust::BlackListed)
        .await
        .unwrap();
    drain().await;
    let blocked_device = read().await;
    assert!(blocked_device.content.is_none());
    assert_eq!(blocked_device.utd_reason, mismatch);
    device.set_local_trust(LocalTrust::Unset).await.unwrap();

    // An SDK-only handle cannot borrow another installation's crypto store.
    let unpaired = AccountClient::sdk_only(room.client());
    redecrypt_session(&unpaired, &ctx, room_id, &session_id).await;
    assert_eq!(read().await.utd_reason, mismatch);
    let before = receiver.counts().await;
    assert_eq!(before.0, 0);
    // A transient failure must not consume the one default startup attempt.
    let gate = HomeserverGate::for_test();
    let cancel = CancellationToken::new();
    let sweep = sweep_pending_utds(
        client,
        &ctx,
        SweepScope::Startup {
            include_attempted: false,
            strict_policy: true,
        },
        &cancel,
        BackupSource {
            gate: &gate,
            caller: Caller::Background,
        },
    );
    let blocked =
        crate::megolm_replay::with_stalled_ledger(ctx.store, account, Box::pin(sweep)).await;
    assert_eq!(blocked.attempted, 1);
    assert_eq!(blocked.startup_marked, 0);
    assert!(blocked.attempted_row_ids.is_empty());
    let retry = ctx
        .store
        .pending_utds_for_startup_attempt(account, false, true)
        .await
        .unwrap();
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].id, order);
    assert_eq!(receiver.counts().await, before);
    assert_eq!(read().await.utd_reason, mismatch);
    assert!(frames.try_recv().is_err());

    drain().await;
    // A repeated key notification must neither recover nor publish twice.
    drain().await;
    let recovered = read().await;
    assert!(recovered.utd_reason.is_none());
    assert_eq!(recovered.sender_trust.as_deref(), Some(MISMATCHED_SENDER));
    assert_eq!(
        recovered.decrypted_body_text.as_deref(),
        Some("encrypted fixture")
    );
    assert_eq!(receiver.counts().await, (1, before.1 + 1));
    assert!(
        matches!(frames.try_recv(), Ok(LiveFrame::EventDecrypted(frame))
        if frame.arrival_order == order && frame.event_id == "$bridge" && frame.account_id == account)
    );
    assert!(frames.try_recv().is_err());
    ctx.store.delete_account_row(account).await.unwrap();
}

pub(super) async fn exercise(
    client: &AccountClient,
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
        client,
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
        receiver.linked(raw, "$wrong").await.0,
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
    let conflict = receiver.recover(receiver.pending("$replay").await).await;
    assert_eq!(conflict.decrypted, 0);
    assert_eq!(conflict.still_refused, 0);
    let rejected = receiver
        .store
        .get_event(account, "$replay")
        .await
        .unwrap()
        .unwrap();
    assert!(rejected.content.is_none());
    assert_eq!(
        rejected.utd_reason,
        Some(UtdReason::new(UtdReasonKind::Other))
    );
    assert!(frames.try_recv().is_err());

    // The first history/live writer after a card still owes the transition.
    let order = receiver.persist(raw).await;
    let before = receiver.counts().await;
    let original = receiver.pending("$bridge").await;
    let mut repeated = original.clone();
    repeated.raw_event = duplicate;
    let (a, b) = tokio::join!(receiver.recover(original), receiver.recover(repeated));
    assert_eq!(a.decrypted + b.decrypted, 1);
    assert_eq!([a.attempted_row_ids, b.attempted_row_ids].concat(), [order]);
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
    let pending = receiver.pending("$pending").await;
    assert_eq!(receiver.recover(pending.clone()).await.still_refused, 1);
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
    assert_eq!(receiver.recover(pending).await.decrypted, 1);
    assert!(matches!(
        frames.try_recv(),
        Ok(LiveFrame::EventDecrypted(_))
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
    assert_eq!(receiver.card(raw).await, Admission::Ineligible);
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
    let gone = receiver.pending("$gone").await;
    // A separate redaction leaves the pending row in place. Classify its
    // SDK refusal once so the default startup sweep can skip it next time.
    let result = receiver.recover(gone.clone()).await;
    assert_eq!(result.decrypted, 0);
    assert_eq!(result.still_refused, 1);
    assert_eq!(result.attempted_row_ids, [gone.id]);
    assert!(receiver.pending("$gone").await.trust_refused);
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
    // Even identical ciphertext and a restored selection cannot authorize
    // an old attempt against a new row after a purge.
    let replacement = receiver.pending("$gone").await;
    assert_ne!(gone.id, replacement.id);
    let stale = receiver.recover(gone).await;
    assert!(stale.attempted_row_ids.is_empty());
    assert_eq!(receiver.counts().await.0, count);
    assert!(frames.try_recv().is_err());
    assert_eq!(receiver.recover(replacement).await.decrypted, 1);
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

async fn setup_ingestion<'a>(
    client: &'a AccountClient,
    room: &'a AccountClient<Room>,
    bridge: &UserId,
    store: Store,
    account: Uuid,
) -> (
    Receiver<'a>,
    crate::engine::PersistContext,
    broadcast::Receiver<LiveFrame>,
) {
    use crate::redecrypt::sdk_replay::{install_ingestion, Ingestion};
    let (ctx, frames) = install_ingestion(client, &store, account, Ingestion::BridgeSpike);
    let receiver = Receiver {
        client,
        room,
        account,
        store,
        live: ctx.live_tx.clone(),
    };
    receiver
        .persist(&json!({
            "type":"m.room.message","event_id":"$seed", "sender":bridge, "origin_server_ts":0,
            "content":{"msgtype":"m.text","body":"seed"}
        }))
        .await;
    (receiver, ctx, frames)
}

pub(super) async fn ingest(
    client: &AccountClient,
    room: &AccountClient<Room>,
    bridge: &UserId,
    outbound: &mut GroupSession,
    delayed: TimelineEvent,
    store: Store,
    account: Uuid,
) {
    use crate::redecrypt::sdk_replay::{decrypt_packet, sync};
    use matrix_sdk::ruma::event_id;
    let (receiver, ctx, mut frames) = setup_ingestion(client, room, bridge, store, account).await;
    let room_id = room.room_id();
    assert!(receiver
        .store
        .set_room_bridge(account, room_id.as_str(), bridge.as_str())
        .await
        .unwrap());

    sync(client, room_id).await;
    let read = async |id: &str| {
        receiver
            .store
            .get_event(account, id)
            .await
            .unwrap()
            .unwrap()
    };
    let live = read("$bridge").await;
    assert_eq!(live.sender_trust.as_deref(), Some(MISMATCHED_SENDER));
    assert_eq!(
        live.decrypted_body_text.as_deref(),
        Some("encrypted fixture")
    );
    assert!(live.utd_reason.is_none());
    assert!(matches!(frames.try_recv(), Ok(LiveFrame::Timeline(frame))
        if frame.event_id == "$bridge" && frame.content.is_none() && frame.arrival_order == live.id));
    assert!(
        matches!(frames.try_recv(), Ok(LiveFrame::EventDecrypted(frame))
        if frame.event_id == "$bridge" && frame.arrival_order == live.id)
    );
    assert!(frames.try_recv().is_err());
    let cache = client.event_cache().unwrap();
    let (events, _handles) = cache.room(room_id).await.unwrap();
    let cached = events
        .find_event(event_id!("$bridge"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        super::super::utd_reason(&cached),
        Some(UtdReason::sender_not_trusted(MISMATCHED_SENDER))
    );
    assert_eq!(receiver.counts().await.0, 1);

    // Block only the selection recheck. The pending inserts can commit,
    // but the pager must hold its cursor until admission can finish.
    receiver
        .with_locked_selection(crate::backfill::assert_replay_page(&ctx, room, false))
        .await;
    let pending = read("$history").await;
    assert!(pending.content.is_none() && pending.utd_reason.is_none());
    assert_eq!(receiver.counts().await.0, 1);
    assert!(frames.try_recv().is_err());
    // A refreshed age is harmless. Substituting a different ciphertext
    // with the same ID or presenting a redaction marker is not.
    let original = receiver.pending("$history").await.raw_event;
    let mut changed = original.clone();
    changed["content"]["ciphertext"] =
        receiver.pending("$replay").await.raw_event["content"]["ciphertext"].clone();
    let mut redacted = original.clone();
    redacted["unsigned"]["redacted_because"] = json!({"event_id":"$gone"});
    for altered in [changed, redacted] {
        let event = decrypt_packet(room, altered).await;
        let skipped = crate::engine::persist_backfilled_event(&ctx, room, &event, None)
            .await
            .unwrap();
        assert!(!skipped.created && skipped.utd.is_none());
        assert_eq!(receiver.pending("$history").await.raw_event, original);
        assert_eq!(receiver.counts().await.0, 1);
    }
    crate::backfill::assert_replay_page(&ctx, room, true).await;
    let recovered = read("$history").await;
    assert_eq!(recovered.id, pending.id);
    assert_eq!(recovered.sender_trust.as_deref(), Some(MISMATCHED_SENDER));
    assert_eq!(
        recovered.decrypted_body_text.as_deref(),
        Some("encrypted fixture")
    );
    assert!(recovered.utd_reason.is_none());
    let rejected = read("$replay").await;
    assert!(rejected.content.is_none());
    assert_eq!(
        rejected.utd_reason,
        Some(UtdReason::new(UtdReasonKind::Other))
    );
    assert_eq!(receiver.counts().await.0, 2);
    assert!(
        matches!(frames.try_recv(), Ok(LiveFrame::EventDecrypted(frame))
        if frame.event_id == "$history" && frame.arrival_order == pending.arrival_order)
    );
    assert!(frames.try_recv().is_err());

    // Fresh history is silent, including on exact repeat. No extra
    // reservation or search work may appear on the second delivery.
    let raw: Value = serde_json::from_str(cached.raw().json().get()).unwrap();
    let packet = encrypted_event(
        room_id,
        "$fresh",
        outbound,
        raw["content"]["sender_key"].as_str().unwrap(),
    );
    let event = decrypt_packet(room, packet).await;
    let persist = || crate::engine::persist_backfilled_event(&ctx, room, &event, None);
    let first = persist().await.unwrap();
    assert!(first.created && first.utd.is_none());
    assert_eq!(
        read("$fresh").await.sender_trust.as_deref(),
        Some(MISMATCHED_SENDER)
    );
    let before = receiver.counts().await;
    assert_eq!(before.0, 3);
    let repeat = persist().await.unwrap();
    assert!(!repeat.created && repeat.utd.is_none());
    assert_eq!(receiver.counts().await, before);
    assert!(frames.try_recv().is_err());

    // Feed the page watch the arrival that raced persistence. Its session
    // drain has to use the same paired client as an immediate admission.
    let arrival = vec![(room_id.to_owned(), outbound.session_id())];
    let watch =
        crate::redecrypt::KeyArrivalWatch::from_stream(Box::pin(futures_util::stream::iter([
            Some(arrival),
        ])));
    crate::backfill::assert_key_arrival_page(&ctx, room, delayed, watch).await;
    let delayed = read("$delayed").await;
    assert_eq!(delayed.sender_trust.as_deref(), Some(MISMATCHED_SENDER));
    assert!(delayed.utd_reason.is_none());
    assert!(
        matches!(frames.try_recv(), Ok(LiveFrame::EventDecrypted(frame))
        if frame.event_id == "$delayed" && frame.arrival_order == delayed.id)
    );
    assert!(frames.try_recv().is_err());
    assert_eq!(receiver.counts().await.0, 4);
    receiver.store.delete_account_row(account).await.unwrap();
}

pub(super) async fn linked(
    client: &AccountClient,
    room: &AccountClient<Room>,
    bridge: &UserId,
    served: &std::sync::Mutex<Value>,
    (outbound, mut native): (&mut GroupSession, GroupSession),
    store: Store,
    account: Uuid,
) {
    use crate::linked_event::{LinkedEvent, LinkedEventError, LinkedEventReader};
    use crate::manager::ClientManager;
    use crate::redecrypt::sdk_replay::decrypt_packet;

    let raw = served.lock().unwrap().clone();
    let room_id = room.room_id().as_str();
    let manager = ClientManager::new(store.clone(), Default::default());
    let sdk = LinkedEventReader::new(store.clone(), manager.clone(), manager.homeserver_gates());
    let mut reader = sdk.clone();
    reader.bridge_spike = true;
    let read = |id| Box::pin(reader.read(account, room_id, id));
    let withheld = |card: LinkedEvent| {
        assert_eq!(card.event_type, "m.room.encrypted");
        assert!(card.body.is_none() && card.content.is_none() && card.relates_to.is_none());
        assert!(card.sender_trust.is_none() && !card.sender_mismatch && !card.edited);
    };
    assert_eq!(
        read("$bridge").await,
        Err(LinkedEventError::NotConnected(account))
    );
    manager
        .inject_account_for_test(account, client.clone())
        .await;
    assert_eq!(
        reader.read(account, "!other:localhost", "$bridge").await,
        Err(LinkedEventError::NotFound)
    );
    let (receiver, ctx, mut frames) = setup_ingestion(client, room, bridge, store, account).await;
    let before = receiver.counts().await;
    withheld(read("$bridge").await.unwrap());
    let select = || {
        receiver
            .store
            .set_room_bridge(account, room_id, bridge.as_str())
    };
    assert!(select().await.unwrap());
    // Even with a selection and signed device, a normal reader uses only the SDK.
    withheld(sdk.read(account, room_id, "$bridge").await.unwrap());
    assert!(matches!(
        read("$other").await,
        Err(LinkedEventError::Upstream(_))
    ));
    let serve = |packet: Value| *served.lock().unwrap() = packet;
    let mut redacted = raw.clone();
    redacted["unsigned"] = json!({"redacted_because":{"event_id":"$gone"}});
    serve(redacted);
    let masked = read("$bridge").await.unwrap();
    assert!(masked.redacted);
    withheld(masked);
    serve(raw.clone());
    assert_eq!(
        receiver.with_locked_selection(read("$bridge")).await,
        Err(LinkedEventError::ReplayUnavailable)
    );
    assert_eq!(receiver.counts().await, before);

    let card = read("$bridge").await.unwrap();
    assert_eq!(card.event_id, "$bridge");
    assert_eq!(card.sender, raw["sender"]);
    assert_eq!(card.event_type, "m.room.message");
    assert_eq!(card.body.as_deref(), Some("encrypted fixture"));
    assert_eq!(card.sender_trust.as_deref(), Some(MISMATCHED_SENDER));
    assert!(card.sender_mismatch && !card.edited);
    assert!(receiver
        .store
        .get_event(account, "$bridge")
        .await
        .unwrap()
        .is_none());
    assert_eq!(receiver.counts().await, (1, before.1));

    // Neither a plaintext substitution nor a bridge-encrypted edit can
    // replace the original or claim a second index through its bundle.
    let edit = json!({
        "event_id":"$edit", "type":"m.room.message", "sender":raw["sender"],
        "room_id":room_id, "origin_server_ts":2,
        "content":{"msgtype":"m.text","body":"* changed",
            "m.relates_to":{"rel_type":"m.replace","event_id":"$bridge"},
            "m.new_content":{"msgtype":"m.text","body":"changed"}}
    });
    let mut encrypted = raw.clone();
    encrypted["event_id"] = json!("$edit");
    encrypted["content"]["ciphertext"] = json!(outbound.encrypt(edit.to_string()).to_base64());
    for replacement in [edit.clone(), encrypted] {
        let mut repeated = raw.clone();
        repeated["unsigned"] = json!({"age":9,"m.relations":{"m.replace":replacement}});
        serve(repeated);
        assert_eq!(read("$bridge").await.unwrap(), card);
    }
    assert_eq!(receiver.counts().await, (1, before.1));

    // A real SDK-accepted edit has its own replay binding and verdict.
    // It cannot clear the original's sender mismatch.
    let mut native_edit = raw.clone();
    native_edit["event_id"] = json!("$edit");
    native_edit["content"] = json!({
        "algorithm":"m.megolm.v1.aes-sha2", "session_id":native.session_id(),
        "ciphertext":native.encrypt(edit.to_string()).to_base64()
    });
    let mut edited = raw.clone();
    edited["unsigned"] = json!({"m.relations":{"m.replace":native_edit}});
    serve(edited);
    withheld(sdk.read(account, room_id, "$bridge").await.unwrap());
    assert_eq!(receiver.counts().await, (1, before.1));
    let updated = read("$bridge").await.unwrap();
    assert!(updated.edited && updated.sender_mismatch);
    assert_eq!(updated.body.as_deref(), Some("changed"));
    // The device is cross-signed but the receiving user has not verified its owner.
    assert_eq!(updated.sender_trust.as_deref(), Some("unverified"));
    let mut alias = raw.clone();
    alias["event_id"] = json!("$alias");
    serve(alias);
    withheld(read("$alias").await.unwrap());
    serve(raw.clone());
    assert!(receiver
        .store
        .clear_room_bridge(account, room_id)
        .await
        .unwrap());
    withheld(read("$bridge").await.unwrap());
    assert!(select().await.unwrap());
    assert_eq!(receiver.counts().await, (2, before.1));
    assert!(frames.try_recv().is_err());

    // The remote reservation must allow a subsequent real history write.
    // Once the event exists, an in-flight remote read cannot override it.
    let page = decrypt_packet(room, raw).await;
    let written = crate::engine::persist_backfilled_event(&ctx, room, &page, None)
        .await
        .unwrap();
    assert!(written.created && written.utd.is_none());
    let stored = receiver
        .store
        .get_event(account, "$bridge")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.sender_trust, card.sender_trust);
    assert_eq!(stored.decrypted_body_text, card.body);
    withheld(read("$bridge").await.unwrap());
    assert_eq!(receiver.counts().await.0, 2);
    assert!(frames.try_recv().is_err());
    receiver.store.delete_account_row(account).await.unwrap();
}

/// Simulate an idle selection with a mismatch that subscription reconciliation
/// needs to revisit. The watcher must poll the stream while the write is blocked.
async fn check_blocked_subscription(receiver: &Receiver<'_>, bot: &UserId) {
    use crate::redecrypt::trust::RetryMode;
    use futures_util::{stream, StreamExt};
    use tokio_util::sync::CancellationToken;

    let ctx = receiver.context();
    let room_id = receiver.room.room_id().as_str();
    query("UPDATE room_bridges SET retry_at=NULL WHERE account_id=$1 AND room_id=$2")
        .bind(ctx.account_id)
        .bind(room_id)
        .execute(ctx.store.pool())
        .await
        .unwrap();
    let (sent, received) = tokio::sync::oneshot::channel();
    let user = bot.to_owned();
    let updates = stream::once(async move {
        sent.send(()).unwrap();
        vec![user]
    })
    .chain(stream::pending())
    .boxed();
    let mode = RetryMode::SenderUpdates(Some(updates));
    let cancel = CancellationToken::new();
    receiver
        .with_locked_selection(async {
            let check = async {
                tokio::time::timeout(std::time::Duration::from_secs(3), received)
                    .await
                    .expect("trust stream stalled behind the selection lock")
                    .unwrap();
                cancel.cancel();
            };
            tokio::join!(Box::pin(mode.run(receiver.client, &ctx, &cancel)), check);
        })
        .await;
}

/// Exercise the supervised strict-mode driver with real SDK trust streams.
/// Neither ciphertext claims the bot as its sender.
pub(super) async fn trust_changes(
    client: &AccountClient,
    room: &AccountClient<Room>,
    store: Store,
    account: Uuid,
    [first, second]: [&Value; 2],
    bot: &UserId,
    sign_device: impl std::future::Future,
) {
    use crate::redecrypt::trust::RetryMode;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    let (live, mut frames) = broadcast::channel(8);
    let receiver = Receiver {
        client,
        room,
        account,
        store,
        live,
    };
    let ctx = receiver.context();
    let room_id = room.room_id().as_str();
    let select = async |user: &str| {
        assert!(ctx
            .store
            .set_room_bridge(account, room_id, user)
            .await
            .unwrap());
    };
    let pending = async |raw: &Value| {
        assert_ne!(raw["sender"], bot.as_str());
        let order = receiver.persist(raw).await;
        let id = raw["event_id"].as_str().unwrap();
        let result = receiver.recover(receiver.pending(id).await).await;
        assert_eq!(result.still_refused, 1);
        assert_eq!(
            ctx.store
                .get_event(account, id)
                .await
                .unwrap()
                .unwrap()
                .utd_reason,
            Some(UtdReason::sender_not_trusted(MISMATCHED_SENDER))
        );
        ctx.store
            .mark_utd_startup_redecrypt_attempted(account, &[order])
            .await
            .unwrap();
        order
    };
    // A finished pass either cleared the checkpoint or scheduled a delay.
    let wait_for_pass = async || loop {
        let idle: Option<bool> = query_scalar(
            "SELECT retry_at IS NULL FROM room_bridges WHERE account_id=$1 AND room_id=$2 \
                 AND (retry_at IS NULL OR retry_at > now())",
        )
        .bind(account)
        .bind(room_id)
        .fetch_optional(ctx.store.pool())
        .await
        .unwrap();
        if let Some(idle) = idle {
            return idle;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    let order = pending(first).await;
    select(bot.as_str()).await;
    Box::pin(check_blocked_subscription(&receiver, bot)).await;
    assert!(ctx.store.clear_room_bridge(account, room_id).await.unwrap());
    select(bot.as_str()).await;
    let mode = RetryMode::prepare(client, true, account).await;
    let cancel = CancellationToken::new();
    let exercise = async {
        // Let the first pass finish while the device is still unsigned.
        assert!(wait_for_pass().await);
        assert!(frames.try_recv().is_err());
        assert_eq!(receiver.counts().await.0, 0);
        sign_device.await;
        assert!(
            matches!(frames.recv().await.unwrap(), LiveFrame::EventDecrypted(f)
            if f.account_id == account && f.room_id == room_id && f.event_id == "$bridge" && f.arrival_order == order)
        );
        assert!(wait_for_pass().await);

        // No more trust changes. Switching from the wrong bot must trigger
        // recovery by itself, even for a row already attempted at startup.
        select("@other:localhost").await;
        let order = pending(second).await;
        assert!(wait_for_pass().await);
        assert!(frames.try_recv().is_err());
        // Force admission to time out after its tentative replay claim.
        // The next pass must need no new trust update or policy write.
        let before = receiver.counts().await;
        let mut lock = ctx.store.pool().begin().await.unwrap();
        query("SELECT 1 FROM events WHERE account_id=$1 AND id=$2 FOR UPDATE")
            .bind(account)
            .bind(order)
            .fetch_one(&mut *lock)
            .await
            .unwrap();
        select(bot.as_str()).await;
        assert!(!wait_for_pass().await, "failed write lost its checkpoint");
        assert_eq!(receiver.counts().await, before);
        assert!(frames.try_recv().is_err());
        lock.rollback().await.unwrap();
        assert!(
            matches!(frames.recv().await.unwrap(), LiveFrame::EventDecrypted(f)
            if f.event_id == "$selection" && f.arrival_order == order)
        );
        assert!(wait_for_pass().await);
        assert!(frames.try_recv().is_err());
        cancel.cancel();
    };
    tokio::time::timeout(Duration::from_secs(40), async {
        tokio::join!(
            Box::pin(mode.run(client, &ctx, &cancel)),
            Box::pin(exercise)
        );
    })
    .await
    .unwrap();
    for id in ["$bridge", "$selection"] {
        let event = ctx.store.get_event(account, id).await.unwrap().unwrap();
        assert_eq!(event.sender_trust.as_deref(), Some(MISMATCHED_SENDER));
        assert_eq!(
            event.decrypted_body_text.as_deref(),
            Some("encrypted fixture")
        );
    }
    assert_eq!(receiver.counts().await.0, 2);
    receiver.store.delete_account_row(account).await.unwrap();
}
