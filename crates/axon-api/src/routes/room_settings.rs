//! Room settings mutations: `name`, `topic`, `avatar` and `tags` (ADR 0068,
//! M19d), and `direct` (ADR 0103).
//!
//! Each handler routes through the [`RoomSettingsSender`] port (injected via
//! `AppState`), mirroring [`membership`](crate::routes::membership) — none of
//! these return an id a caller needs back, so the success envelope
//! carries an empty object. `name`/`topic`/`avatar` write `m.room.*` **state**
//! (visible to every room member); `tags` writes `m.tag` room **account
//! data** instead — private to this account, no state event, despite ADR
//! 0068 grouping all four fields under one "room settings" batch. `direct`
//! writes the account's `m.direct` map, which is account data too. Every call
//! is logged with `account_id`, `room_id`, the target field/tag where
//! applicable, elapsed time, and — on failure — the mapped error.
//!
//! `set_room_avatar` is the one handler here shaped differently: it claims a
//! staged upload from [`StagedUploadService`] the same way
//! [`messages::send_media`](crate::routes::messages::send_media) does,
//! rather than taking a value directly in its request body — Axon has no
//! route that hands a client an `mxc://` URI to reference, so avatar-set
//! reuses the existing staged-upload flow instead of inventing one.

use std::sync::Arc;
use std::time::Instant;

use axum::extract::State;
use uuid::Uuid;

use crate::dto::{
    SetRoomAvatarRequest, SetRoomNameRequest, SetRoomTagRequest, SetRoomTopicRequest,
};
use crate::extract::{Json, Path};
use crate::response::{ApiError, ApiResponse};
use crate::sender::RoomSettingsSender;
use crate::uploads::StagedUploadService;

/// Set the room name
///
/// Set this room's name. An empty `name` clears it.
#[utoipa::path(
    put,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/name",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    request_body = SetRoomNameRequest,
    responses(
        (status = 200, description = "Name set", body = ApiResponse<serde_json::Value>),
        (status = 400, description = "Malformed request", body = crate::response::ErrorResponse),
        (status = 403, description = "Operation not permitted", body = crate::response::ErrorResponse),
        (status = 404, description = "Account or room not found", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); a write may still take effect", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
    ),
    tag = "room-settings",
)]
pub async fn set_room_name(
    State(room_settings): State<Arc<dyn RoomSettingsSender>>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
    Json(req): Json<SetRoomNameRequest>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let started_at = Instant::now();
    match room_settings
        .set_name(account_id, &room_id, &req.name)
        .await
    {
        Ok(()) => {
            tracing::info!(
                account_id = %account_id,
                room_id = %room_id,
                elapsed_ms = started_at.elapsed().as_millis(),
                "room_settings: set_name succeeded"
            );
            Ok(ApiResponse::new(serde_json::json!({})))
        }
        Err(err) => {
            tracing::warn!(
                account_id = %account_id,
                room_id = %room_id,
                elapsed_ms = started_at.elapsed().as_millis(),
                error = ?err,
                "room_settings: set_name failed"
            );
            Err(err.into())
        }
    }
}

/// Set the room topic
///
/// Set this room's topic. An empty `topic` clears it.
#[utoipa::path(
    put,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/topic",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    request_body = SetRoomTopicRequest,
    responses(
        (status = 200, description = "Topic set", body = ApiResponse<serde_json::Value>),
        (status = 400, description = "Malformed request", body = crate::response::ErrorResponse),
        (status = 403, description = "Operation not permitted", body = crate::response::ErrorResponse),
        (status = 404, description = "Account or room not found", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); a write may still take effect", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
    ),
    tag = "room-settings",
)]
pub async fn set_room_topic(
    State(room_settings): State<Arc<dyn RoomSettingsSender>>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
    Json(req): Json<SetRoomTopicRequest>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let started_at = Instant::now();
    match room_settings
        .set_topic(account_id, &room_id, &req.topic)
        .await
    {
        Ok(()) => {
            tracing::info!(
                account_id = %account_id,
                room_id = %room_id,
                elapsed_ms = started_at.elapsed().as_millis(),
                "room_settings: set_topic succeeded"
            );
            Ok(ApiResponse::new(serde_json::json!({})))
        }
        Err(err) => {
            tracing::warn!(
                account_id = %account_id,
                room_id = %room_id,
                elapsed_ms = started_at.elapsed().as_millis(),
                error = ?err,
                "room_settings: set_topic failed"
            );
            Err(err.into())
        }
    }
}

/// Set the room avatar
///
/// Set this room's avatar from an already-staged upload.
#[utoipa::path(
    put,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/avatar",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    request_body = SetRoomAvatarRequest,
    responses(
        (status = 200, description = "Avatar set", body = ApiResponse<serde_json::Value>),
        (status = 400, description = "Malformed request, or the upload isn't an image", body = crate::response::ErrorResponse),
        (status = 403, description = "Operation not permitted", body = crate::response::ErrorResponse),
        (status = 404, description = "Account, room, or upload not found", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); a write may still take effect", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
    ),
    tag = "room-settings",
)]
pub async fn set_room_avatar(
    State(room_settings): State<Arc<dyn RoomSettingsSender>>,
    State(uploads): State<Arc<dyn StagedUploadService>>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
    Json(req): Json<SetRoomAvatarRequest>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let started_at = Instant::now();
    let result = crate::uploads::with_staged_upload(
        uploads.as_ref(),
        account_id,
        req.upload_id,
        "set avatar",
        |attachment| room_settings.set_avatar(account_id, &room_id, attachment),
    )
    .await;
    match result {
        Ok(()) => {
            tracing::info!(
                account_id = %account_id,
                room_id = %room_id,
                upload_id = %req.upload_id,
                elapsed_ms = started_at.elapsed().as_millis(),
                "room_settings: set_avatar succeeded"
            );
            Ok(ApiResponse::new(serde_json::json!({})))
        }
        Err(err) => {
            tracing::warn!(
                account_id = %account_id,
                room_id = %room_id,
                upload_id = %req.upload_id,
                elapsed_ms = started_at.elapsed().as_millis(),
                error = ?err,
                "room_settings: set_avatar failed"
            );
            Err(err)
        }
    }
}

/// Clear the room avatar
///
/// Clear this room's avatar.
#[utoipa::path(
    delete,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/avatar",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    responses(
        (status = 200, description = "Avatar cleared", body = ApiResponse<serde_json::Value>),
        (status = 400, description = "Malformed request", body = crate::response::ErrorResponse),
        (status = 403, description = "Operation not permitted", body = crate::response::ErrorResponse),
        (status = 404, description = "Account or room not found", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); a write may still take effect", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
    ),
    tag = "room-settings",
)]
pub async fn remove_room_avatar(
    State(room_settings): State<Arc<dyn RoomSettingsSender>>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let started_at = Instant::now();
    match room_settings.remove_avatar(account_id, &room_id).await {
        Ok(()) => {
            tracing::info!(
                account_id = %account_id,
                room_id = %room_id,
                elapsed_ms = started_at.elapsed().as_millis(),
                "room_settings: remove_avatar succeeded"
            );
            Ok(ApiResponse::new(serde_json::json!({})))
        }
        Err(err) => {
            tracing::warn!(
                account_id = %account_id,
                room_id = %room_id,
                elapsed_ms = started_at.elapsed().as_millis(),
                error = ?err,
                "room_settings: remove_avatar failed"
            );
            Err(err.into())
        }
    }
}

/// Set a room tag
///
/// Add or update a tag on this room (room account data, not a state event).
#[utoipa::path(
    put,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/tags/{tag}",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
        ("tag" = String, Path, description = "Tag wire form: m.favourite, m.lowpriority, m.server_notice, or a u.-prefixed custom tag"),
    ),
    request_body = SetRoomTagRequest,
    responses(
        (status = 200, description = "Tag set", body = ApiResponse<serde_json::Value>),
        (status = 400, description = "Malformed request or unrecognized tag", body = crate::response::ErrorResponse),
        (status = 403, description = "Operation not permitted", body = crate::response::ErrorResponse),
        (status = 404, description = "Account or room not found", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); a write may still take effect", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
    ),
    tag = "room-settings",
)]
pub async fn set_room_tag(
    State(room_settings): State<Arc<dyn RoomSettingsSender>>,
    Path((account_id, room_id, tag)): Path<(Uuid, String, String)>,
    Json(req): Json<SetRoomTagRequest>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let started_at = Instant::now();
    match room_settings
        .set_tag(account_id, &room_id, &tag, req.order)
        .await
    {
        Ok(()) => {
            tracing::info!(
                account_id = %account_id,
                room_id = %room_id,
                tag = %tag,
                elapsed_ms = started_at.elapsed().as_millis(),
                "room_settings: set_tag succeeded"
            );
            Ok(ApiResponse::new(serde_json::json!({})))
        }
        Err(err) => {
            tracing::warn!(
                account_id = %account_id,
                room_id = %room_id,
                tag = %tag,
                elapsed_ms = started_at.elapsed().as_millis(),
                error = ?err,
                "room_settings: set_tag failed"
            );
            Err(err.into())
        }
    }
}

/// Remove a room tag
///
/// Remove a tag from this room.
#[utoipa::path(
    delete,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/tags/{tag}",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
        ("tag" = String, Path, description = "Tag wire form: m.favourite, m.lowpriority, m.server_notice, or a u.-prefixed custom tag"),
    ),
    responses(
        (status = 200, description = "Tag removed", body = ApiResponse<serde_json::Value>),
        (status = 400, description = "Malformed request or unrecognized tag", body = crate::response::ErrorResponse),
        (status = 403, description = "Operation not permitted", body = crate::response::ErrorResponse),
        (status = 404, description = "Account or room not found", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); a write may still take effect", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
    ),
    tag = "room-settings",
)]
pub async fn remove_room_tag(
    State(room_settings): State<Arc<dyn RoomSettingsSender>>,
    Path((account_id, room_id, tag)): Path<(Uuid, String, String)>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let started_at = Instant::now();
    match room_settings.remove_tag(account_id, &room_id, &tag).await {
        Ok(()) => {
            tracing::info!(
                account_id = %account_id,
                room_id = %room_id,
                tag = %tag,
                elapsed_ms = started_at.elapsed().as_millis(),
                "room_settings: remove_tag succeeded"
            );
            Ok(ApiResponse::new(serde_json::json!({})))
        }
        Err(err) => {
            tracing::warn!(
                account_id = %account_id,
                room_id = %room_id,
                tag = %tag,
                elapsed_ms = started_at.elapsed().as_millis(),
                error = ?err,
                "room_settings: remove_tag failed"
            );
            Err(err.into())
        }
    }
}

/// Route one `m.direct` edit and log it.
async fn write_direct(
    room_settings: &dyn RoomSettingsSender,
    account_id: Uuid,
    room_id: &str,
    direct: bool,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let started_at = Instant::now();
    match room_settings.set_direct(account_id, room_id, direct).await {
        Ok(()) => {
            tracing::info!(
                account_id = %account_id,
                room_id = %room_id,
                direct,
                elapsed_ms = started_at.elapsed().as_millis(),
                "room_settings: set_direct succeeded"
            );
            Ok(ApiResponse::new(serde_json::json!({})))
        }
        Err(err) => {
            tracing::warn!(
                account_id = %account_id,
                room_id = %room_id,
                direct,
                elapsed_ms = started_at.elapsed().as_millis(),
                error = ?err,
                "room_settings: set_direct failed"
            );
            Err(err.into())
        }
    }
}

/// Mark a room as a direct message
///
/// List the room in this account's `m.direct` account data, under each other
/// joined or invited member, so every client of the account shows it as a
/// direct message (`RoomDto.is_direct`). Nothing in the room changes, and
/// other members do not see it. The room must be joined and have at most 100
/// other members. Does nothing if the room is already listed.
#[utoipa::path(
    put,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/direct",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    responses(
        (status = 200, description = "The room is a direct message", body = ApiResponse<serde_json::Value>),
        (status = 400, description = "Malformed request, the room is not joined, or it has too many members", body = crate::response::ErrorResponse),
        (status = 403, description = "Operation not permitted", body = crate::response::ErrorResponse),
        (status = 404, description = "Account or room not found", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); a write may still take effect", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
    ),
    tag = "room-settings",
)]
pub async fn set_room_direct(
    State(room_settings): State<Arc<dyn RoomSettingsSender>>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    write_direct(&*room_settings, account_id, &room_id, true).await
}

/// Stop marking a room as a direct message
///
/// Remove the room from every user's list in this account's `m.direct`
/// account data. The room itself, and its membership, do not change. Does
/// nothing if the room is not listed.
#[utoipa::path(
    delete,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/direct",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    responses(
        (status = 200, description = "The room is not a direct message", body = ApiResponse<serde_json::Value>),
        (status = 400, description = "Malformed request", body = crate::response::ErrorResponse),
        (status = 403, description = "Operation not permitted", body = crate::response::ErrorResponse),
        (status = 404, description = "Account or room not found", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); a write may still take effect", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
    ),
    tag = "room-settings",
)]
pub async fn clear_room_direct(
    State(room_settings): State<Arc<dyn RoomSettingsSender>>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    write_direct(&*room_settings, account_id, &room_id, false).await
}
