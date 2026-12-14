//! ADR 0147. One durable namespace for all successful Megolm decryptions.
//! Never claim an unverified header. The session, index and message bytes must
//! all come from the very decryption whose plaintext the caller will release.

use sha2::{Digest, Sha256};
use sqlx_core::{query::query, query_scalar::query_scalar};
use sqlx_postgres::PgConnection;

use crate::{Store, StoreError};

#[cfg(any(test, feature = "bridge-spike"))]
mod bridge;
#[cfg(any(test, feature = "bridge-spike"))]
pub use bridge::{Admission, BridgeMessage, Destination};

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
pub enum Claim {
    First,
    Repeat,
    Conflict,
    Inactive,
}

/// No bridge-specific identifiers in either key. A change of configuration
/// cannot create a new namespace for an already used Megolm index.
#[derive(Clone, Copy)]
pub struct Binding<'a> {
    pub account: uuid::Uuid,
    pub session_id: &'a str,
    pub index: u32,
    pub event_id: &'a str,
    pub room: &'a str,
    pub sender: &'a str,
    pub timestamp: i64,
    pub message: &'a [u8],
}

/// Fingerprints only. Compute these before taking any database locks.
pub struct ReplayKey {
    account: uuid::Uuid,
    session: [u8; 32],
    index: i64,
    event: [u8; 32],
    binding: [u8; 32],
}

impl Binding<'_> {
    pub fn prepare(self) -> ReplayKey {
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
        ReplayKey {
            account,
            session,
            index,
            event,
            binding,
        }
    }
}

impl Store {
    /// Reserve a binding before SDK verification processing, cache insertion
    /// or dispatch. A crash after this commit leaves an admissible exact repeat.
    pub async fn claim_megolm(
        &self,
        key: &ReplayKey,
        recipient: &str,
        device: &str,
    ) -> Result<Claim, StoreError> {
        let mut db = self.pool.acquire().await?;
        key.claim(&mut db, recipient, device).await
    }
}

impl ReplayKey {
    async fn claim(
        &self,
        db: &mut PgConnection,
        recipient: &str,
        device: &str,
    ) -> Result<Claim, StoreError> {
        let Self {
            account,
            session,
            index,
            event,
            binding,
        } = self;
        // Keep the account lock inside the reservation. Extending FOR SHARE
        // over a timeline INSERT would deadlock concurrent events when the
        // events_total trigger upgrades that lock in different rooms.
        let inserted = query(
            "INSERT INTO megolm_replay (account_id, session_hash, message_index, event_hash, binding) \
             SELECT account_id,$2,$3,$4,$5 FROM accounts \
             WHERE account_id=$1 AND state='active' AND user_id=$6 AND device_id=$7 \
             FOR SHARE ON CONFLICT DO NOTHING",
        )
        .bind(account)
        .bind(session.as_slice())
        .bind(index)
        .bind(event.as_slice())
        .bind(binding.as_slice())
        .bind(recipient)
        .bind(device)
        .execute(&mut *db)
        .await?;
        if inserted.rows_affected() == 1 {
            return Ok(Claim::First);
        }
        // A concurrent winner can be invisible to the INSERT's snapshot.
        // Require one row matching BOTH unique constraints and all evidence.
        let exact: Option<bool> = query_scalar(
            "SELECT EXISTS (SELECT 1 FROM megolm_replay WHERE account_id=$1 \
             AND session_hash=$2 AND message_index=$3 AND event_hash=$4 AND binding=$5) \
             FROM accounts WHERE account_id=$1 AND state='active' AND user_id=$6 AND device_id=$7 FOR SHARE",
        )
        .bind(account)
        .bind(session.as_slice())
        .bind(index)
        .bind(event.as_slice())
        .bind(binding.as_slice())
        .bind(recipient)
        .bind(device)
        .fetch_optional(db)
        .await?;
        Ok(match exact {
            Some(true) => Claim::Repeat,
            Some(false) => Claim::Conflict,
            None => Claim::Inactive,
        })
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
        let user = store.get_account(a).await.unwrap().unwrap().user_id;
        let other = store.get_account(b).await.unwrap().unwrap().user_id;
        query("UPDATE accounts SET device_id='DEV' WHERE account_id IN ($1,$2)")
            .bind(a)
            .bind(b)
            .execute(store.pool())
            .await
            .unwrap();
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
            assert_eq!(
                winner
                    .prepare()
                    .claim(&mut first, &user, "DEV")
                    .await
                    .unwrap(),
                Claim::First
            );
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
            let contender = contender.prepare();
            let (_, result) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(release, contender.claim(&mut second, &user, "DEV"))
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
            assert_eq!(
                changed
                    .prepare()
                    .claim(&mut db, &user, "DEV")
                    .await
                    .unwrap(),
                Claim::Conflict
            );
        }
        for (name, device) in [(&user, "STALE"), (&other, "DEV")] {
            assert_eq!(
                original
                    .prepare()
                    .claim(&mut db, name, device)
                    .await
                    .unwrap(),
                Claim::Inactive
            );
        }
        let independent = Binding {
            account: b,
            ..original
        };
        assert_eq!(
            independent
                .prepare()
                .claim(&mut db, &other, "DEV")
                .await
                .unwrap(),
            Claim::First
        );
        store.delete_account_row(a).await.unwrap();
        assert_eq!(
            independent
                .prepare()
                .claim(&mut db, &other, "DEV")
                .await
                .unwrap(),
            Claim::Repeat
        );
        store.delete_account_row(b).await.unwrap();
    }
}
