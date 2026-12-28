//! Compact replay receipts for synchronous text and sticker sends.

use sqlx_core::row::Row;
use uuid::Uuid;

use crate::{Store, StoreError};

#[derive(Clone, Debug)]
pub struct MessageSendKey<'a> {
    pub account_id: Uuid,
    pub room_id: &'a str,
    pub txn_id: Uuid,
}

#[derive(Debug)]
pub struct MessageSendReceipt {
    pub fingerprint: Vec<u8>,
    pub event_id: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum MessageSendReservation {
    Reserved,
    AlreadyReserved,
    AccountMissing,
}

impl Store {
    /// Positive evidence from sync for a synchronous media transaction.
    pub async fn synced_media_send_event(
        &self,
        account_id: Uuid,
        room_id: &str,
        matrix_txn: &str,
    ) -> Result<Option<String>, StoreError> {
        Ok(sqlx_core::query_scalar::query_scalar(
            "SELECT e.event_id FROM events e JOIN accounts a USING (account_id)
             WHERE e.account_id = $1 AND e.room_id = $2 AND e.sender = a.user_id
               AND (e.raw_event -> 'unsigned' ->> 'transaction_id') LIKE 'axon-media-%'
               AND (e.raw_event -> 'unsigned' ->> 'transaction_id') = $3
             ORDER BY e.id LIMIT 1",
        )
        .bind(account_id)
        .bind(room_id)
        .bind(matrix_txn)
        .fetch_optional(&self.read_pool)
        .await?)
    }

    pub async fn reserve_message_send(
        &self,
        key: &MessageSendKey<'_>,
        receipt_id: Uuid,
        fingerprint: &[u8],
    ) -> Result<MessageSendReservation, StoreError> {
        let result = sqlx_core::query::query(
            "INSERT INTO message_send_receipts (receipt_id, account_id, room_id, txn_id, fingerprint)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (account_id, room_id, txn_id) DO NOTHING",
        )
        .bind(receipt_id)
        .bind(key.account_id)
        .bind(key.room_id)
        .bind(key.txn_id)
        .bind(fingerprint)
        .execute(&self.pool)
        .await;
        match result {
            Ok(result) if result.rows_affected() == 1 => Ok(MessageSendReservation::Reserved),
            Ok(_) => Ok(MessageSendReservation::AlreadyReserved),
            Err(sqlx_core::Error::Database(error))
                if error.is_foreign_key_violation()
                    && error.constraint() == Some("message_send_receipts_account_id_fkey") =>
            {
                Ok(MessageSendReservation::AccountMissing)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub async fn message_send_receipt(
        &self,
        key: &MessageSendKey<'_>,
    ) -> Result<Option<MessageSendReceipt>, StoreError> {
        let row = sqlx_core::query::query(
            "SELECT fingerprint, event_id FROM message_send_receipts
             WHERE account_id = $1 AND room_id = $2 AND txn_id = $3",
        )
        .bind(key.account_id)
        .bind(key.room_id)
        .bind(key.txn_id)
        .fetch_optional(&self.read_pool)
        .await?;
        row.map(|row| {
            Ok(MessageSendReceipt {
                fingerprint: row.try_get("fingerprint")?,
                event_id: row.try_get("event_id")?,
            })
        })
        .transpose()
    }

    pub async fn confirm_message_send(
        &self,
        account_id: Uuid,
        room_id: &str,
        receipt_id: Uuid,
        event_id: &str,
    ) -> Result<(), StoreError> {
        sqlx_core::query::query(
            "UPDATE message_send_receipts SET event_id = $4
             WHERE account_id = $1 AND room_id = $2 AND receipt_id = $3 AND event_id IS NULL",
        )
        .bind(account_id)
        .bind(room_id)
        .bind(receipt_id)
        .bind(event_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Release after a definite rejection. An event seen by sync wins.
    pub async fn release_message_send(&self, receipt_id: Uuid) -> Result<bool, StoreError> {
        let result = sqlx_core::query::query(
            "DELETE FROM message_send_receipts WHERE receipt_id = $1 AND event_id IS NULL",
        )
        .bind(receipt_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }
}
