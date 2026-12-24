//! Test-only bridge admission. The caller must prove device ownership and
//! enforce message policy before submitting a decrypted candidate.

use serde_json::Value;
use sqlx_core::{query::query, query_scalar::query_scalar};
use sqlx_postgres::PgConnection;

use super::{Binding, Claim, PendingRepeat};
use crate::events::{Decryption, PENDING_UTD_COLUMNS};
use crate::{event_visibility, EventCrypto, NewEvent, Store, StoreError, TimelineWriteOutcome};

pub struct BridgeMessage<'a> {
    pub crypto: EventCrypto<'a>,
    pub recipient: &'a str,
    pub recipient_device: &'a str,
    pub room_id: &'a str,
    pub bridge: &'a str,
    pub sender: &'a str,
    pub origin_ts: i64,
    pub message_index: u32,
    /// Authenticated Megolm message, independent of JSON/base64 encoding.
    pub message: &'a [u8],
}

pub enum Destination<'a> {
    /// A remote linked read must not insert an isolated timeline row.
    Linked,
    /// Recover only the same ciphertext row we checked.
    Pending {
        row_id: i64,
        envelope: &'a Value,
        content: &'a Value,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Admission {
    Linked,
    Recovered(i64),
    Duplicate,
    /// The selected row disappeared or was replaced before admission.
    Stale,
    Conflict,
    Ineligible,
}

impl BridgeMessage<'_> {
    fn ineligible(&self, reason: &'static str) -> Admission {
        tracing::debug!(
            account_id = %self.crypto.account_id,
            room_id = self.room_id,
            event_id = self.crypto.event_id,
            reason,
            "bridge message admission refused"
        );
        Admission::Ineligible
    }

    async fn eligible(
        &self,
        db: &mut PgConnection,
        destination: &Destination<'_>,
    ) -> Result<bool, StoreError> {
        // Lock the summary before the selection, as set_room_bridge does.
        // The decryption write can update the same summary.
        let account = self.crypto.account_id;
        // Linked reads only need the room to survive. A pending transition
        // can update its summary and must take the stronger lock up front.
        let lock = match destination {
            Destination::Linked => "KEY SHARE",
            Destination::Pending { .. } => "NO KEY UPDATE",
        };
        let sql = format!(
            "SELECT TRUE FROM room_summaries r JOIN accounts a USING (account_id) \
             WHERE account_id=$1 AND room_id=$2 AND a.state='active' AND a.exclude_insecure_devices \
             AND a.user_id=$3 AND a.device_id=$4 AND NOT EXISTS (SELECT 1 FROM room_purge_intents \
                 WHERE account_id=$1 AND room_id=$2) FOR SHARE OF a FOR {lock} OF r",
        );
        let active: Option<bool> = query_scalar(&sql)
            .bind(account)
            .bind(self.room_id)
            .bind(self.recipient)
            .bind(self.recipient_device)
            .fetch_optional(&mut *db)
            .await?;
        if active.is_none() {
            return Ok(false);
        }
        Ok(query(
            "SELECT 1 FROM room_bridges WHERE account_id=$1 AND room_id=$2 \
             AND bridge_user_id=$3 FOR SHARE",
        )
        .bind(account)
        .bind(self.room_id)
        .bind(self.bridge)
        .fetch_optional(db)
        .await?
        .is_some())
    }

    async fn linked_available(&self, db: &mut PgConnection) -> Result<bool, StoreError> {
        // Defer to the stored projection if ingestion won while the card was
        // loading. A redaction can also precede a still-absent target.
        let valid = event_visibility::redaction_with_current_authority("redaction", "target");
        let sql = format!(
            "SELECT NOT EXISTS (SELECT 1 FROM events WHERE account_id=$1 AND event_id=$2) \
             AND NOT EXISTS (SELECT 1 FROM events redaction CROSS JOIN \
              (SELECT $1::uuid account_id, $2::text event_id, $3::text room_id, \
                      $4::text sender, NULL::jsonb raw_event) target WHERE {valid})"
        );
        Ok(query_scalar(&sql)
            .bind(self.crypto.account_id)
            .bind(self.crypto.event_id)
            .bind(self.room_id)
            .bind(self.sender)
            .fetch_one(db)
            .await?)
    }
}

/// Compare the immutable envelope fields at both the pending write and
/// admission. Neither copy may carry a redaction marker.
fn same_envelope(parameter: u8) -> String {
    format!(
        "raw_event#>'{{unsigned,redacted_because}}' IS NULL \
         AND ${parameter}::jsonb#>'{{unsigned,redacted_because}}' IS NULL \
         AND raw_event - ARRAY['unsigned','sticky','msc4354_sticky'] \
           = ${parameter}::jsonb - ARRAY['unsigned','sticky','msc4354_sticky']"
    )
}

/// The homeserver can change unsigned age or bundles between page requests.
/// Retry only the original row while its identity is still pinned by the
/// pending writer. Never copy a redaction, reason or ciphertext from a repeat.
pub(super) async fn pending_repeat(
    db: &mut PgConnection,
    event: &NewEvent<'_>,
    row_id: i64,
) -> Result<TimelineWriteOutcome, StoreError> {
    let sql = format!(
        "SELECT {PENDING_UTD_COLUMNS} FROM events \
         WHERE account_id=$1 AND room_id=$2 AND id=$3 AND content IS NULL \
         AND event_type='m.room.encrypted' \
         AND {same}",
        same = same_envelope(4),
    );
    let pending = sqlx_core::query_as::query_as(&sql)
        .bind(event.account_id)
        .bind(event.room_id)
        .bind(row_id)
        .bind(&event.raw_event)
        .fetch_optional(db)
        .await?;
    Ok(pending.map_or(
        TimelineWriteOutcome::Mismatch,
        TimelineWriteOutcome::Pending,
    ))
}

impl Store {
    /// The bridge prototype can retry an otherwise identical pending event
    /// when the homeserver has refreshed its unsigned metadata.
    pub async fn upsert_pending_for_bridge(
        &self,
        event: &NewEvent<'_>,
        backfilled_at: Option<i64>,
        decode: fn(&str) -> Option<Vec<u8>>,
    ) -> Result<TimelineWriteOutcome, StoreError> {
        self.write_pending_event(event, backfilled_at, decode, PendingRepeat::Bridge)
            .await
    }

    /// Release no content until this succeeds. A repeat from a linked read
    /// may still owe a pending-row transition. Only its winner may publish.
    pub async fn admit_bridge_message(
        &self,
        message: &BridgeMessage<'_>,
        destination: Destination<'_>,
    ) -> Result<Admission, StoreError> {
        let crypto = &message.crypto;
        let Some(session_id) = crypto.session_id else {
            return Ok(message.ineligible("missing_session_id"));
        };
        if crypto.sender_trust != Some("mismatched_sender")
            || crypto.device_id.is_some()
            || crypto.forwarded
            || crypto.verification_state != "unverified"
        {
            return Ok(message.ineligible("invalid_mismatch_provenance"));
        }
        let account = crypto.account_id;
        let room = message.room_id;
        let key = Binding {
            account,
            session_id,
            index: message.message_index,
            event_id: crypto.event_id,
            room,
            sender: message.sender,
            timestamp: message.origin_ts,
            message: message.message,
        }
        .prepare();
        let mut tx = self.pool.begin().await?;
        event_visibility::lock_redaction_scope(&mut tx, account, room).await?;
        super::lock_event(&mut tx, account, crypto.event_id).await?;
        if !message.eligible(&mut tx, &destination).await? {
            return Ok(message.ineligible("account_room_or_selection_changed"));
        }
        let claim = key
            .claim(&mut tx, message.recipient, message.recipient_device)
            .await?;
        if matches!(claim, Claim::Inactive) {
            return Ok(message.ineligible("inactive_recipient"));
        }
        if matches!(claim, Claim::Conflict) {
            return Ok(Admission::Conflict);
        }
        // Every early return rolls back a tentative claim and any writes.
        let outcome = match destination {
            Destination::Linked => {
                if !message.linked_available(&mut tx).await? {
                    return Ok(message.ineligible("linked_target_stored_or_redacted"));
                }
                Admission::Linked
            }
            Destination::Pending {
                row_id,
                envelope,
                content,
            } => {
                let redacted = event_visibility::event_is_redacted("e");
                // A redaction blocks admission but leaves the same row to
                // classify. Only loss of row identity makes an attempt stale.
                let sql = format!(
                    "SELECT content IS NULL AND event_type='m.room.encrypted', \
                            (sender=$4 AND origin_ts=$5 AND megolm_session_id=$6 \
                             AND NOT {redacted} AND {same}) IS TRUE \
                     FROM events e \
                     WHERE account_id=$1 AND room_id=$2 AND event_id=$3 AND e.id=$8 FOR UPDATE",
                    same = same_envelope(7),
                );
                let target: Option<(bool, bool)> = sqlx_core::query_as::query_as(&sql)
                    .bind(account)
                    .bind(room)
                    .bind(crypto.event_id)
                    .bind(message.sender)
                    .bind(message.origin_ts)
                    .bind(session_id)
                    .bind(envelope)
                    .bind(row_id)
                    .fetch_optional(&mut *tx)
                    .await?;
                let Some((pending, eligible)) = target else {
                    return Ok(Admission::Stale);
                };
                if !eligible {
                    return Ok(message.ineligible("pending_target_changed_or_redacted"));
                }
                if !pending {
                    return Ok(if matches!(claim, Claim::Repeat) {
                        Admission::Duplicate
                    } else {
                        message.ineligible("target_not_pending")
                    });
                }
                let decryption = Decryption {
                    content,
                    event_type: "m.room.message",
                    decrypted_body_text: content.get("body").and_then(Value::as_str),
                    relates_to: content.get("m.relates_to"),
                };
                let Some(order) =
                    Self::write_decryption(&mut tx, account, room, crypto.event_id, decryption)
                        .await?
                else {
                    return Ok(message.ineligible("pending_update_lost"));
                };
                let stored = Self::write_event_crypto(&mut tx, crypto).await?;
                if stored.as_deref() != crypto.sender_trust {
                    return Ok(message.ineligible("stored_warning_mismatch"));
                }
                Admission::Recovered(order)
            }
        };
        tx.commit().await?;
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn linked_admission_allows_summary_updates_but_fences_revocation_and_purge() {
        let store = Store::connect(&std::env::var("DATABASE_URL").unwrap(), 3)
            .await
            .unwrap();
        let user = format!("@reader-{}:localhost", uuid::Uuid::new_v4());
        let account = store
            .upsert_account(&user, "https://hs.example.org")
            .await
            .unwrap()
            .account_id;
        let room = "!room:localhost";
        let bridge = "@bridge:localhost";
        query("UPDATE accounts SET device_id='DEV', exclude_insecure_devices=true WHERE account_id=$1")
            .bind(account).execute(store.pool()).await.unwrap();
        query(
            "INSERT INTO room_summaries (account_id,room_id,last_activity_ts,last_event_id, \
               last_event_row_id,last_activity_is_content) VALUES ($1,$2,1,'$first',1,true)",
        )
        .bind(account)
        .bind(room)
        .execute(store.pool())
        .await
        .unwrap();
        assert!(store.set_room_bridge(account, room, bridge).await.unwrap());
        let message = BridgeMessage {
            crypto: EventCrypto {
                account_id: account,
                event_id: "$candidate",
                session_id: Some("session"),
                curve25519_key: None,
                ed25519_key: None,
                forwarded: false,
                forwarder_user_id: None,
                forwarder_device_id: None,
                device_id: None,
                verification_state: "unverified",
                sender_trust: Some("mismatched_sender"),
            },
            recipient: &user,
            recipient_device: "DEV",
            room_id: room,
            bridge,
            sender: "@ghost:localhost",
            origin_ts: 2,
            message_index: 0,
            message: b"packet",
        };
        let mut tx = store.pool().begin().await.unwrap();
        event_visibility::lock_redaction_scope(&mut tx, account, room)
            .await
            .unwrap();
        assert!(message
            .eligible(&mut tx, &Destination::Linked)
            .await
            .unwrap());
        let updated = query(
            "UPDATE room_summaries SET last_activity_ts=2 WHERE account_id=$1 AND room_id=$2",
        )
        .bind(account)
        .bind(room)
        .execute(store.pool())
        .await
        .unwrap();
        assert_eq!(updated.rows_affected(), 1);

        // Observe both actual waiters, so scheduler delays cannot pass the test.
        // The bound stays under the 3 s `lock_timeout` the pool sets: a waiter
        // that really is slow is then reported as "did not observe both
        // waiters", not as a 55P03 from its own timeout.
        let clear = store.clear_room_bridge(account, room);
        let purge = store.queue_room_purge(account, room);
        tokio::pin!(clear, purge);
        tokio::select! {
            result = &mut clear => panic!("selection changed during admission: {result:?}"),
            result = &mut purge => panic!("purge started during admission: {result:?}"),
            _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("did not observe both waiters"),
            _ = async {
                loop {
                    // Read `pg_locks`, not `pg_stat_activity`: inside a
                    // transaction the activity view is a snapshot taken at the
                    // first read, so a waiter that had not registered by then
                    // would never be counted and the loop would run out its
                    // clock.
                    let waiting: i64 = query_scalar("SELECT count(DISTINCT pid) FROM pg_locks \
                        WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid))")
                        .fetch_one(&mut *tx).await.unwrap();
                    if waiting == 2 { break; }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
        tx.commit().await.unwrap();
        assert!(clear.await.unwrap());
        purge.await.unwrap();
        // Even an existing selection cannot override a pending purge.
        assert!(store.set_room_bridge(account, room, bridge).await.unwrap());
        assert_eq!(
            store
                .admit_bridge_message(&message, Destination::Linked)
                .await
                .unwrap(),
            Admission::Ineligible
        );
        store.delete_account_row(account).await.unwrap();
    }
}
