//! Each joined room's notification mode, cached for the room list (ADR 0145
//! § 1). The sync engine writes these rows from matrix-sdk's reading of the
//! account's push rules; nothing here evaluates a push rule.

use std::collections::HashMap;

use axon_core::{RoomListNotification, RoomNotificationMode, RoomNotificationSetting};
use sqlx_postgres::Postgres;
use uuid::Uuid;

use crate::{Store, StoreError};

fn mode_text(mode: RoomNotificationMode) -> &'static str {
    match mode {
        RoomNotificationMode::AllMessages => "all",
        RoomNotificationMode::MentionsAndKeywordsOnly => "mentions_and_keywords",
        RoomNotificationMode::Mute => "mute",
    }
}

fn setting_text(setting: RoomNotificationSetting) -> &'static str {
    match setting {
        RoomNotificationSetting::Default => "default",
        RoomNotificationSetting::Mode(mode) => mode_text(mode),
    }
}

fn parse_mode(text: &str) -> Option<RoomNotificationMode> {
    match text {
        "all" => Some(RoomNotificationMode::AllMessages),
        "mentions_and_keywords" => Some(RoomNotificationMode::MentionsAndKeywordsOnly),
        "mute" => Some(RoomNotificationMode::Mute),
        _ => None,
    }
}

/// A stored row's modes. A `mode` this build does not know reads as no row,
/// so a value a newer server wrote never drops the room from the list.
pub(crate) fn parse_row(
    mode: Option<&str>,
    effective: Option<&str>,
) -> Option<RoomListNotification> {
    let setting = match mode? {
        "default" => RoomNotificationSetting::Default,
        other => RoomNotificationSetting::Mode(parse_mode(other)?),
    };
    Some(RoomListNotification {
        setting,
        effective: effective.and_then(parse_mode),
    })
}

impl Store {
    /// Store `modes` in one statement and return how many rows it inserted
    /// or changed. A row that already holds its value is left alone, so its
    /// `updated_at`, and with it the next room-list delta (ADR 0134), does
    /// not move. Each room may appear once.
    pub async fn upsert_room_notification_modes(
        &self,
        account_id: Uuid,
        modes: &[(String, RoomListNotification)],
    ) -> Result<u64, StoreError> {
        if modes.is_empty() {
            return Ok(0);
        }
        let room_ids: Vec<&str> = modes.iter().map(|(room_id, _)| room_id.as_str()).collect();
        let settings: Vec<&str> = modes
            .iter()
            .map(|(_, modes)| setting_text(modes.setting))
            .collect();
        let effective: Vec<Option<&str>> = modes
            .iter()
            .map(|(_, modes)| modes.effective.map(mode_text))
            .collect();
        let result = sqlx_core::query::query(
            "INSERT INTO room_notification_modes AS m \
               (account_id, room_id, mode, effective_mode) \
             SELECT $1, t.room_id, t.mode, t.effective_mode \
             FROM UNNEST($2::text[], $3::text[], $4::text[]) \
               AS t(room_id, mode, effective_mode) \
             ON CONFLICT (account_id, room_id) DO UPDATE SET \
               mode = EXCLUDED.mode, effective_mode = EXCLUDED.effective_mode \
             WHERE (m.mode, m.effective_mode) \
               IS DISTINCT FROM (EXCLUDED.mode, EXCLUDED.effective_mode)",
        )
        .bind(account_id)
        .bind(room_ids)
        .bind(settings)
        .bind(effective)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// This account's stored modes by room id, to seed the sync engine's
    /// dedup cache so a restart rewrites only what changed.
    pub async fn room_notification_modes(
        &self,
        account_id: Uuid,
    ) -> Result<HashMap<String, RoomListNotification>, StoreError> {
        let rows: Vec<(String, String, Option<String>)> =
            sqlx_core::query_as::query_as::<Postgres, _>(
                "SELECT room_id, mode, effective_mode \
                 FROM room_notification_modes WHERE account_id = $1",
            )
            .bind(account_id)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(room_id, mode, effective)| {
                Some((room_id, parse_row(Some(&mode), effective.as_deref())?))
            })
            .collect())
    }

    /// Delete this account's rows for rooms not in `joined_room_ids`. An
    /// empty list deletes them all, so a caller must not pass one that only
    /// means "not loaded yet", as with
    /// [`delete_stale_room_unread_counts`](Self::delete_stale_room_unread_counts).
    pub async fn delete_stale_room_notification_modes(
        &self,
        account_id: Uuid,
        joined_room_ids: &[String],
    ) -> Result<(), StoreError> {
        sqlx_core::query::query(
            "DELETE FROM room_notification_modes \
             WHERE account_id = $1 AND room_id <> ALL($2)",
        )
        .bind(account_id)
        .bind(joined_room_ids)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODES: [RoomNotificationMode; 3] = [
        RoomNotificationMode::AllMessages,
        RoomNotificationMode::MentionsAndKeywordsOnly,
        RoomNotificationMode::Mute,
    ];

    #[test]
    fn every_value_round_trips_through_its_text() {
        let settings = MODES
            .map(RoomNotificationSetting::Mode)
            .into_iter()
            .chain([RoomNotificationSetting::Default]);
        for setting in settings {
            for effective in MODES.map(Some).into_iter().chain([None]) {
                assert_eq!(
                    parse_row(Some(setting_text(setting)), effective.map(mode_text)),
                    Some(RoomListNotification { setting, effective })
                );
            }
        }
    }

    #[test]
    fn a_missing_or_unknown_mode_reads_as_no_row() {
        assert_eq!(parse_row(None, None), None);
        assert_eq!(parse_row(Some("threads_only"), Some("all")), None);
    }
}
