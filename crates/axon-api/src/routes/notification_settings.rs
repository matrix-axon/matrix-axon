//! Notification settings (ADR 0145 § 1): each room's mode, and the account's
//! default mode for each kind of room and its keywords.
//!
//! Every value is a Matrix push rule. The handlers route through the
//! [`NotificationSettingsSender`] port, whose implementation reads and writes
//! the rules with matrix-sdk's `NotificationSettings`, so a mode set here is
//! the mode Element shows, and the reverse. Badges, toasts and push already
//! follow the push rules, so nothing else changes when a setting does.
//!
//! A write answers with the settings as they stand after it, so a client
//! needs no second read. Another client's change arrives as a
//! `notification_settings.changed` frame naming the account, after which a
//! client re-reads what it displays.
//!
//! Every call is logged with `account_id`, `room_id` where there is one, the
//! requested setting on a write, elapsed time, and on failure the mapped
//! error. A keyword is never logged, and is why adding and removing one are
//! fields of the request body: the request log records every path. matrix-sdk
//! puts the keyword in the path of its own requests; the vendored copy is
//! patched to leave it out of the log (`crates/third-party/README.md`).

use std::sync::Arc;
use std::time::Instant;

use axon_core::AccountNotificationSettingsChange;
use axum::extract::State;
use uuid::Uuid;

use crate::dto::{
    NotificationSettingsDto, RoomNotificationModeDto, SetNotificationSettingsRequest,
    SetRoomNotificationModeRequest,
};
use crate::extract::{Json, Path};
use crate::response::{ApiError, ApiResponse};
use crate::sender::{NotificationSettingsSender, SendError};

/// Log a finished call and map its error.
fn finish<T>(
    result: Result<T, SendError>,
    started_at: Instant,
    account_id: Uuid,
    room_id: Option<&str>,
    call: &'static str,
) -> Result<T, ApiError> {
    let elapsed_ms = started_at.elapsed().as_millis();
    match result {
        Ok(value) => {
            tracing::info!(
                account_id = %account_id,
                room_id,
                call,
                elapsed_ms,
                "notification_settings: call succeeded"
            );
            Ok(value)
        }
        Err(err) => {
            tracing::warn!(
                account_id = %account_id,
                room_id,
                call,
                elapsed_ms,
                error = ?err,
                "notification_settings: call failed"
            );
            Err(err.into())
        }
    }
}

/// Get a room's notification mode
///
/// The room's own notification setting (`default` when it has none) and the
/// mode in force. The room must be joined.
#[utoipa::path(
    get,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/notification-mode",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    responses(
        (status = 200, description = "The room's notification mode", body = ApiResponse<RoomNotificationModeDto>),
        (status = 400, description = "Malformed request, or the room is not joined", body = crate::response::ErrorResponse),
        (status = 404, description = "Account or room not found", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121)", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
    ),
    tag = "notification-settings",
)]
pub async fn get_room_notification_mode(
    State(settings): State<Arc<dyn NotificationSettingsSender>>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
) -> Result<ApiResponse<RoomNotificationModeDto>, ApiError> {
    let started_at = Instant::now();
    let result = settings.room_notification_mode(account_id, &room_id).await;
    let state = finish(
        result,
        started_at,
        account_id,
        Some(&room_id),
        "room_notification_mode",
    )?;
    Ok(ApiResponse::new(state.into()))
}

/// Set a room's notification mode
///
/// Give the room a notification mode of its own, or `default` to delete the
/// room's own push rules so the account default for its kind applies. The
/// room must be joined. Answers with the mode as it stands after the write.
/// Writes to one account's notification settings take turns, so two at once
/// cannot leave a room with both a mute rule and another mode's rule.
#[utoipa::path(
    put,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/notification-mode",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    request_body = SetRoomNotificationModeRequest,
    responses(
        (status = 200, description = "Mode set", body = ApiResponse<RoomNotificationModeDto>),
        (status = 400, description = "Malformed request, an unknown field, or the room is not joined", body = crate::response::ErrorResponse),
        (status = 404, description = "Account or room not found", body = crate::response::ErrorResponse),
        (status = 409, description = "The write may have landed, but the account's push rules kept changing before it could be read back (`push_rules_changed`); read the settings again", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error. The write may already have taken effect: setting `default` deletes the room's rules before the room's kind is read for `effective_mode`", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); the write may still take effect", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
    ),
    tag = "notification-settings",
)]
pub async fn set_room_notification_mode(
    State(settings): State<Arc<dyn NotificationSettingsSender>>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
    Json(req): Json<SetRoomNotificationModeRequest>,
) -> Result<ApiResponse<RoomNotificationModeDto>, ApiError> {
    let started_at = Instant::now();
    tracing::debug!(
        account_id = %account_id,
        room_id = %room_id,
        mode = ?req.mode,
        "notification_settings: setting room mode"
    );
    let result = settings
        .set_room_notification_mode(account_id, &room_id, req.mode.into())
        .await;
    let state = finish(
        result,
        started_at,
        account_id,
        Some(&room_id),
        "set_room_notification_mode",
    )?;
    Ok(ApiResponse::new(state.into()))
}

/// Get notification settings
///
/// The account's default notification mode for each kind of room: group or
/// one-to-one (exactly two members), each encrypted or not. `all_disabled`
/// says whether the account has turned off every notification. `keywords`
/// lists the words that notify in every room that is not muted.
#[utoipa::path(
    get,
    path = "/v1/accounts/{account_id}/notification-settings",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
    ),
    responses(
        (status = 200, description = "The account's notification settings", body = ApiResponse<NotificationSettingsDto>),
        (status = 400, description = "Malformed request", body = crate::response::ErrorResponse),
        (status = 404, description = "Account not found", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121)", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
    ),
    tag = "notification-settings",
)]
pub async fn get_notification_settings(
    State(settings): State<Arc<dyn NotificationSettingsSender>>,
    Path(account_id): Path<Uuid>,
) -> Result<ApiResponse<NotificationSettingsDto>, ApiError> {
    let started_at = Instant::now();
    let result = settings.notification_settings(account_id).await;
    let current = finish(
        result,
        started_at,
        account_id,
        None,
        "notification_settings",
    )?;
    Ok(ApiResponse::new(current.into()))
}

/// Set notification settings
///
/// Change the account's default notification modes, turn every notification
/// off or back on with `all_disabled`, or add or remove one keyword. Only the
/// settings named change. A default is `all` or `mentions_and_keywords`:
/// Matrix cannot store a default of `mute`. Answers with the settings as they
/// stand after the write. `all_disabled`, the keyword and each default are
/// separate homeserver writes, made in that order, so a failure part-way,
/// including a `409`, may leave the earlier ones written; read the settings
/// again after an error.
#[utoipa::path(
    put,
    path = "/v1/accounts/{account_id}/notification-settings",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
    ),
    request_body = SetNotificationSettingsRequest,
    responses(
        (status = 200, description = "Settings set", body = ApiResponse<NotificationSettingsDto>),
        (status = 400, description = "Malformed request, an unknown field, a default of `mute` or `default`, a keyword that cannot be added, a keyword whose name another client used for a different one, an account that already has 100 or more keywords, or both `add_keyword` and `remove_keyword`", body = crate::response::ErrorResponse),
        (status = 404, description = "Account not found", body = crate::response::ErrorResponse),
        (status = 409, description = "The write may have landed, but the account's push rules kept changing before it could be read back (`push_rules_changed`). Any of the settings named may already be written; read the settings again", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error. Settings written before the failing one stay written; read the settings again", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); the write may still take effect", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
    ),
    tag = "notification-settings",
)]
pub async fn set_notification_settings(
    State(settings): State<Arc<dyn NotificationSettingsSender>>,
    Path(account_id): Path<Uuid>,
    Json(req): Json<SetNotificationSettingsRequest>,
) -> Result<ApiResponse<NotificationSettingsDto>, ApiError> {
    let started_at = Instant::now();
    let result = match AccountNotificationSettingsChange::try_from(req) {
        Ok(change) => {
            // The change's `Debug` leaves a keyword out.
            tracing::debug!(
                account_id = %account_id,
                change = ?change,
                "notification_settings: setting account settings"
            );
            settings.set_notification_settings(account_id, change).await
        }
        Err(reason) => Err(SendError::Invalid(reason)),
    };
    let current = finish(
        result,
        started_at,
        account_id,
        None,
        "set_notification_settings",
    )?;
    Ok(ApiResponse::new(current.into()))
}
