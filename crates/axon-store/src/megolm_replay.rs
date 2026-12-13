//! ADR 0147 admission transaction. Only the test-only bridge spike calls it.
//! The caller proves device ownership, authenticates the ciphertext and checks
//! message policy before submitting a candidate. Never claim a header on sight.

use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx_core::{query::query, query_scalar::query_scalar};
use sqlx_postgres::PgConnection;

use crate::{event_visibility, events::Decryption, EventCrypto, Store, StoreError};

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
        envelope: &'a Value,
        content: &'a Value,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Admission {
    Linked,
    Recovered(i64),
    Duplicate,
    Conflict,
    Ineligible,
}

fn fingerprint(domain: &[u8], fields: &[&[u8]]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"axon/megolm/v1/");
    hash.update(domain);
    for field in fields {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field);
    }
    hash.finalize().into()
}

#[derive(Debug, PartialEq, Eq)]
enum Claim {
    First,
    Repeat,
    Conflict,
}

/// No bridge-specific identifiers in either key. A change of configuration
/// cannot create a new namespace for an already used Megolm index.
struct Binding<'a> {
    account: uuid::Uuid,
    session_id: &'a str,
    index: u32,
    event_id: &'a str,
    room: &'a str,
    sender: &'a str,
    timestamp: i64,
    message: &'a [u8],
}

impl Binding<'_> {
    async fn claim(&self, db: &mut PgConnection) -> Result<Claim, StoreError> {
        let account = self.account;
        let session = fingerprint(b"session", &[self.session_id.as_bytes()]);
        let index = i64::from(self.index);
        let event = fingerprint(b"event", &[self.event_id.as_bytes()]);
        let binding = fingerprint(
            b"binding",
            &[
                self.room.as_bytes(),
                self.sender.as_bytes(),
                &self.timestamp.to_be_bytes(),
                self.message,
            ],
        );
        let inserted = query(
            "INSERT INTO megolm_replay (account_id, session_hash, message_index, event_hash, binding) \
             VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
        )
        .bind(account)
        .bind(session.as_slice())
        .bind(index)
        .bind(event.as_slice())
        .bind(binding.as_slice())
        .execute(&mut *db)
        .await?;
        if inserted.rows_affected() == 1 {
            return Ok(Claim::First);
        }
        // A concurrent winner can be invisible to the INSERT's snapshot.
        // Require one row matching BOTH unique constraints and all evidence.
        let exact: bool = query_scalar(
            "SELECT EXISTS (SELECT 1 FROM megolm_replay WHERE account_id=$1 \
             AND session_hash=$2 AND message_index=$3 AND event_hash=$4 AND binding=$5)",
        )
        .bind(account)
        .bind(session.as_slice())
        .bind(index)
        .bind(event.as_slice())
        .bind(binding.as_slice())
        .fetch_one(db)
        .await?;
        Ok(if exact {
            Claim::Repeat
        } else {
            Claim::Conflict
        })
    }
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

    async fn eligible(&self, db: &mut PgConnection) -> Result<bool, StoreError> {
        // Lock the summary before the selection, as set_room_bridge does.
        // The decryption write can update the same summary.
        let account = self.crypto.account_id;
        let active: Option<bool> = query_scalar(
            "SELECT TRUE FROM room_summaries r JOIN accounts a USING (account_id) \
             WHERE account_id=$1 AND room_id=$2 AND a.state='active' AND a.exclude_insecure_devices \
             AND a.user_id=$3 AND a.device_id=$4 AND NOT EXISTS (SELECT 1 FROM room_purge_intents \
                 WHERE account_id=$1 AND room_id=$2) FOR SHARE OF a FOR NO KEY UPDATE OF r",
        )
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

impl Store {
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
        let mut tx = self.pool.begin().await?;
        event_visibility::lock_redaction_scope(&mut tx, account, room).await?;
        if !message.eligible(&mut tx).await? {
            return Ok(message.ineligible("account_room_or_selection_changed"));
        }
        let claim = Binding {
            account,
            session_id,
            index: message.message_index,
            event_id: crypto.event_id,
            room,
            sender: message.sender,
            timestamp: message.origin_ts,
            message: message.message,
        }
        .claim(&mut tx)
        .await?;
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
            Destination::Pending { envelope, content } => {
                let redacted = event_visibility::event_is_redacted("e");
                let sql = format!(
                    "SELECT content IS NULL AND event_type='m.room.encrypted' FROM events e \
                     WHERE account_id=$1 AND room_id=$2 AND event_id=$3 AND sender=$4 AND origin_ts=$5 \
                     AND megolm_session_id=$6 AND NOT {redacted} \
                     AND raw_event#>'{{unsigned,redacted_because}}' IS NULL \
                     AND raw_event - ARRAY['unsigned','sticky','msc4354_sticky'] \
                       = $7::jsonb - ARRAY['unsigned','sticky','msc4354_sticky'] FOR UPDATE"
                );
                let pending: Option<bool> = query_scalar(&sql)
                    .bind(account)
                    .bind(room)
                    .bind(crypto.event_id)
                    .bind(message.sender)
                    .bind(message.origin_ts)
                    .bind(session_id)
                    .bind(envelope)
                    .fetch_optional(&mut *tx)
                    .await?;
                match (pending, claim) {
                    (Some(false), Claim::Repeat) => return Ok(Admission::Duplicate),
                    (Some(true), _) => {}
                    _ => return Ok(message.ineligible("pending_target_changed_or_redacted")),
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
    use uuid::Uuid;

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn replay_unique_constraints_arbitrate_concurrent_transactions() {
        let store = Store::connect(&std::env::var("DATABASE_URL").unwrap(), 3)
            .await
            .unwrap();
        let account = |prefix: &str| format!("@{prefix}-{}:localhost", Uuid::new_v4());
        let a = store
            .upsert_account(&account("replay"), "https://hs.example.org")
            .await
            .unwrap()
            .account_id;
        let b = store
            .upsert_account(&account("other"), "https://hs.example.org")
            .await
            .unwrap()
            .account_id;
        let original = Binding {
            account: a,
            session_id: "session",
            index: u32::MAX,
            event_id: "$first",
            room: "!room:localhost",
            sender: "@ghost:localhost",
            timestamp: 1,
            message: b"authenticated",
        };
        // Deliberately bypass the room lock. Force a unique-index wait on
        // another connection, checking the winner after the INSERT snapshot.
        for (index, event_id, contender_id, expected) in [
            (u32::MAX, "$first", "$first", Claim::Repeat),
            (0, "$second", "$alias", Claim::Conflict),
        ] {
            let winner = Binding {
                index,
                event_id,
                ..original
            };
            let mut first = store.pool().begin().await.unwrap();
            let mut second = store.pool().begin().await.unwrap();
            let pid: i32 = query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *second)
                .await
                .unwrap();
            assert_eq!(winner.claim(&mut first).await.unwrap(), Claim::First);
            let contender = Binding {
                event_id: contender_id,
                ..winner
            };
            let release = async {
                loop {
                    let waiting: bool =
                        query_scalar("SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))")
                            .bind(pid)
                            .fetch_one(&mut *first)
                            .await
                            .unwrap();
                    if waiting {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                first.commit().await.unwrap();
            };
            let (_, result) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(release, contender.claim(&mut second))
            })
            .await
            .unwrap();
            assert_eq!(result.unwrap(), expected);
            second.commit().await.unwrap();
        }
        let mut db = store.pool().acquire().await.unwrap();
        for changed in [
            Binding {
                index: 1,
                ..original
            },
            Binding {
                session_id: "other",
                ..original
            },
            Binding {
                message: b"changed",
                ..original
            },
            Binding {
                room: "!elsewhere:localhost",
                ..original
            },
        ] {
            assert_eq!(changed.claim(&mut db).await.unwrap(), Claim::Conflict);
        }
        let independent = Binding {
            account: b,
            ..original
        };
        assert_eq!(independent.claim(&mut db).await.unwrap(), Claim::First);
        store.delete_account_row(a).await.unwrap();
        assert_eq!(independent.claim(&mut db).await.unwrap(), Claim::Repeat);
        store.delete_account_row(b).await.unwrap();
    }
}
