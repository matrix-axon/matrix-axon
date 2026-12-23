//! Run real SDK decryption before and after event dispatch. Exercise the
//! production Postgres callback separately so the SDK contract runs in CI.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Json, Router};
use futures_util::future::BoxFuture;
use matrix_sdk::cross_process_lock::CrossProcessLockConfig;
use matrix_sdk::event_cache::DecryptionRetryRequest;
use matrix_sdk::ruma::{event_id, room_id, RoomId};
use matrix_sdk::Client;
use matrix_sdk_base::crypto::olm::InboundGroupSession;
use matrix_sdk_base::crypto::store::{types::Changes, CryptoStore, MemoryStore};
use matrix_sdk_base::crypto::vodozemac::megolm::{GroupSession, MegolmMessage, SessionConfig};
use matrix_sdk_base::crypto::{MegolmReplayCheck, MegolmReplayGuard};
use matrix_sdk_base::store::StoreConfig;
use serde_json::{json, Value};

use super::backup_gate_tests::client_with_homeserver;
use super::key_arrival_tests::{encrypted_event, inbound_session};
use crate::linked_event::LinkedEventError;

pub(super) async fn decrypt_packet(
    room: &matrix_sdk::Room,
    packet: Value,
) -> matrix_sdk::deserialized_responses::TimelineEvent {
    crate::backfill::decrypt_paged_event(room, serde_json::from_value(packet).unwrap())
        .await
        .unwrap()
}

#[derive(Default)]
struct Capture(Mutex<Vec<(String, u32, Vec<u8>)>>);

impl MegolmReplayGuard for Capture {
    fn check<'a>(&'a self, check: MegolmReplayCheck<'a>) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            assert_eq!(check.user_id.as_str(), "@backup:localhost");
            assert_eq!(check.device_id.as_str(), "BACKUPDEV");
            assert_eq!(check.room_id.as_str(), "!replay:localhost");
            assert_eq!(check.sender.as_str(), "@unknown:localhost");
            assert_eq!(u64::from(check.origin_server_ts.0), 1);
            self.0.lock().unwrap().push((
                check.event_id.to_string(),
                check.message_index,
                check.message.to_bytes(),
            ));
            matches!(check.event_id.as_str(), "$live" | "$late" | "$edit")
        })
    }
}

pub(super) fn server(room: &RoomId, timeline: Vec<Value>, history: Vec<Value>) -> Router {
    let joined = json!({"room_id":room});
    let page = json!({"start":"start","end":"next","chunk":history});
    let age = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let response = json!({"pos":"1","lists":{},"rooms":{(room.as_str()):{
        "initial":true,"required_state":[{
            "type":"m.room.member","state_key":"@backup:localhost",
            "sender":"@backup:localhost","event_id":"$join","origin_server_ts":1,
            "content":{"membership":"join"}
        }],
        "timeline":timeline
    }}});
    Router::new().fallback(move |uri: axum::http::Uri| {
        let body = if uri.path().ends_with("/sync") {
            response.clone()
        } else if uri.path().ends_with("/messages") {
            let mut page = page.clone();
            let age = age.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            for event in page["chunk"].as_array_mut().unwrap() {
                event["unsigned"]["age"] = json!(age);
            }
            page
        } else if uri.path().ends_with("/join") || uri.path().contains("/join/") {
            joined.clone()
        } else {
            json!({})
        };
        async move { Json(body) }
    })
}

pub(super) async fn sync(client: &Client, room: &RoomId) {
    let sync = client
        .sliding_sync("replay")
        .unwrap()
        .build()
        .await
        .unwrap();
    sync.add_room_subscriptions(&[room], None, false);
    tokio::time::timeout(Duration::from_secs(10), sync.sync_once())
        .await
        .unwrap()
        .unwrap();
}

struct Fixture {
    outbound: GroupSession,
    session: InboundGroupSession,
    live: Value,
    alias: Value,
    late_session: InboundGroupSession,
    late: Value,
}

fn fixture(room_id: &RoomId) -> Fixture {
    let mut outbound = GroupSession::new(SessionConfig::version_1());
    let session = inbound_session(room_id, &outbound);
    let sender_key = session.sender_key().to_base64();
    let live = encrypted_event(room_id, "$live", &mut outbound, &sender_key);
    let mut alias = live.clone();
    alias["event_id"] = json!("$alias");
    let mut delayed = GroupSession::new(SessionConfig::version_1());
    let late_session = inbound_session(room_id, &delayed);
    let late = encrypted_event(
        room_id,
        "$late",
        &mut delayed,
        &late_session.sender_key().to_base64(),
    );
    Fixture {
        outbound,
        session,
        live,
        alias,
        late_session,
        late,
    }
}

#[tokio::test]
async fn sdk_replay_checks_live_history_bundles_and_cache_recovery() {
    let room_id = room_id!("!replay:localhost");
    let Fixture {
        mut outbound,
        session,
        live,
        alias,
        late_session,
        late,
    } = fixture(room_id);
    let sender_key = session.sender_key().to_base64();
    let late_id = late_session.session_id().to_owned();
    let capture = Arc::new(Capture::default());
    let store = Arc::new(MemoryStore::new());
    store
        .save_changes(Changes {
            inbound_group_sessions: vec![session],
            ..Default::default()
        })
        .await
        .unwrap();
    let builder = Client::builder().store_config(
        StoreConfig::new(CrossProcessLockConfig::SingleProcess)
            .crypto_store(store.clone())
            .replay_guard(capture.clone()),
    );
    let client = client_with_homeserver(
        builder,
        server(room_id, vec![live.clone(), alias.clone(), late], vec![]),
    )
    .await;
    sync(&client, room_id).await;
    let room = client.get_room(room_id).unwrap();
    let cache = client.event_cache().unwrap();
    let (events, _handles) = cache.room(room_id).await.unwrap();
    let live_event = events
        .find_event(event_id!("$live"))
        .await
        .unwrap()
        .unwrap();
    assert!(super::extract_decrypted(&live_event).is_some());
    let rejected = events
        .find_event(event_id!("$alias"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        super::utd_reason(&rejected).unwrap().kind,
        axon_core::UtdReasonKind::Other
    );
    let pending = events
        .find_event(event_id!("$late"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        super::utd_reason(&pending).unwrap().kind,
        axon_core::UtdReasonKind::MissingKey
    );
    let bytes = MegolmMessage::from_base64(live["content"]["ciphertext"].as_str().unwrap())
        .unwrap()
        .to_bytes();
    {
        let calls = capture.0.lock().unwrap();
        assert_eq!(calls[0], ("$live".into(), 0, bytes));
        assert!(calls.iter().any(|(id, _, _)| id == "$alias"));
        assert!(!calls.iter().any(|(id, _, _)| id == "$late"));
    }

    let mut bundled = live.clone();
    let mut thread = alias;
    thread["event_id"] = json!("$thread");
    let edit = encrypted_event(room_id, "$edit", &mut outbound, &sender_key);
    bundled["unsigned"] = json!({"m.relations":{"m.replace":edit,"m.thread":{"latest_event":thread,"count":1,"current_user_participated":false}}});
    let decrypted = decrypt_packet(&room, bundled).await;
    assert!(
        super::extract_decrypted(&decrypted).is_some(),
        "bundled parent was not decrypted"
    );
    let raw: Value = serde_json::from_str(decrypted.raw().json().get()).unwrap();
    let relations = &raw["unsigned"]["m.relations"];
    assert_eq!(relations["m.replace"]["type"], "m.room.message");
    assert_eq!(
        relations["m.thread"]["latest_event"]["type"],
        "m.room.encrypted"
    );
    assert!(capture
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|(id, i, _)| id == "$edit" && *i == 1));

    assert!(capture
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|(id, i, _)| id == "$thread" && *i == 0));

    // A parseable packet with a damaged signature still exposes an index.
    // It must never reach the guard, even when the room and session match.
    let mut damaged = live.clone();
    damaged["event_id"] = json!("$damaged");
    let mut bytes = MegolmMessage::from_base64(live["content"]["ciphertext"].as_str().unwrap())
        .unwrap()
        .to_bytes();
    *bytes.last_mut().unwrap() ^= 1;
    damaged["content"]["ciphertext"] =
        json!(MegolmMessage::from_bytes(&bytes).unwrap().to_base64());
    let wrong = encrypted_event(
        room_id!("!other:localhost"),
        "$wrong",
        &mut outbound,
        &sender_key,
    );
    let mut malformed = wrong.clone();
    malformed["content"]["ciphertext"] = json!("invalid");
    for packet in [damaged, wrong, malformed] {
        let rejected = decrypt_packet(&room, packet).await;
        assert!(super::extract_decrypted(&rejected).is_none());
    }
    assert!(!capture
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|(id, _, _)| id == "$wrong" || id == "$damaged"));

    store
        .save_changes(Changes {
            inbound_group_sessions: vec![late_session],
            ..Default::default()
        })
        .await
        .unwrap();
    cache.request_decryption(DecryptionRetryRequest {
        room_id: room_id.to_owned(),
        utd_session_ids: [late_id].into(),
        refresh_info_session_ids: Default::default(),
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events
                .find_event(event_id!("$late"))
                .await
                .unwrap()
                .unwrap();
            if super::extract_decrypted(&event).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("cache should recover the late key");
    assert!(capture
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|(id, _, _)| id == "$late"));
}

pub(super) enum Ingestion {
    Sdk,
    BridgeSpike,
}

pub(super) fn install_ingestion(
    client: &crate::client::AccountClient,
    store: &axon_store::Store,
    account_id: uuid::Uuid,
    mode: Ingestion,
) -> (
    crate::engine::PersistContext,
    tokio::sync::broadcast::Receiver<axon_core::LiveFrame>,
) {
    use crate::engine::{persist_timeline_event, PersistContext};
    let (live_tx, frames) = tokio::sync::broadcast::channel(8);
    let mut ingestion = client.for_ingestion(account_id);
    ingestion.bridge_spike = matches!(mode, Ingestion::BridgeSpike);
    let ctx = PersistContext {
        ingestion,
        store: store.clone(),
        account_id,
        room_details: crate::room_details::RoomDetailsChanges::new(account_id, live_tx.clone()),
        live_tx,
        index: None,
        local_user_id: Arc::from(client.user_id().unwrap().as_str()),
        purge_on_leave: false,
        state_redaction_tx: tokio::sync::mpsc::channel(1).0,
        gaps: None,
    };
    client.add_event_handler_context(ctx.clone());
    client.add_event_handler(persist_timeline_event);
    (ctx, frames)
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn sdk_replay_live_storage_history_and_recovery() {
    use crate::engine::persist_backfilled_event;
    use axon_core::LiveFrame;
    use axon_store::Store;
    use sqlx_core::{query::query, query_scalar::query_scalar};

    let store = Store::connect(&std::env::var("DATABASE_URL").unwrap(), 3)
        .await
        .unwrap();
    let user = "@backup:localhost";
    let account_id = store
        .upsert_account(
            user,
            &format!("https://{}.example.org", uuid::Uuid::new_v4()),
        )
        .await
        .unwrap()
        .account_id;
    query("UPDATE accounts SET device_id='BACKUPDEV' WHERE account_id=$1")
        .bind(account_id)
        .execute(store.pool())
        .await
        .unwrap();
    let room_id = room_id!("!replay:localhost");
    let Fixture {
        mut outbound,
        session,
        live,
        alias,
        late_session,
        late,
    } = fixture(room_id);
    let sender_key = session.sender_key().to_base64();
    let late_id = late_session.session_id().to_owned();

    let dir = tempfile::tempdir().unwrap();
    let config = crate::client::sqlite_config(dir.path(), &uuid::Uuid::new_v4().to_string());
    let historical = encrypted_event(room_id, "$history", &mut outbound, &sender_key);
    let builder = super::backup_gate_tests::homeserver_builder(
        Client::builder(),
        server(
            room_id,
            vec![live.clone(), alias.clone(), late],
            vec![historical, alias],
        ),
    )
    .await;
    let client = crate::client::build_account_client(
        builder,
        &config,
        crate::megolm_replay::guard(account_id, &store),
    )
    .await
    .unwrap();
    super::backup_gate_tests::restore_test_session(&client).await;
    let crypto = client.crypto_store_for_test();
    crypto
        .save_changes(Changes {
            inbound_group_sessions: vec![session],
            ..Default::default()
        })
        .await
        .unwrap();
    let (ctx, mut frames) = install_ingestion(&client, &store, account_id, Ingestion::Sdk);
    sync(&client, room_id).await;
    let room = client.room(room_id).unwrap();
    for (id, visible) in [("$live", true), ("$alias", false), ("$late", false)] {
        let LiveFrame::Timeline(frame) = frames.try_recv().unwrap() else {
            panic!("missing timeline frame")
        };
        assert_eq!(frame.event_id, id);
        assert_eq!(frame.content.is_some(), visible);
        let stored = store.get_event(account_id, id).await.unwrap().unwrap();
        assert_eq!(stored.content.is_some(), visible);
        assert_eq!(stored.sender_trust, frame.sender_trust);
        assert_eq!(stored.sender_trust.is_some(), visible);
    }
    let count = || async {
        query_scalar::<_, i64>("SELECT count(*) FROM megolm_replay WHERE account_id=$1")
            .bind(account_id)
            .fetch_one(store.pool())
            .await
            .unwrap()
    };
    assert_eq!(count().await, 1);
    // Keep concurrent SDK decrypt futures off the test thread's stack.
    let card = |id, packet| {
        Box::pin(crate::linked_event::decrypt_linked_event(
            &room,
            id,
            serde_json::from_value(packet).unwrap(),
            None,
        ))
    };
    let mut linked = encrypted_event(room_id, "$card", &mut outbound, &sender_key);
    assert!(card(event_id!("$different"), linked.clone()).await.is_err());
    let mut wrong_room = linked.clone();
    wrong_room["room_id"] = json!("!wrong:localhost");
    assert!(card(event_id!("$card"), wrong_room).await.is_err());
    assert_eq!(count().await, 1);
    assert!(card(event_id!("$card"), linked.clone())
        .await
        .unwrap()
        .content
        .is_some());
    assert!(store
        .get_event(account_id, "$card")
        .await
        .unwrap()
        .is_none());
    let mut changed = linked.clone();
    changed["origin_server_ts"] = json!(2);
    assert!(card(event_id!("$card"), changed)
        .await
        .unwrap()
        .content
        .is_none());
    let history = decrypt_packet(&room, live.clone()).await;
    assert!(super::extract_decrypted(&history).is_some());
    assert!(
        !persist_backfilled_event(&ctx, &room, &history, None)
            .await
            .unwrap()
            .created
    );
    assert_eq!(count().await, 2);
    // An ordinary history page can supply a reason only for an exact
    // repeat of a pending envelope. The bridge fixture opts into looser
    // matching for refreshed metadata.
    let pending = store
        .pending_utds_for_session(account_id, room_id.as_str(), &late_id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let repeat = decrypt_packet(&room, pending.raw_event.clone()).await;
    let exact = persist_backfilled_event(&ctx, &room, &repeat, None)
        .await
        .unwrap();
    assert!(!exact.created);
    let (row, reason) = exact.utd.unwrap();
    assert_eq!(row.id, pending.id);
    assert_eq!(reason.kind, axon_core::UtdReasonKind::MissingKey);
    let mut refreshed_page = Vec::new();
    for (field, value) in [
        ("unsigned", json!({"age": 101})),
        ("sticky", json!(true)),
        ("msc4354_sticky", json!(true)),
    ] {
        let mut refreshed = pending.raw_event.clone();
        refreshed[field] = value;
        refreshed_page.push((field, decrypt_packet(&room, refreshed).await));
    }

    // No reservation exists for the pending message. A different packet
    // with a known key must not take its ID before the original key arrives.
    let substitute = encrypted_event(room_id, "$late", &mut outbound, &sender_key);
    let rejected = decrypt_packet(&room, substitute.clone()).await;
    assert!(super::extract_decrypted(&rejected).is_none());
    let skipped = persist_backfilled_event(&ctx, &room, &rejected, None)
        .await
        .unwrap();
    assert!(!skipped.created && skipped.utd.is_none());
    assert_eq!(count().await, 2);
    assert_eq!(
        store
            .get_event(account_id, "$late")
            .await
            .unwrap()
            .unwrap()
            .utd_reason
            .unwrap()
            .kind,
        axon_core::UtdReasonKind::MissingKey
    );

    // Late key recovery races the SDK's cache recovery, and either may claim
    // first. Only the pending-row winner commits the content and its trust.
    crypto
        .save_changes(Changes {
            inbound_group_sessions: vec![late_session],
            ..Default::default()
        })
        .await
        .unwrap();
    // The page missed the key, but any accidental recheck now succeeds.
    // Metadata-only changes must neither supply a reason nor recover the row.
    for (field, repeat) in refreshed_page {
        let skipped = persist_backfilled_event(&ctx, &room, &repeat, None)
            .await
            .unwrap();
        assert!(!skipped.created && skipped.utd.is_none(), "{field}");
    }
    assert!(frames.try_recv().is_err());
    let remaining = store
        .pending_utds_for_session(account_id, room_id.as_str(), &late_id)
        .await
        .unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, pending.id);
    assert_eq!(remaining[0].raw_event, pending.raw_event);

    let recover = || super::redecrypt_one(&room, &store, account_id, &pending, None);
    let (left, right) = tokio::join!(recover(), recover());
    assert!(matches!(
        (left, right),
        (
            super::Attempt::Decrypted(Some(_)),
            super::Attempt::Decrypted(None)
        ) | (
            super::Attempt::Decrypted(None),
            super::Attempt::Decrypted(Some(_))
        )
    ));
    let recovered = store.get_event(account_id, "$late").await.unwrap().unwrap();
    assert!(recovered.content.is_some() && recovered.sender_trust.is_some());
    assert_eq!(count().await, 3);
    assert!(super::extract_decrypted(&decrypt_packet(&room, substitute).await).is_none());

    let packet = encrypted_event(room_id, "$failure", &mut outbound, &sender_key);
    let candidate = decrypt_packet(&room, packet.clone()).await;
    assert_eq!(count().await, 4);

    // A failed second sibling write rolls back content, the first sibling,
    // summary and search work. The SDK's earlier claim remains retryable.
    let meta = crate::meta::crypto_meta(candidate.encryption_info().unwrap());
    let mut broken = meta.as_event_crypto(account_id, "$failure");
    broken.sender_trust = Some("invalid");
    let raw: Value = serde_json::from_str(candidate.raw().json().get()).unwrap();
    let row = axon_store::NewEvent {
        event_id: "$failure",
        room_id: room_id.as_str(),
        account_id,
        sender: "@unknown:localhost",
        origin_ts: 1,
        event_type: "m.room.message",
        content: Some(raw["content"].clone()),
        raw_event: raw,
        megolm_session_id: None,
        redacts: None,
        relates_to: None,
        decrypted_body_text: Some("encrypted fixture"),
    };
    assert!(store
        .upsert_decrypted_event(&row, None, &broken)
        .await
        .is_err());
    assert!(store
        .get_event(account_id, "$failure")
        .await
        .unwrap()
        .is_none());
    let queued: bool = query_scalar(
        "SELECT EXISTS(SELECT 1 FROM search_outbox WHERE account_id=$1 AND event_id='$failure')",
    )
    .bind(account_id)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert!(!queued);
    let retry = decrypt_packet(&room, packet).await;
    assert!(
        persist_backfilled_event(&ctx, &room, &retry, None)
            .await
            .unwrap()
            .created
    );
    assert_eq!(count().await, 4);

    // A successful redelivery must authenticate the pending envelope again.
    // A substituted payload with the same ID may not repair it.
    let pending = axon_store::NewEvent {
        event_id: "$card",
        room_id: room_id.as_str(),
        account_id,
        sender: "@unknown:localhost",
        origin_ts: 1,
        event_type: "m.room.encrypted",
        content: None,
        raw_event: linked.clone(),
        megolm_session_id: super::megolm_session_id(&linked),
        redacts: None,
        relates_to: None,
        decrypted_body_text: None,
    };
    // The linked read won the opposite race. A conflicting pending write
    // cannot take its place between reservation and timeline delivery.
    let wrong_card = encrypted_event(room_id, "$card", &mut outbound, &sender_key);
    let wrong_card = decrypt_packet(&room, wrong_card).await;
    assert!(
        !persist_backfilled_event(&ctx, &room, &wrong_card, None)
            .await
            .unwrap()
            .created
    );
    assert!(store
        .get_event(account_id, "$card")
        .await
        .unwrap()
        .is_none());

    let order = replace_pending_during_sweep(&client, &ctx, pending).await;
    let substitute = encrypted_event(room_id, "$alias", &mut outbound, &sender_key);
    let substitute = decrypt_packet(&room, substitute).await;
    assert!(super::extract_decrypted(&substitute).is_none());
    assert!(
        !persist_backfilled_event(&ctx, &room, &substitute, None)
            .await
            .unwrap()
            .created
    );
    assert!(frames.try_recv().is_err());
    assert!(store
        .get_event(account_id, "$alias")
        .await
        .unwrap()
        .unwrap()
        .content
        .is_none());

    linked["unsigned"] = json!({"age":101});
    let redelivery = decrypt_packet(&room, linked).await;
    assert!(
        !persist_backfilled_event(&ctx, &room, &redelivery, None)
            .await
            .unwrap()
            .created
    );
    let LiveFrame::EventDecrypted(update) = frames.try_recv().unwrap() else {
        panic!("missing recovery frame")
    };
    assert_eq!(update.event_id, "$card");
    assert_eq!(update.arrival_order, order);
    let recovered = store.get_event(account_id, "$card").await.unwrap().unwrap();
    assert!(recovered.content.is_some() && recovered.sender_trust.is_some());
    assert_eq!(count().await, 4);

    crate::backfill::assert_replay_backoff(&ctx, &room).await;
    assert!(store
        .get_event(account_id, "$history")
        .await
        .unwrap()
        .unwrap()
        .content
        .is_some());
    assert_eq!(count().await, 5);

    // A stale card would persist in the client cache. Both an encrypted
    // original and an independently decrypted edit must surface a retry.
    let edit = json!({
        "room_id": room_id, "type": "m.room.message", "content": {
            "m.relates_to": {"rel_type": "m.replace", "event_id": "$original"},
            "m.new_content": {"msgtype": "m.text", "body": "updated"},
            "msgtype": "m.text", "body": "* updated"
        }
    });
    let mut replacement = live.clone();
    replacement["event_id"] = json!("$replacement");
    replacement["content"]["ciphertext"] = json!(outbound.encrypt(edit.to_string()).to_base64());
    let mut edited = json!({
        "event_id": "$original", "type": "m.room.message", "origin_server_ts": 1,
        "sender": live["sender"], "content": {"msgtype": "m.text", "body": "original"},
        "unsigned": {"m.relations": {"m.replace": replacement}}
    });
    let (original, bundled) =
        crate::megolm_replay::with_stalled_ledger(&store, account_id, async {
            tokio::join!(
                card(event_id!("$live"), live.clone()),
                card(event_id!("$original"), edited.clone())
            )
        })
        .await;
    assert_eq!(original, Err(LinkedEventError::ReplayUnavailable));
    assert_eq!(bundled, Err(LinkedEventError::ReplayUnavailable));
    assert_eq!(count().await, 5);
    assert!(card(event_id!("$live"), live.clone())
        .await
        .unwrap()
        .content
        .is_some());
    let retried = card(event_id!("$original"), edited.clone()).await.unwrap();
    assert!(retried.edited);
    assert_eq!(retried.body.as_deref(), Some("updated"));
    assert_eq!(count().await, 6);

    // The SDK itself must still withhold even previously authorized messages.
    store.pool().close().await;
    assert_eq!(
        card(event_id!("$live"), live.clone()).await,
        Err(LinkedEventError::ReplayUnavailable)
    );
    // The bundled edit is irrelevant once the original is redacted.
    edited["unsigned"]["redacted_because"] = json!({"event_id":"$redaction"});
    assert!(card(event_id!("$original"), edited).await.unwrap().redacted);
    let denied = room
        .decrypt_event(&serde_json::from_value(live).unwrap(), None)
        .await
        .unwrap();
    assert_eq!(
        super::utd_reason(&denied).unwrap().kind,
        axon_core::UtdReasonKind::Other
    );
    Store::connect(&std::env::var("DATABASE_URL").unwrap(), 1)
        .await
        .unwrap()
        .delete_account_row(account_id)
        .await
        .unwrap();
}

/// Simulate a purge and re-insertion after the startup sweep loads its batch.
/// Even an equivalent ciphertext has a new row identity.
async fn replace_pending_during_sweep(
    client: &crate::client::AccountClient,
    ctx: &crate::engine::PersistContext,
    mut pending: axon_store::NewEvent<'_>,
) -> i64 {
    let store = &ctx.store;
    let account_id = ctx.account_id;
    let original = store.upsert_event(&pending).await.unwrap();
    let startup_rows = || store.pending_utds_for_startup_attempt(account_id, false, true);
    let old = startup_rows()
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.id == original)
        .unwrap();
    sqlx_core::query::query("DELETE FROM events WHERE account_id=$1 AND id=$2")
        .bind(account_id)
        .bind(original)
        .execute(store.pool())
        .await
        .unwrap();
    pending.raw_event["unsigned"] = json!({"age":5});
    let replacement = store.upsert_event(&pending).await.unwrap();
    assert_ne!(replacement, original);

    let sweep = super::RedecryptContext {
        store,
        account_id,
        index: None,
        live_tx: &ctx.live_tx,
    };
    let result = super::redecrypt_rows(client, &sweep, vec![old.clone()], None, None).await;
    assert_eq!(result.attempted, 1);
    assert_eq!(result.decrypted, 0);
    assert!(result.attempted_row_ids.is_empty());

    // Reason and marker writes can also race a purge after decryption.
    let reason = axon_core::UtdReason::new(axon_core::UtdReasonKind::Other);
    assert!(super::record_utd_reasons(store, account_id, &[(&old, reason)]).await);
    assert_eq!(
        store
            .mark_utd_startup_redecrypt_attempted(account_id, &[original])
            .await
            .unwrap(),
        0
    );
    assert!(startup_rows()
        .await
        .unwrap()
        .iter()
        .any(|row| row.id == replacement));
    assert!(store
        .get_event(account_id, pending.event_id)
        .await
        .unwrap()
        .unwrap()
        .utd_reason
        .is_none());
    replacement
}
