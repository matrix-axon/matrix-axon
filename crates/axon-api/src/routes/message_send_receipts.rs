//! Durable admission for text, sticker and poll sends with client transaction IDs.

use std::{future::Future, sync::Arc};

use axon_store::{MessageSendKey, MessageSendReceipt, MessageSendReservation, Store};
use axum::extract::State;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::dto::{ReceiptedMessageRequest, SendResultDto};
use crate::extract::{Json, Path};
use crate::response::{ApiError, ApiResponse};
use crate::sender::MessageSender;
use crate::uploads::StagedUploadService;

type SendResponse = Result<ApiResponse<SendResultDto>, ApiError>;

/// Commit the receipt before handing a tracked send to the SDK. Once reserved,
/// work runs independently of the HTTP request. An unconfirmed reservation is
/// never dispatched twice, even after a server restart or a device change.
pub(super) async fn send<F, Work>(
    store: Store,
    account_id: Uuid,
    room_id: String,
    txn_id: Option<Uuid>,
    content: serde_json::Value,
    work: F,
) -> SendResponse
where
    F: FnOnce(Option<String>, String) -> Work + Send + 'static,
    Work: Future<Output = SendResponse> + Send + 'static,
{
    let Some(txn_id) = txn_id else {
        return work(None, room_id).await;
    };
    let receipt_id = Uuid::new_v4();
    tokio::spawn(async move {
        let key = MessageSendKey {
            account_id,
            room_id: &room_id,
            txn_id,
        };
        let fingerprint = Sha256::digest(content.to_string().as_bytes());
        match store.reserve_message_send(&key, receipt_id, &fingerprint).await? {
            MessageSendReservation::Reserved => {}
            MessageSendReservation::AccountMissing => {
                return Err(ApiError::not_found(format!("no such account: {account_id}")));
            }
            MessageSendReservation::AlreadyReserved => {
                let receipt = read_reserved_receipt(&store, &key).await?;
                if receipt.fingerprint.as_slice() != fingerprint.as_slice() {
                    return Err(ApiError::conflict("txn_id was already used for a different send"));
                }
                tracing::debug!(%account_id, %room_id, %txn_id, confirmed = receipt.event_id.is_some(), "replaying message send receipt");
                return confirmed(receipt.event_id);
            }
        }

        let matrix_txn = format!("{}{receipt_id}", axon_core::MESSAGE_SEND_TXN_PREFIX);
        let result = work(Some(matrix_txn), room_id.clone()).await;
        match result {
            Ok(response) => {
                let event_id = &response.data.event_id;
                if let Err(error) = store
                    .confirm_message_send(account_id, &room_id, receipt_id, event_id)
                    .await
                {
                    tracing::warn!(%account_id, %room_id, %txn_id, %receipt_id, %event_id,
                        reason = error.diagnostic_reason(), "message sent but receipt confirmation failed");
                }
                Ok(response)
            }
            Err(error) => {
                let (status, code) = error.diagnostics();
                // These are explicit validation, authorization, missing-target,
                // or trust refusals. A transport/upstream failure is ambiguous.
                let rejected = error.send_rejected()
                    || matches!(status, 400 | 403 | 404 | 413)
                    // The sender and preview slots return 503 before any event request.
                    || (status == 503 && code == "service_unavailable")
                    || matches!(
                        code,
                        "cross_signing_not_set_up"
                            | "own_device_not_cross_signed"
                            | "verified_user_changed_identity"
                    );
                if rejected {
                    match store.release_message_send(receipt_id).await {
                        Ok(true) => return Err(error),
                        Ok(false) => {} // Confirmation by sync wins.
                        Err(release_error) => {
                            tracing::warn!(%account_id, %room_id, %txn_id, %receipt_id, status, code,
                                reason = release_error.diagnostic_reason(), "could not release rejected send receipt");
                            return Err(error);
                        }
                    }
                }
                tracing::warn!(%account_id, %room_id, %txn_id, %receipt_id, status, code,
                    "message send outcome unconfirmed");
                let key = MessageSendKey { account_id, room_id: &room_id, txn_id };
                confirmed(read_reserved_receipt(&store, &key).await?.event_id)
            }
        }
    })
    .await
    .map_err(|error| {
        tracing::warn!(%account_id, %receipt_id, cancelled = error.is_cancelled(), "message send task ended");
        ApiError::send_outcome_unconfirmed()
    })?
}

// Once a reservation exists, a failed read leaves its outcome unknown.
async fn read_reserved_receipt(
    store: &Store,
    key: &MessageSendKey<'_>,
) -> Result<MessageSendReceipt, ApiError> {
    store
        .message_send_receipt(key)
        .await
        .map_err(|error| {
            tracing::warn!(
                account_id = %key.account_id, room_id = %key.room_id, txn_id = %key.txn_id,
                reason = error.diagnostic_reason(), "could not read reserved message send receipt"
            );
            ApiError::send_outcome_unconfirmed()
        })?
        .ok_or_else(ApiError::send_outcome_unconfirmed)
}

fn confirmed(event_id: Option<String>) -> SendResponse {
    event_id
        .map(|id| ApiResponse::new(SendResultDto::new(id)))
        .ok_or_else(ApiError::send_outcome_unconfirmed)
}

/// Get a message send receipt
///
/// Returns the confirmed event ID for a text, sticker or poll transaction.
/// A missing receipt can be submitted with the original transaction ID.
/// An unconfirmed receipt stays reserved while sync looks for the event.
#[utoipa::path(
    get,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/send-status/{txn_id}",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
        ("txn_id" = Uuid, Path, description = "Client transaction UUID")
    ),
    responses(
        (status = 200, description = "The confirmed send", body = ApiResponse<SendResultDto>),
        (status = 404, description = "message_send_not_found: no receipt for this transaction", body = crate::response::ErrorResponse),
        (status = 409, description = "send_outcome_unconfirmed: still processing or unable to confirm delivery", body = crate::response::ErrorResponse),
    ),
    tag = "messages",
)]
pub async fn get_message_send_receipt(
    State(store): State<Store>,
    Path((account_id, room_id, txn_id)): Path<(Uuid, String, Uuid)>,
) -> SendResponse {
    let key = MessageSendKey {
        account_id,
        room_id: &room_id,
        txn_id,
    };
    let receipt = store
        .message_send_receipt(&key)
        .await?
        .ok_or_else(ApiError::message_send_not_found)?;
    confirmed(receipt.event_id)
}

/// Submit a message with a receipt
///
/// Reserves the transaction from the path before dispatching text or a sticker.
/// Clients requiring safe recovery use this route so an older server cannot
/// accept the send while ignoring its transaction ID.
#[utoipa::path(
    post,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/send-status/{txn_id}",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
        ("txn_id" = Uuid, Path, description = "Client transaction UUID")
    ),
    request_body = ReceiptedMessageRequest,
    responses(
        (status = 200, description = "Message sent or confirmed replay", body = ApiResponse<SendResultDto>),
        (status = 400, description = "Invalid send", body = crate::response::ErrorResponse),
        (status = 403, description = "Send not permitted", body = crate::response::ErrorResponse),
        (status = 404, description = "Account, room or upload not found", body = crate::response::ErrorResponse),
        (status = 409, description = "Trust refusal, different request for this transaction, or unconfirmed outcome", body = crate::response::SendConflictResponse),
        (status = 413, description = "Message or preview is too large", body = crate::response::ErrorResponse),
        (status = 429, description = "Homeserver rate limit refused the send. Retry-After gives the wait when supplied.", body = crate::response::ErrorResponse,
            headers(("Retry-After" = u32, description = "Seconds to wait before retrying, when supplied"))),
        (status = 502, description = "Send preparation failed upstream or Matrix refused the event. The same transaction may be retried.", body = crate::response::ErrorResponse),
        (status = 503, description = "Account or preview send slot unavailable before dispatch. The same transaction may be retried.", body = crate::response::ErrorResponse),
        (status = 504, description = "Send preparation timed out before dispatch. The same transaction may be retried.", body = crate::response::ErrorResponse),
    ),
    tag = "messages",
)]
pub async fn post_receipted_message(
    sender: State<Arc<dyn MessageSender>>,
    uploads: State<Arc<dyn StagedUploadService>>,
    store: State<Store>,
    Path((account_id, room_id, txn_id)): Path<(Uuid, String, Uuid)>,
    Json(request): Json<ReceiptedMessageRequest>,
) -> SendResponse {
    let path = Path((account_id, room_id));
    match request {
        ReceiptedMessageRequest::Text(mut message) => {
            message.txn_id = Some(txn_id);
            super::messages::send_message(sender, uploads, store, path, Json(message)).await
        }
        ReceiptedMessageRequest::Sticker(mut message) => {
            message.txn_id = Some(txn_id);
            super::messages::send_sticker(sender, store, path, Json(message)).await
        }
    }
}

/// Find a sent media event
///
/// Returns an event confirmed by sync for the synchronous media send's transaction.
/// A missing event does not establish that the send failed or can safely be repeated.
#[utoipa::path(
    get,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/send-media/status/{txn_id}",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
        ("txn_id" = String, Path, description = "Original case-sensitive send-media transaction ID")
    ),
    responses(
        (status = 200, description = "The synced media event", body = ApiResponse<SendResultDto>),
        (status = 400, description = "Invalid media transaction ID", body = crate::response::ErrorResponse),
        (status = 409, description = "send_outcome_unconfirmed: sync has not confirmed the media event", body = crate::response::ErrorResponse),
    ),
    tag = "messages",
)]
pub async fn get_media_send_event(
    State(store): State<Store>,
    Path((account_id, room_id, txn_id)): Path<(Uuid, String, String)>,
) -> SendResponse {
    super::media_send::validate_txn_id(&txn_id)?;
    let matrix_txn = axon_core::media::media_transaction_id(&room_id, &txn_id);
    confirmed(
        store
            .synced_media_send_event(account_id, &room_id, &matrix_txn)
            .await?,
    )
}
