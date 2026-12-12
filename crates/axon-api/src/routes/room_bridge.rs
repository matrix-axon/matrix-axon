//! Explicit local bridge selection (ADR 0147). No SDK or homeserver calls.

use axon_store::Store;
use axum::{extract::State, http::StatusCode};
use ruma_identifiers_validation::{room_id, user_id, ID_MAX_BYTES};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::extract::{room_id_has_control_character, Json, Path};
use crate::response::{ApiError, ApiResponse, ErrorResponse};

#[derive(Serialize, ToSchema)]
pub struct RoomBridgeDto {
    /// The explicitly selected Matrix user ID, or null when unset.
    #[schema(required = true)]
    bridge_user_id: Option<String>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetRoomBridgeRequest {
    /// Full Matrix user ID of the expected bridge bot, up to 255 bytes.
    #[schema(max_length = 255)]
    bridge_user_id: String,
}

fn check_room(id: &str) -> Result<(), ApiError> {
    if id.len() <= 1
        || id.len() > ID_MAX_BYTES
        || room_id_has_control_character(id)
        || room_id::validate(id).is_err()
    {
        return Err(ApiError::bad_request("invalid Matrix room ID"));
    }
    Ok(())
}

/// Read the expected room bridge
///
/// Returns null in bridge_user_id when no selection exists, including for
/// unknown rooms. A saved selection remains readable if the room is hidden.
/// Re-read after changes and on reconnect. There is no live notification.
#[utoipa::path(
    get,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/bridge",
    params(
        ("account_id" = Uuid, Path, description = "Axon account ID"),
        ("room_id" = String, Path, description = "Matrix room ID"),
    ),
    responses(
        (status = 200, description = "Current selection", body = ApiResponse<RoomBridgeDto>),
        (status = 400, description = "Invalid account or room ID", body = ErrorResponse),
        (status = 500, description = "Database failure", body = ErrorResponse),
    ),
    tag = "rooms",
)]
pub async fn room_bridge(
    State(store): State<Store>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
) -> Result<ApiResponse<RoomBridgeDto>, ApiError> {
    check_room(&room_id)?;
    let bridge_user_id = store.room_bridge(account_id, &room_id).await?;
    Ok(ApiResponse::new(RoomBridgeDto { bridge_user_id }))
}

/// Select the expected room bridge
///
/// Save or replace the bot ID for one listed account and room. This only
/// records configuration. It neither verifies the bot nor enables decryption
/// of sender-mismatched messages.
#[utoipa::path(
    put,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/bridge",
    params(
        ("account_id" = Uuid, Path, description = "Axon account ID"),
        ("room_id" = String, Path, description = "Matrix room ID"),
    ),
    request_body = SetRoomBridgeRequest,
    responses(
        (status = 204, description = "Selection saved"),
        (status = 400, description = "Invalid request or identifier", body = ErrorResponse),
        (status = 404, description = "Room is not listed for this account", body = ErrorResponse),
        (status = 413, description = "Request exceeds 4 KiB", body = ErrorResponse),
        (status = 500, description = "Database failure", body = ErrorResponse),
    ),
    tag = "rooms",
)]
pub async fn set_room_bridge(
    State(store): State<Store>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
    Json(SetRoomBridgeRequest { bridge_user_id }): Json<SetRoomBridgeRequest>,
) -> Result<StatusCode, ApiError> {
    check_room(&room_id)?;
    // Ruma accepts historical IDs, including empty or whitespace localparts.
    // Require an explicit, nonblank localpart for operator-entered selections.
    if bridge_user_id.len() > ID_MAX_BYTES
        || bridge_user_id.starts_with("@:")
        || bridge_user_id
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
        || user_id::validate(&bridge_user_id).is_err()
    {
        return Err(ApiError::bad_request("invalid bridge_user_id"));
    }
    if !store
        .set_room_bridge(account_id, &room_id, &bridge_user_id)
        .await?
    {
        return Err(ApiError::not_found("room is not listed for this account"));
    }
    tracing::info!(%account_id, %room_id, %bridge_user_id, "selected room bridge");
    Ok(StatusCode::NO_CONTENT)
}

/// Clear the expected room bridge
///
/// Idempotent even when the room is hidden or has no selection.
#[utoipa::path(
    delete,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/bridge",
    params(
        ("account_id" = Uuid, Path, description = "Axon account ID"),
        ("room_id" = String, Path, description = "Matrix room ID"),
    ),
    responses(
        (status = 204, description = "No bridge selected"),
        (status = 400, description = "Invalid account or room ID", body = ErrorResponse),
        (status = 500, description = "Database failure", body = ErrorResponse),
    ),
    tag = "rooms",
)]
pub async fn clear_room_bridge(
    State(store): State<Store>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
) -> Result<StatusCode, ApiError> {
    check_room(&room_id)?;
    if store.clear_room_bridge(account_id, &room_id).await? {
        tracing::info!(%account_id, %room_id, "cleared room bridge");
    }
    Ok(StatusCode::NO_CONTENT)
}
