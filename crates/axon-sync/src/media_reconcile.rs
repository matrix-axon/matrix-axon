//! Reconciling asynchronous media sends from sync (ADR 0143 section 2, issue
//! 1464).
//!
//! An attempt whose room-event request may have reached the homeserver
//! without an answer settles `outcome_unknown` and is never sent again. The
//! homeserver can still tell us it arrived: when the device that sent an
//! event receives it back, `unsigned.transaction_id` carries the transaction
//! ID the event was sent with, `axon-media-async-<send_id>-<attempt>`.
//!
//! The ingest paths call [`reconcile`] for each event from the account's own
//! user that carries such an ID, after trying to store the event, and
//! whether or not it was stored. The SDK saves its sync position only after
//! the handler returns, so what this records is durable first. It settles an
//! open send (`outcome_unknown`, or `failed` after its dispatch marker) as
//! `sent`, or notes the event on an attempt still `sending`, whose
//! settlement then reads it. If this fails, the stored row is the evidence:
//! settling looks for it, and the API's maintenance pass sweeps it up. So a
//! failure here is logged and never stops sync.
//!
//! A room purged after the account left it stores none of its events
//! (`sync.purge_on_leave`), but [`reconcile_unstored`] still records its own
//! sends' echoes.
//!
//! A decrypted event keeps its envelope's `unsigned` (matrix-sdk-crypto copies
//! it into the plaintext event), and a UTD's stored row is the envelope
//! itself, so encrypted rooms reconcile the same way.

use axon_core::media_attempt::{parse_matrix_transaction_id, MATRIX_TRANSACTION_PREFIX};
use axon_core::LiveFrame;
use axon_store::{MediaSendEvidence, MediaSendReconciliation, MediaSendState};
use uuid::Uuid;

use crate::engine::PersistContext;

/// The attempt an event may prove, read before the event is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ObservedSend {
    pub(crate) send_id: Uuid,
    pub(crate) attempt: i32,
}

/// The send and attempt an event names, if it is from `own_user_id` and its
/// `unsigned.transaction_id` is one an asynchronous media send uses.
pub(crate) fn observed_send(
    raw: &serde_json::Value,
    sender: &str,
    own_user_id: &str,
) -> Option<ObservedSend> {
    if sender != own_user_id {
        return None;
    }
    let txn_id = raw.get("unsigned")?.get("transaction_id")?.as_str()?;
    let (send_id, attempt) = parse_matrix_transaction_id(txn_id)?;
    Some(ObservedSend { send_id, attempt })
}

/// Read the receipt ID of an own text or sticker send confirmed by sync.
pub(crate) fn message_receipt(
    raw: &serde_json::Value,
    sender: &str,
    own_user_id: &str,
) -> Option<Uuid> {
    if sender != own_user_id {
        return None;
    }
    let txn = raw.get("unsigned")?.get("transaction_id")?.as_str()?;
    Uuid::parse_str(txn.strip_prefix(axon_core::MESSAGE_SEND_TXN_PREFIX)?).ok()
}

pub(crate) async fn confirm_message_receipt(
    ctx: &PersistContext,
    room_id: &str,
    event_id: &str,
    receipt_id: Uuid,
) {
    let account_id = ctx.account_id;
    if let Err(error) = ctx
        .store
        .confirm_message_send(account_id, room_id, receipt_id, event_id)
        .await
    {
        tracing::warn!(%account_id, room_id, event_id, %receipt_id, reason = error.diagnostic_reason(), "could not reconcile message send receipt");
    }
}

/// Record an event of the account's own sends that ingest does not store:
/// one in a room purged after the account left it. `raw_json` is the event
/// as the homeserver sent it.
pub(crate) async fn reconcile_unstored(ctx: &PersistContext, room_id: &str, raw_json: &str) {
    if !raw_json.contains(MATRIX_TRANSACTION_PREFIX)
        && !raw_json.contains(axon_core::MESSAGE_SEND_TXN_PREFIX)
    {
        return;
    }
    let Ok(raw) = serde_json::from_str::<serde_json::Value>(raw_json) else {
        return;
    };
    let field = |name: &str| raw.get(name).and_then(serde_json::Value::as_str);
    let (Some(sender), Some(event_id)) = (field("sender"), field("event_id")) else {
        return;
    };
    if let Some(observed) = observed_send(&raw, sender, &ctx.local_user_id) {
        reconcile(ctx, room_id, event_id, observed).await;
    }
    if let Some(receipt) = message_receipt(&raw, sender, &ctx.local_user_id) {
        confirm_message_receipt(ctx, room_id, event_id, receipt).await;
    }
}

/// Record that sync brought back `event_id`, the event of `observed`, in
/// `room_id`. Publishes `media_send.updated` if the send became `sent`.
pub(crate) async fn reconcile(
    ctx: &PersistContext,
    room_id: &str,
    event_id: &str,
    observed: ObservedSend,
) {
    let ObservedSend { send_id, attempt } = observed;
    let account_id = ctx.account_id;
    let evidence = MediaSendEvidence {
        account_id,
        room_id,
        sender: &ctx.local_user_id,
        send_id,
        attempt,
        event_id,
    };
    match ctx.store.reconcile_media_send(&evidence).await {
        Ok(MediaSendReconciliation::Reconciled(record)) => {
            tracing::info!(%account_id, room_id, event_id, %send_id, attempt, revision = record.revision, "async media send: reconciled from sync");
            if let Some(status) = record.status() {
                // No subscriber is not an error: clients read the status back.
                let _ = ctx.live_tx.send(LiveFrame::MediaSendUpdated(status));
            }
        }
        Ok(MediaSendReconciliation::Observed(_)) => {
            tracing::debug!(%account_id, room_id, event_id, %send_id, attempt, "async media send: event seen while its attempt is sending; its settlement will be sent");
        }
        Ok(MediaSendReconciliation::Unchanged(Some(record))) => match record.state {
            // Only a failed send admits a retry, so an earlier attempt's
            // event means that failure did reach the room and the retry
            // sends (or sent) the media a second time.
            state if record.attempt > attempt => {
                tracing::warn!(%account_id, room_id, event_id, %send_id, attempt, current_attempt = record.attempt, state = state.as_str(), recorded = record.event_id.as_deref(), "async media send: event seen for an attempt that was retried; the room may show the media twice");
            }
            MediaSendState::Failed if record.attempt == attempt => {
                // An open rejection would have been reconciled: this one was
                // closed, or recorded before the dispatch marker.
                tracing::warn!(%account_id, room_id, event_id, %send_id, attempt, error_code = record.error_code.as_deref(), reconciliation_open = record.reconciliation_open, "async media send: event seen for a failed attempt that cannot be reconciled");
            }
            MediaSendState::Sent if record.event_id.as_deref() != Some(event_id) => {
                tracing::warn!(%account_id, room_id, event_id, %send_id, attempt, recorded = record.event_id.as_deref(), "async media send: event seen for a send recorded with another event");
            }
            state => {
                tracing::debug!(%account_id, room_id, event_id, %send_id, attempt, state = state.as_str(), current_attempt = record.attempt, reconciliation_open = record.reconciliation_open, "async media send: event seen; nothing to reconcile");
            }
        },
        Ok(MediaSendReconciliation::Unchanged(None)) => {
            tracing::debug!(%account_id, room_id, event_id, %send_id, attempt, "async media send: event seen for a send this account does not have in the room");
        }
        Err(error) => {
            tracing::warn!(%account_id, room_id, event_id, %send_id, attempt, reason = error.diagnostic_reason(), "async media send: could not record the event of a send; settling and the maintenance sweep find it if it was stored");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ME: &str = "@me:localhost";
    const SEND: &str = "6f0c5d8e-3b8a-4f3e-9a51-0d7c1b2e4f60";

    fn event(txn_id: serde_json::Value) -> serde_json::Value {
        json!({
            "type": "m.room.message",
            "sender": ME,
            "event_id": "$e",
            "content": { "msgtype": "m.file", "body": "f" },
            "unsigned": { "transaction_id": txn_id, "age": 5 },
        })
    }

    #[test]
    fn message_receipt_requires_an_own_event_and_the_message_prefix() {
        let txn = format!("{}{SEND}", axon_core::MESSAGE_SEND_TXN_PREFIX);
        let raw = event(json!(txn));
        assert_eq!(
            message_receipt(&raw, ME, ME),
            Some(Uuid::parse_str(SEND).unwrap())
        );
        assert_eq!(message_receipt(&raw, "@another:localhost", ME), None);
        assert_eq!(
            message_receipt(&event(json!(format!("axon-media-async-{SEND}-1"))), ME, ME),
            None
        );
        assert_eq!(message_receipt(&event(json!(null)), ME, ME), None);
        assert_eq!(message_receipt(&json!({}), ME, ME), None);
    }

    #[test]
    fn an_own_event_with_our_transaction_id_names_its_attempt() {
        let raw = event(json!(format!("axon-media-async-{SEND}-3")));
        assert_eq!(
            observed_send(&raw, ME, ME),
            Some(ObservedSend {
                send_id: Uuid::parse_str(SEND).unwrap(),
                attempt: 3,
            })
        );
    }

    #[test]
    fn an_encrypted_envelope_carries_it_the_same_way() {
        let raw = json!({
            "type": "m.room.encrypted",
            "sender": ME,
            "event_id": "$e",
            "content": { "algorithm": "m.megolm.v1.aes-sha2", "ciphertext": "x", "session_id": "s" },
            "unsigned": { "transaction_id": format!("axon-media-async-{SEND}-1") },
        });
        assert!(observed_send(&raw, ME, ME).is_some());
    }

    #[test]
    fn another_sender_or_another_transaction_id_names_nothing() {
        let ours = event(json!(format!("axon-media-async-{SEND}-1")));
        assert_eq!(observed_send(&ours, "@someone:localhost", ME), None);
        for other in [
            json!("m1712345.7"),
            json!(format!("axon-media-{SEND}-1")),
            json!(7),
            serde_json::Value::Null,
        ] {
            assert_eq!(observed_send(&event(other), ME, ME), None);
        }
        let mut missing = ours.clone();
        missing["unsigned"]
            .as_object_mut()
            .unwrap()
            .remove("transaction_id");
        assert_eq!(observed_send(&missing, ME, ME), None);
        missing.as_object_mut().unwrap().remove("unsigned");
        assert_eq!(observed_send(&missing, ME, ME), None);
    }
}

/// The live handler, end to end: a sliding-sync response through
/// [`persist_timeline_event`](crate::engine::persist_timeline_event), as the
/// engine registers it, against Postgres.
#[cfg(test)]
mod sync_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use axon_core::media_attempt::matrix_transaction_id;
    use axon_core::LiveFrame;
    use axon_store::{
        MediaSendAcceptance, MediaSendAdmission, MediaSendAdmissionRequest, MediaSendIdentity,
        MediaSendMarker, MediaSendSettlement, MediaSendState, MediaUploadKind, NewMediaUpload,
        Store,
    };
    use axum::{extract::Request, response::IntoResponse, Json, Router};
    use matrix_sdk::authentication::matrix::MatrixSession;
    use matrix_sdk::ruma::OwnedRoomId;
    use matrix_sdk::store::RoomLoadSettings;
    use matrix_sdk::{Client, SessionMeta, SessionTokens};
    use serde_json::json;
    use tokio::sync::broadcast;
    use uuid::Uuid;

    use crate::engine::{persist_backfilled_event, persist_timeline_event, PersistContext};

    const DEVICE: &str = "RECONCILE";

    /// Admit a send and take it to its dispatch marker, as a worker does
    /// just before the room-event request.
    async fn dispatched(store: &Store, account_id: Uuid, user: &str, room_id: &str) -> (Uuid, i32) {
        let upload_id = Uuid::new_v4();
        store
            .insert_media_upload(&NewMediaUpload {
                upload_id,
                account_id,
                kind: MediaUploadKind::File,
                filename: "report.pdf",
                content_type: Some("application/pdf"),
                size_bytes: 3,
                path: "/staging/report",
                expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            })
            .await
            .unwrap();
        let identity = MediaSendIdentity {
            matrix_user_id: user.to_owned(),
            homeserver_url: "http://localhost".to_owned(),
            device_id: DEVICE.to_owned(),
        };
        let txn_id = format!("t-{}", Uuid::new_v4().simple());
        let MediaSendAdmission::Reserved {
            send_id, attempt, ..
        } = store
            .begin_media_send_admission(&MediaSendAdmissionRequest {
                account_id,
                room_id,
                txn_id: &txn_id,
                identity: &identity,
                fingerprint: &[7; 32],
                retry_of: None,
                upload_ids: &[upload_id],
            })
            .await
            .unwrap()
        else {
            panic!("reserved");
        };
        store
            .accept_media_send(&MediaSendAcceptance {
                send_id,
                attempt,
                identity: &identity,
                request: &json!({ "upload_id": upload_id }),
                thumbnail: None,
                queue_window: Duration::from_secs(900),
            })
            .await
            .unwrap()
            .unwrap();
        store
            .start_media_send(send_id, attempt)
            .await
            .unwrap()
            .unwrap();
        store
            .media_send_uploaded(send_id, attempt)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            store
                .mark_media_send_dispatched(send_id, attempt)
                .await
                .unwrap(),
            MediaSendMarker::Written
        );
        (send_id, attempt)
    }

    async fn settle_unknown(store: &Store, send_id: Uuid, attempt: i32) -> MediaSendState {
        store
            .settle_media_send(
                send_id,
                attempt,
                MediaSendSettlement::OutcomeUnknown,
                Duration::ZERO,
            )
            .await
            .unwrap()
            .unwrap()
            .record
            .state
    }

    /// An own event carrying the transaction ID of an unknown send, or of
    /// one rejected after its dispatch marker, settles it `sent` and
    /// publishes `media_send.updated`, plaintext or still encrypted, live or
    /// paged by backfill. Another sender's event does not. An attempt still
    /// in flight settles `sent` when its worker reports an unknown outcome,
    /// and so does one whose event ingest saw but did not store.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn sync_reconciles_unknown_sends_from_own_events() {
        let store = Store::connect(&std::env::var("DATABASE_URL").unwrap(), 5)
            .await
            .unwrap();
        let user = format!("@reconcile-{}:localhost", Uuid::new_v4());
        let account = store
            .upsert_account(&user, "http://localhost")
            .await
            .unwrap();
        let account_id = account.account_id;
        // Signed in on the device its sends are accepted under.
        store
            .set_account_matrix_session(account_id, DEVICE, "token", "test-key")
            .await
            .unwrap();
        let room_id: OwnedRoomId = format!("!reconcile-{}:localhost", Uuid::new_v4())
            .parse()
            .unwrap();
        let room = room_id.as_str();

        let (plain, plain_attempt) = dispatched(&store, account_id, &user, room).await;
        assert_eq!(
            settle_unknown(&store, plain, plain_attempt).await,
            MediaSendState::OutcomeUnknown
        );
        let (sealed, sealed_attempt) = dispatched(&store, account_id, &user, room).await;
        settle_unknown(&store, sealed, sealed_attempt).await;
        let (foreign, foreign_attempt) = dispatched(&store, account_id, &user, room).await;
        settle_unknown(&store, foreign, foreign_attempt).await;
        let (in_flight, in_flight_attempt) = dispatched(&store, account_id, &user, room).await;
        let (paged, paged_attempt) = dispatched(&store, account_id, &user, room).await;
        settle_unknown(&store, paged, paged_attempt).await;
        let (rejected, rejected_attempt) = dispatched(&store, account_id, &user, room).await;
        let settled = store
            .settle_media_send(
                rejected,
                rejected_attempt,
                MediaSendSettlement::Failed {
                    error_code: "rate_limited",
                    retry_allowed: true,
                },
                Duration::ZERO,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.record.state, MediaSendState::Failed);
        let (unstored, unstored_attempt) = dispatched(&store, account_id, &user, room).await;
        let (unwritten, unwritten_attempt) = dispatched(&store, account_id, &user, room).await;

        let message_key = axon_store::MessageSendKey {
            account_id,
            room_id: room,
            txn_id: Uuid::new_v4(),
        };
        let message_receipt = Uuid::new_v4();
        assert_eq!(
            store
                .reserve_message_send(&message_key, message_receipt, &[0; 32])
                .await
                .unwrap(),
            axon_store::MessageSendReservation::Reserved,
        );

        let now = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap();
        let message = |id: &str, sender: &str, send_id: Uuid, attempt: i32| {
            json!({
                "type": "m.room.message", "sender": sender, "event_id": id,
                "origin_server_ts": now, "content": {
                    "msgtype": "m.file", "body": "report.pdf", "url": "mxc://localhost/report",
                },
                "unsigned": { "transaction_id": matrix_transaction_id(send_id, attempt) },
            })
        };
        let join = json!({
            "type": "m.room.member", "state_key": user, "sender": user,
            "event_id": "$join", "origin_server_ts": now - 10_000,
            "content": { "membership": "join" },
        });
        // A megolm envelope this device has no key for: dispatched as a UTD.
        let encrypted = json!({
            "type": "m.room.encrypted", "sender": user, "event_id": "$sealed",
            "origin_server_ts": now,
            "content": {
                "algorithm": "m.megolm.v1.aes-sha2",
                "ciphertext": "AwgAEhAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                "sender_key": "fixturesenderkeyfixturesenderkeyfixturesen",
                "device_id": DEVICE,
                "session_id": "fixturesessionfixturesessionfixturesessio",
            },
            "unsigned": { "transaction_id": matrix_transaction_id(sealed, sealed_attempt) },
        });
        let mut receipt_event = message("$receipt", &user, plain, plain_attempt);
        receipt_event["unsigned"]["transaction_id"] = json!(format!(
            "{}{message_receipt}",
            axon_core::MESSAGE_SEND_TXN_PREFIX
        ));
        let response = json!({"pos": "1", "lists": {}, "rooms": { (room): {
            "initial": true,
            "required_state": [join],
            "timeline": [
                join,
                message("$plain", &user, plain, plain_attempt),
                receipt_event,
                encrypted,
                message("$foreign", "@someone:localhost", foreign, foreign_attempt),
                message("$in-flight", &user, in_flight, in_flight_attempt),
                message("$rejected", &user, rejected, rejected_attempt),
            ],
        }}});
        let app = Router::new().fallback(move |request: Request| {
            let response = response.clone();
            async move {
                if request.method() == axum::http::Method::POST
                    && request.uri().path().ends_with("/sync")
                {
                    Json(response).into_response()
                } else {
                    (
                        axum::http::StatusCode::NOT_FOUND,
                        Json(json!({"errcode": "M_NOT_FOUND", "error": "fixture"})),
                    )
                        .into_response()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::builder()
            .homeserver_url(format!("http://{address}"))
            .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
            .request_config(matrix_sdk::config::RequestConfig::new().disable_retry())
            .build()
            .await
            .unwrap();
        client
            .matrix_auth()
            .restore_session(
                MatrixSession {
                    meta: SessionMeta {
                        user_id: user.parse().unwrap(),
                        device_id: DEVICE.into(),
                    },
                    tokens: SessionTokens {
                        access_token: "fixture-token".to_owned(),
                        refresh_token: None,
                    },
                },
                RoomLoadSettings::default(),
            )
            .await
            .unwrap();
        let (live_tx, mut live_rx) = broadcast::channel(64);
        let (state_redaction_tx, _) = tokio::sync::mpsc::channel(32);
        let ctx = PersistContext {
            ingestion: crate::client::IngestionClient::sdk_only(&client, account_id),
            store: store.clone(),
            account_id,
            live_tx: live_tx.clone(),
            index: None,
            local_user_id: Arc::from(user.as_str()),
            purge_on_leave: false,
            state_redaction_tx,
            room_details: crate::room_details::RoomDetailsChanges::new(account_id, live_tx),
            gaps: None,
        };
        client.add_event_handler_context(ctx.clone());
        client.add_event_handler(persist_timeline_event);
        let sync = client
            .sliding_sync("reconcile-test")
            .unwrap()
            .build()
            .await
            .unwrap();
        sync.add_room_subscriptions(&[&room_id], None, false);
        tokio::time::timeout(Duration::from_secs(10), sync.sync_once())
            .await
            .unwrap()
            .unwrap();

        let get = |send_id| {
            let store = store.clone();
            async move {
                store
                    .get_media_send(account_id, room, send_id)
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let receipt = store
            .message_send_receipt(&message_key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt.event_id.as_deref(), Some("$receipt"));

        let sealed_row = store.get_event(account_id, "$sealed").await.unwrap();
        assert!(sealed_row.is_some(), "the UTD was stored");
        for (send_id, event_id) in [
            (plain, "$plain"),
            (sealed, "$sealed"),
            (rejected, "$rejected"),
        ] {
            let record = get(send_id).await;
            assert_eq!(record.state, MediaSendState::Sent, "{event_id}");
            assert_eq!(record.event_id.as_deref(), Some(event_id));
            assert!(!record.reconciliation_open);
            assert!(!record.retry_allowed);
        }
        let record = get(foreign).await;
        assert_eq!(
            (record.state, record.reconciliation_open),
            (MediaSendState::OutcomeUnknown, true),
            "another sender's event proves nothing"
        );
        assert_eq!(get(in_flight).await.state, MediaSendState::Sending);

        let mut published = Vec::new();
        while let Ok(frame) = live_rx.try_recv() {
            if let LiveFrame::MediaSendUpdated(status) = frame {
                published.push((status.send_id, status.state.as_str(), status.event_id));
            }
        }
        assert_eq!(
            published,
            [
                (plain, "sent", Some("$plain".to_owned())),
                (sealed, "sent", Some("$sealed".to_owned())),
                (rejected, "sent", Some("$rejected".to_owned())),
            ]
        );

        // A page of history this device fetched, as gap fill does after a
        // limited sync skipped the event.
        let paged_event = message("$paged", &user, paged, paged_attempt);
        let tev = matrix_sdk::deserialized_responses::TimelineEvent::from_plaintext(
            matrix_sdk::ruma::serde::Raw::new(&paged_event)
                .unwrap()
                .cast_unchecked(),
        );
        let joined = client.get_room(&room_id).expect("room");
        assert!(
            persist_backfilled_event(&ctx, &joined, &tev, None)
                .await
                .unwrap()
                .created
        );
        let record = get(paged).await;
        assert_eq!(
            (record.state, record.event_id.as_deref()),
            (MediaSendState::Sent, Some("$paged"))
        );

        // The worker's answer for the attempt in flight was lost; its event
        // is stored, so it settles `sent` anyway.
        assert_eq!(
            settle_unknown(&store, in_flight, in_flight_attempt).await,
            MediaSendState::Sent
        );
        assert_eq!(get(in_flight).await.event_id.as_deref(), Some("$in-flight"));

        // An event ingest does not store, as in a room purged after the
        // account left it: the attempt still sending notes it, and settles
        // `sent` with no event row to find.
        let unstored_event = message("$unstored", &user, unstored, unstored_attempt);
        super::reconcile_unstored(&ctx, room, &unstored_event.to_string()).await;
        assert!(store
            .get_event(account_id, "$unstored")
            .await
            .unwrap()
            .is_none());
        let record = get(unstored).await;
        assert_eq!(
            (record.state, record.event_id),
            (MediaSendState::Sending, None)
        );
        assert_eq!(
            settle_unknown(&store, unstored, unstored_attempt).await,
            MediaSendState::Sent
        );
        assert_eq!(get(unstored).await.event_id.as_deref(), Some("$unstored"));

        // Review finding: a paged event whose write fails is still recorded
        // on its send before the failure goes back to the page.
        let trigger = format!("reconcile_test_{}", Uuid::new_v4().simple());
        for sql in [
            format!(
                "CREATE FUNCTION {trigger}() RETURNS trigger LANGUAGE plpgsql AS $$ \
                 BEGIN RAISE EXCEPTION 'injected failure' USING ERRCODE = '40P01'; END $$"
            ),
            format!(
                "CREATE TRIGGER {trigger} BEFORE INSERT ON events FOR EACH ROW \
                 WHEN (NEW.event_id = '$unwritten') EXECUTE FUNCTION {trigger}()"
            ),
        ] {
            sqlx_core::query::query(&sql)
                .execute(store.pool())
                .await
                .unwrap();
        }
        let unwritten_event = message("$unwritten", &user, unwritten, unwritten_attempt);
        let tev = matrix_sdk::deserialized_responses::TimelineEvent::from_plaintext(
            matrix_sdk::ruma::serde::Raw::new(&unwritten_event)
                .unwrap()
                .cast_unchecked(),
        );
        let written = persist_backfilled_event(&ctx, &joined, &tev, None).await;
        for sql in [
            format!("DROP TRIGGER {trigger} ON events"),
            format!("DROP FUNCTION {trigger}()"),
        ] {
            sqlx_core::query::query(&sql)
                .execute(store.pool())
                .await
                .unwrap();
        }
        assert!(written.is_err(), "the write was refused");
        assert!(store
            .get_event(account_id, "$unwritten")
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            settle_unknown(&store, unwritten, unwritten_attempt).await,
            MediaSendState::Sent
        );
        assert_eq!(get(unwritten).await.event_id.as_deref(), Some("$unwritten"));

        store.delete_account_row(account_id).await.unwrap();
        server.abort();
    }
}
