//! Account rows: one per Matrix account this Axon process syncs.
//!
//! "One human per Axon process, N Matrix accounts inside" — every
//! account-scoped table references [`Account::account_id`]. Access and OAuth
//! refresh tokens are encrypted at rest with pgcrypto's `pgp_sym_encrypt`
//! (ADR 0008, ADR 0097); the symmetric key lives in config (`sync.store_key`)
//! and is passed in per call, never stored in the database.
//!
//! Queries use sqlx's runtime `query`/`query_as` API rather than the
//! compile-time macros (the macros require the `sqlx` umbrella we dropped — see
//! `migrations.rs` — and a database at build time). `FromRow` is implemented by
//! hand for the same reason.

use chrono::{DateTime, Utc};
use sqlx_core::row::Row;
use sqlx_postgres::{PgRow, Postgres};
use uuid::Uuid;

use crate::{Store, StoreError};

/// The Matrix authentication implementation that owns an account's session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountAuthKind {
    /// A Matrix Client-Server API access-token session.
    Matrix,
    /// A Matrix OAuth 2.0 session with refresh-token rotation.
    OAuth,
}

impl AccountAuthKind {
    /// The database representation (kept in sync with the migration `CHECK`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Matrix => "matrix",
            Self::OAuth => "oauth",
        }
    }

    fn from_db(s: &str) -> Result<Self, sqlx_core::Error> {
        match s {
            "matrix" => Ok(Self::Matrix),
            "oauth" => Ok(Self::OAuth),
            other => Err(sqlx_core::Error::ColumnDecode {
                index: "auth_kind".to_owned(),
                source: format!("unknown account auth kind {other:?}").into(),
            }),
        }
    }
}

/// A decrypted account session.
///
/// Deliberately does not implement [`Debug`] so accidental structured logging
/// cannot expose either token.
pub enum StoredAccountSession {
    /// A legacy Matrix access-token session.
    Matrix { access_token: String },
    /// An OAuth session, including the public client registration identifier.
    OAuth {
        access_token: String,
        refresh_token: String,
        client_id: String,
    },
}

/// A public OAuth client registration shared across Matrix accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixOAuthRegistration {
    /// Canonical authorization-server issuer URL.
    pub issuer_url: String,
    /// Homeserver URL through which this issuer was discovered.
    pub homeserver_url: String,
    /// Public OAuth client identifier (never a client secret).
    pub client_id: String,
    /// Fingerprint of the client metadata a dynamic registration was made
    /// with. `None` for operator-provided static registrations and for rows
    /// that predate the column; either way the metadata is unknown.
    pub metadata_hash: Option<String>,
}

/// An account's lifecycle state, kept orthogonal to verification (ADR 0022).
///
/// The sync engine and the mutations gateway connect and serve **only**
/// `Active` accounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountState {
    /// The normal state: the account syncs and can send.
    Active,
    /// A reversible pause that retains all of axon's data, reached via logout or
    /// an internal token failure. Does not sync or send; a fresh login
    /// reactivates the same row.
    Deactivated,
    /// A transient teardown breadcrumb set while a delete is in flight. A
    /// boot-time reconcile drives any row left here to completion; it is never a
    /// resting state a client observes long-term.
    Deleting,
}

impl AccountState {
    /// The on-disk / on-the-wire string form (matches the migration's `CHECK`).
    pub fn as_str(self) -> &'static str {
        match self {
            AccountState::Active => "active",
            AccountState::Deactivated => "deactivated",
            AccountState::Deleting => "deleting",
        }
    }

    /// Parse the stored string back into a state, failing as a column-decode
    /// error so an unexpected value surfaces as a read error rather than a
    /// silent default.
    fn from_db(s: &str) -> Result<Self, sqlx_core::Error> {
        match s {
            "active" => Ok(AccountState::Active),
            "deactivated" => Ok(AccountState::Deactivated),
            "deleting" => Ok(AccountState::Deleting),
            other => Err(sqlx_core::Error::ColumnDecode {
                index: "state".to_owned(),
                source: format!("unknown account state {other:?}").into(),
            }),
        }
    }
}

impl std::fmt::Display for AccountState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A Matrix account row. Encrypted tokens are deliberately absent — they are
/// only ever read back through [`Store::account_session`], which decrypts in
/// SQL, so plaintext never lingers on this struct.
#[derive(Debug, Clone)]
pub struct Account {
    /// Stable primary key, referenced by every account-scoped table.
    pub account_id: Uuid,
    /// Full Matrix user ID, e.g. `@alice:example.org`.
    pub user_id: String,
    /// Homeserver base URL.
    pub homeserver_url: String,
    /// Device ID assigned at login (or supplied with a pre-provisioned token).
    pub device_id: Option<String>,
    /// Authentication implementation that owns the persisted session.
    pub auth_kind: AccountAuthKind,
    /// Lifecycle state (ADR 0022). The sync engine connects only [`AccountState::Active`] rows.
    pub state: AccountState,
    /// Whether axon's own device is currently cross-signed (orthogonal to
    /// [`state`](Self::state)). Derived from the SDK's cross-signing state and kept
    /// fresh by the sync engine's verification watcher (ADR 0026). Starts
    /// `false` for a fresh or not-yet-synced device.
    pub verified: bool,
    /// Whether Axon's device still needs to be cross-signed after a master-key
    /// replacement (ADR 0136).
    pub own_identity_changed: bool,
    /// Whether this account excludes devices that have not been cross-signed (ADR 0136).
    pub exclude_insecure_devices: bool,
    /// Durable intent that a megolm backup enable/export is in flight (ADR 0098).
    /// Set true before `recovery().enable_backup()`; cleared only after
    /// `export_secrets` succeeds. Crash-resume uses this plus this device's
    /// `auth_data` signature to decide whether a homeserver backup version is
    /// ours to replace.
    pub backup_enable_intent: bool,
    /// When the homeserver ended this account's session (ADR 0154). Set only on
    /// a [`AccountState::Deactivated`] row that Axon signed out for that reason;
    /// `None` after an ordinary logout, and cleared when the account signs in.
    pub session_rejected_at: Option<DateTime<Utc>>,
    /// Reserved sync-position cursor; the SyncService manages its own position
    /// in its SQLite store, so this currently stays `NULL`.
    pub sync_token: Option<String>,
    /// Row creation time.
    pub created_at: DateTime<Utc>,
    /// Last update time.
    pub updated_at: DateTime<Utc>,
}

impl sqlx_core::from_row::FromRow<'_, PgRow> for Account {
    fn from_row(row: &PgRow) -> Result<Self, sqlx_core::Error> {
        let state: String = row.try_get("state")?;
        let auth_kind: String = row.try_get("auth_kind")?;
        Ok(Account {
            account_id: row.try_get("account_id")?,
            user_id: row.try_get("user_id")?,
            homeserver_url: row.try_get("homeserver_url")?,
            device_id: row.try_get("device_id")?,
            auth_kind: AccountAuthKind::from_db(&auth_kind)?,
            state: AccountState::from_db(&state)?,
            verified: row.try_get("verified")?,
            own_identity_changed: row.try_get("own_identity_changed")?,
            exclude_insecure_devices: row.try_get("exclude_insecure_devices")?,
            backup_enable_intent: row.try_get("backup_enable_intent")?,
            session_rejected_at: row.try_get("session_rejected_at")?,
            sync_token: row.try_get("sync_token")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

/// Columns selected for an [`Account`] (no encrypted token).
pub(crate) const ACCOUNT_COLUMNS: &str = "account_id, user_id, homeserver_url, device_id, \
    auth_kind, state, verified, own_identity_changed, exclude_insecure_devices, \
    backup_enable_intent, session_rejected_at, sync_token, \
    created_at, updated_at";

const ACCOUNT_VERIFICATION_DIFF: &str = "verified IS DISTINCT FROM $2 \
    OR ($3 IS NOT NULL AND (own_identity_master_key IS DISTINCT FROM $3 \
        OR (own_identity_changed AND $2)))";

/// Changes in the durable own-identity observation (ADR 0136).
#[derive(Debug)]
pub struct OwnIdentityUpdate {
    pub own_identity_changed: bool,
    pub was_identity_changed: bool,
    /// A known master key was replaced, even if the new key already signs the device.
    pub identity_replaced: bool,
}

impl Store {
    /// Insert the account for `(user_id, homeserver_url)`, or return the
    /// existing row if it is already provisioned. Idempotent, so it is safe to
    /// call on every boot.
    pub async fn upsert_account(
        &self,
        user_id: &str,
        homeserver_url: &str,
    ) -> Result<Account, StoreError> {
        let sql = format!(
            "INSERT INTO accounts (user_id, homeserver_url) VALUES ($1, $2) \
             ON CONFLICT (user_id, homeserver_url) \
             DO UPDATE SET updated_at = now() \
             RETURNING {ACCOUNT_COLUMNS}"
        );
        let account = sqlx_core::query_as::query_as::<Postgres, Account>(&sql)
            .bind(user_id)
            .bind(homeserver_url)
            .fetch_one(&self.pool)
            .await?;
        Ok(account)
    }

    /// Fetch a single account by id, or `None` if no such row exists. Used by
    /// the sync engine's client manager to cold-connect an account from just its
    /// id (e.g. when an API send arrives before sync has brought it online).
    pub async fn get_account(&self, account_id: Uuid) -> Result<Option<Account>, StoreError> {
        let sql = format!("SELECT {ACCOUNT_COLUMNS} FROM accounts WHERE account_id = $1");
        let account = sqlx_core::query_as::query_as::<Postgres, Account>(&sql)
            .bind(account_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(account)
    }

    /// The `active` accounts, oldest first — the safe default for the connect
    /// path. The sync engine iterates these to spawn one task per account, so a
    /// `deactivated` or `deleting` row is never brought online (ADR 0022).
    ///
    /// "List accounts" deliberately means "the accounts you act on", not "every
    /// row": surfacing `deactivated`/`deleting` rows (e.g. the read API showing a
    /// logged-out account, or the teardown reconcile finding `deleting` rows) is
    /// a separate, explicitly-named query added when such a caller lands — so the
    /// default can never silently include a stale row.
    pub async fn list_accounts(&self) -> Result<Vec<Account>, StoreError> {
        let sql = format!(
            "SELECT {ACCOUNT_COLUMNS} FROM accounts WHERE state = 'active' ORDER BY created_at ASC"
        );
        let accounts = sqlx_core::query_as::query_as::<Postgres, Account>(&sql)
            .fetch_all(&self.pool)
            .await?;
        Ok(accounts)
    }

    /// The client-visible accounts — `active` **and** `deactivated`, oldest
    /// first — backing the lifecycle read API (`GET /v1/accounts`). It includes
    /// logged-out (`deactivated`) accounts so a client that has lost the
    /// `account_id` can still discover one to offer re-login, but excludes the
    /// transient `deleting` teardown state (a row mid-removal is not something to
    /// act on; a by-id [`get_account`](Self::get_account) read still surfaces it).
    ///
    /// Deliberately distinct from [`list_accounts`](Self::list_accounts), which is
    /// active-only for the connect/boot path — the two callers want different
    /// slices, so neither rides on a shared "all rows" accessor (ADR 0022).
    pub async fn list_client_visible_accounts(&self) -> Result<Vec<Account>, StoreError> {
        let sql = format!(
            "SELECT {ACCOUNT_COLUMNS} FROM accounts \
             WHERE state IN ('active', 'deactivated') ORDER BY created_at ASC"
        );
        let accounts = sqlx_core::query_as::query_as::<Postgres, Account>(&sql)
            .fetch_all(&self.pool)
            .await?;
        Ok(accounts)
    }

    /// The accounts mid-teardown (`deleting`), oldest first — the explicitly-named
    /// accessor the boot reconcile uses to re-find rows a crash left in flight
    /// (ADR 0022 / 0024). Distinct from the active-only [`list_accounts`](Self::list_accounts)
    /// and the client-facing [`list_client_visible_accounts`](Self::list_client_visible_accounts),
    /// so a stale `deleting` row can never leak onto the connect or read paths.
    pub async fn list_deleting_accounts(&self) -> Result<Vec<Account>, StoreError> {
        let sql = format!(
            "SELECT {ACCOUNT_COLUMNS} FROM accounts WHERE state = 'deleting' ORDER BY created_at ASC"
        );
        let accounts = sqlx_core::query_as::query_as::<Postgres, Account>(&sql)
            .fetch_all(&self.pool)
            .await?;
        Ok(accounts)
    }

    /// Every account id, in **any** lifecycle state — the set the orphan-store-dir
    /// GC checks each `data_dir/<id>/` against (ADR 0024). Keyed off row existence,
    /// not state: a `deactivated` row is real and its dir must be kept, so GC prunes
    /// only dirs whose id matches *no* row here (the #24-safe distinction).
    pub async fn list_all_account_ids(&self) -> Result<Vec<Uuid>, StoreError> {
        let ids = sqlx_core::query::query("SELECT account_id FROM accounts")
            .try_map(|row: PgRow| row.try_get::<Uuid, _>("account_id"))
            .fetch_all(&self.pool)
            .await?;
        Ok(ids)
    }

    /// Look up an account by its Matrix user id before runtime login considers
    /// minting a new row. A Matrix id names one identity even when config and
    /// server-side discovery reach its homeserver through different base URLs.
    ///
    /// Returns the oldest active row first, then the oldest retained row in any
    /// other lifecycle state. The ordering keeps stores affected by the historical
    /// duplicate-account bug operable. Read-only — unlike
    /// [`upsert_account`](Self::upsert_account) it never inserts.
    pub async fn find_account_by_user_id(
        &self,
        user_id: &str,
    ) -> Result<Option<Account>, StoreError> {
        let sql = format!(
            "SELECT {ACCOUNT_COLUMNS} FROM accounts \
             WHERE user_id = $1 \
             ORDER BY (state = 'active') DESC, created_at ASC \
             LIMIT 1"
        );
        let account = sqlx_core::query_as::query_as::<Postgres, Account>(&sql)
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(account)
    }

    /// Move an account to a new lifecycle state (ADR 0022). The lifecycle verbs
    /// (login/logout/delete) own these transitions; clients never set `state`
    /// directly. The `updated_at` trigger maintains the timestamp. Activation
    /// clears [`Account::session_rejected_at`]: the account has a new session.
    pub async fn set_account_state(
        &self,
        account_id: Uuid,
        state: AccountState,
    ) -> Result<(), StoreError> {
        sqlx_core::query::query(
            "UPDATE accounts SET state = $2, \
                 session_rejected_at = CASE WHEN $2 = 'active' THEN NULL ELSE session_rejected_at END \
             WHERE account_id = $1",
        )
        .bind(account_id)
        .bind(state.as_str())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Sign an `active` account out because its homeserver ended the session
    /// (ADR 0154): `deactivated`, unverified, and stamped with the time, in one
    /// statement so no reader sees the state without its reason. Returns the
    /// time, or `None` if the account is not `active`.
    pub async fn reject_account_session(
        &self,
        account_id: Uuid,
    ) -> Result<Option<DateTime<Utc>>, StoreError> {
        let row = sqlx_core::query::query(
            "UPDATE accounts \
             SET state = 'deactivated', verified = false, session_rejected_at = now() \
             WHERE account_id = $1 AND state = 'active' \
             RETURNING session_rejected_at",
        )
        .bind(account_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row
            .map(|row| row.try_get("session_rejected_at"))
            .transpose()?)
    }

    /// Persist the account's MSC4153 setting without changing its session or archive.
    pub async fn set_exclude_insecure_devices(
        &self,
        account_id: Uuid,
        enabled: bool,
    ) -> Result<(), StoreError> {
        sqlx_core::query::query(
            "UPDATE accounts SET exclude_insecure_devices = $2 WHERE account_id = $1",
        )
        .bind(account_id)
        .bind(enabled)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Resume an unfinished retry from the last completed batch. The policy
    /// trigger clears the cursor when the account goes back to strict mode.
    pub async fn trust_refused_retry_cursor(
        &self,
        account_id: Uuid,
    ) -> Result<Option<i64>, StoreError> {
        Ok(
            sqlx_core::query_scalar::query_scalar::<Postgres, Option<i64>>(
                "SELECT trust_refused_retry_cursor FROM accounts WHERE account_id = $1",
            )
            .bind(account_id)
            .fetch_optional(&self.maintenance_pool)
            .await?
            .flatten(),
        )
    }

    /// Checkpoint a finished batch, or clear the cursor after the last one.
    /// The caller belongs to the supervised client run that owns this policy.
    pub async fn checkpoint_trust_refused_retry(
        &self,
        account_id: Uuid,
        previous: i64,
        next: Option<i64>,
    ) -> Result<bool, StoreError> {
        let result = sqlx_core::query::query(
            "UPDATE accounts SET trust_refused_retry_cursor = $3 \
             WHERE account_id = $1 AND trust_refused_retry_cursor = $2 \
               AND NOT exclude_insecure_devices",
        )
        .bind(account_id)
        .bind(previous)
        .bind(next)
        .execute(&self.maintenance_pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Set device verification independently of the cross-signing identity.
    /// Logout uses this to reset verification while retaining the account's
    /// identity history.
    pub async fn set_account_verified(
        &self,
        account_id: Uuid,
        verified: bool,
    ) -> Result<(), StoreError> {
        sqlx_core::query::query("UPDATE accounts SET verified = $2 WHERE account_id = $1")
            .bind(account_id)
            .bind(verified)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Read-only preflight for the periodic recheck. A positive result must
    /// be followed by a fresh observation under the lifecycle lock.
    pub async fn account_verification_needs_update(
        &self,
        account_id: Uuid,
        verified: bool,
        master_key: Option<&[u8; 32]>,
    ) -> Result<bool, StoreError> {
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM accounts \
             WHERE account_id = $1 AND state = 'active' AND ({ACCOUNT_VERIFICATION_DIFF}))"
        );
        Ok(sqlx_core::query_scalar::query_scalar(&sql)
            .bind(account_id)
            .bind(verified)
            .bind(master_key.map(|key| key.as_slice()))
            .fetch_one(&self.pool)
            .await?)
    }

    /// Record the SDK's verification state for the active device. The caller
    /// holds the per-identity lifecycle lock across the observation and write.
    /// An unavailable master key preserves the baseline and any outstanding
    /// alert. For a known key, `verified` must refer to that same identity.
    pub async fn record_account_verification(
        &self,
        account_id: Uuid,
        verified: bool,
        master_key: Option<&[u8; 32]>,
        sdk_verification_violation: bool,
    ) -> Result<Option<OwnIdentityUpdate>, StoreError> {
        // The SDK remembers a rotation of a previously trusted own identity.
        // That evidence covers the first observation after upgrade, before
        // Axon has its own master-key baseline.
        let sql = format!(
            "WITH previous AS ( \
                 SELECT own_identity_master_key, own_identity_changed, \
                        CASE WHEN $3 IS NULL THEN false \
                             WHEN own_identity_master_key IS NULL THEN $4 \
                             ELSE own_identity_master_key <> $3 END AS identity_replaced \
                 FROM accounts \
                 WHERE account_id = $1 AND state = 'active' AND ({ACCOUNT_VERIFICATION_DIFF}) \
             ) \
             UPDATE accounts AS account \
             SET verified = $2, \
                 own_identity_master_key = COALESCE($3, previous.own_identity_master_key), \
                 own_identity_changed = CASE \
                     WHEN $3 IS NOT NULL AND $2 THEN false \
                     ELSE previous.own_identity_changed OR previous.identity_replaced \
                 END \
             FROM previous \
             WHERE account.account_id = $1 AND account.state = 'active' \
             RETURNING account.own_identity_changed, \
                       previous.own_identity_changed AS was_identity_changed, \
                       previous.identity_replaced",
        );
        let update = sqlx_core::query::query(&sql)
            .bind(account_id)
            .bind(verified)
            .bind(master_key.map(|key| key.as_slice()))
            .bind(sdk_verification_violation)
            .try_map(|row: PgRow| {
                Ok(OwnIdentityUpdate {
                    own_identity_changed: row.try_get("own_identity_changed")?,
                    was_identity_changed: row.try_get("was_identity_changed")?,
                    identity_replaced: row.try_get("identity_replaced")?,
                })
            })
            .fetch_optional(&self.pool)
            .await?;
        Ok(update)
    }

    /// Set the durable megolm-backup enable/export intent (ADR 0098).
    /// `true` before `enable_backup()`; `false` only after `export_secrets`
    /// succeeds. The `updated_at` trigger maintains the timestamp.
    pub async fn set_backup_enable_intent(
        &self,
        account_id: Uuid,
        intent: bool,
    ) -> Result<(), StoreError> {
        sqlx_core::query::query(
            "UPDATE accounts SET backup_enable_intent = $2 WHERE account_id = $1",
        )
        .bind(account_id)
        .bind(intent)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Hard-delete the account row. The FK cascades (`ON DELETE CASCADE` on
    /// `events`, `room_state`, `account_data`, and the event crypto siblings)
    /// remove remaining metadata after committed event/state batches. Idempotent:
    /// deleting an already-gone row affects zero rows and is not an error.
    ///
    /// This is the **last** step of the account-delete teardown (in `axon-sync`) —
    /// the row is the durable key a boot reconcile uses to re-find external
    /// resources, so file-backed cleanup (SDK store dir, and later the media cache)
    /// runs first and the row is dropped only once it has (ADR 0024).
    ///
    /// The **search index** is handled differently: its purge obligation is
    /// appended to `search_outbox` in each event batch and the final delete, so
    /// it commits atomically and — crucially — *outlives* the row (the outbox has
    /// no FK to `accounts`). The indexer drains it whether or not search is
    /// currently enabled, so an account deleted while search is off, or a crash
    /// before the purge commits to Tantivy, still converges on the next enabled
    /// boot (ADR 0039). Retrying interrupted teardown may append more sentinels;
    /// they are idempotent index operations. Once the account row is gone, a
    /// re-run appends nothing. Event crypto siblings cascade with each bounded
    /// event batch; the final maintenance statement cascades room metadata.
    pub async fn delete_account_row(&self, account_id: Uuid) -> Result<(), StoreError> {
        // Teardown has already persisted `deleting` and stopped ingestion.
        // Progress survives a crash: the account breadcrumb stays until the final
        // cascade, while each event batch atomically enqueues an index purge.
        self.delete_event_batches(account_id, None, None).await?;
        self.delete_state_batches(account_id, None, None).await?;
        sqlx_core::query::query(
            "WITH d AS ( \
               DELETE FROM accounts WHERE account_id = $1 RETURNING account_id \
             ) \
             INSERT INTO search_outbox (account_id, event_id) \
             SELECT account_id, '' FROM d",
        )
        .bind(account_id)
        .execute(&self.maintenance_pool)
        .await?;
        Ok(())
    }

    /// Persist a fresh Matrix device session and clear the previous device's
    /// policy opt-in and any prior OAuth state in the same write.
    /// The plaintext token is bound as a parameter and never logged.
    pub async fn set_account_matrix_session(
        &self,
        account_id: Uuid,
        device_id: &str,
        access_token: &str,
        key: &str,
    ) -> Result<(), StoreError> {
        sqlx_core::query::query(
            "UPDATE accounts \
             SET device_id = $2, \
                 auth_kind = 'matrix', \
                 exclude_insecure_devices = false, \
                 access_token_encrypted = pgp_sym_encrypt($3, $4), \
                 oauth_refresh_token_encrypted = NULL, \
                 oauth_client_id = NULL \
             WHERE account_id = $1",
        )
        .bind(account_id)
        .bind(device_id)
        .bind(access_token)
        .bind(key)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Persist a complete Matrix OAuth session in one atomic database update.
    /// Both tokens are encrypted with `key`; no token is logged or stored in a
    /// struct that implements [`Debug`].
    pub async fn set_account_oauth_session(
        &self,
        account_id: Uuid,
        device_id: &str,
        access_token: &str,
        refresh_token: &str,
        client_id: &str,
        key: &str,
    ) -> Result<(), StoreError> {
        let result = sqlx_core::query::query(
            "UPDATE accounts \
             SET device_id = $2, \
                 auth_kind = 'oauth', \
                 access_token_encrypted = pgp_sym_encrypt($3, $6), \
                 oauth_refresh_token_encrypted = pgp_sym_encrypt($4, $6), \
                 oauth_client_id = $5 \
             WHERE account_id = $1",
        )
        .bind(account_id)
        .bind(device_id)
        .bind(access_token)
        .bind(refresh_token)
        .bind(client_id)
        .bind(key)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::InvalidAccountSession(
                "account disappeared while storing OAuth session".to_owned(),
            ));
        }
        Ok(())
    }

    /// Atomically persist a rotated OAuth token pair and client ID.
    ///
    /// The authentication-kind predicate prevents a late refresh write from
    /// replacing a session that a concurrent lifecycle operation changed back
    /// to legacy Matrix authentication.
    pub async fn update_account_oauth_session(
        &self,
        account_id: Uuid,
        access_token: &str,
        refresh_token: &str,
        client_id: &str,
        key: &str,
    ) -> Result<(), StoreError> {
        let result = sqlx_core::query::query(
            "UPDATE accounts \
             SET access_token_encrypted = pgp_sym_encrypt($2, $5), \
                 oauth_refresh_token_encrypted = pgp_sym_encrypt($3, $5), \
                 oauth_client_id = $4 \
             WHERE account_id = $1 AND auth_kind = 'oauth'",
        )
        .bind(account_id)
        .bind(access_token)
        .bind(refresh_token)
        .bind(client_id)
        .bind(key)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::OAuthSessionNotCurrent);
        }
        Ok(())
    }

    /// Decrypt and return the stored session, or `None` before first login.
    /// Decryption happens in SQL via `pgp_sym_decrypt`; ciphertext never leaves
    /// Postgres and inconsistent session shapes fail closed.
    pub async fn account_session(
        &self,
        account_id: Uuid,
        key: &str,
    ) -> Result<Option<StoredAccountSession>, StoreError> {
        let row = sqlx_core::query::query(
            "SELECT auth_kind, \
                    pgp_sym_decrypt(access_token_encrypted, $2) AS access_token, \
                    pgp_sym_decrypt(oauth_refresh_token_encrypted, $2) AS refresh_token, \
                    oauth_client_id \
             FROM accounts WHERE account_id = $1",
        )
        .bind(account_id)
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else { return Ok(None) };
        let auth_kind = AccountAuthKind::from_db(row.try_get("auth_kind")?)?;
        let access_token: Option<String> = row.try_get("access_token")?;
        let refresh_token: Option<String> = row.try_get("refresh_token")?;
        let client_id: Option<String> = row.try_get("oauth_client_id")?;

        match (auth_kind, access_token, refresh_token, client_id) {
            (AccountAuthKind::Matrix, None, None, None) => Ok(None),
            (AccountAuthKind::Matrix, Some(access_token), None, None) => {
                Ok(Some(StoredAccountSession::Matrix { access_token }))
            }
            (AccountAuthKind::OAuth, Some(access_token), Some(refresh_token), Some(client_id)) => {
                Ok(Some(StoredAccountSession::OAuth {
                    access_token,
                    refresh_token,
                    client_id,
                }))
            }
            _ => Err(StoreError::InvalidAccountSession(
                "stored account session has an inconsistent shape".to_owned(),
            )),
        }
    }

    /// Find a persisted public OAuth client registration by canonical issuer.
    pub async fn matrix_oauth_registration(
        &self,
        issuer_url: &str,
    ) -> Result<Option<MatrixOAuthRegistration>, StoreError> {
        let row = sqlx_core::query::query(
            "SELECT issuer_url, homeserver_url, client_id, metadata_hash \
             FROM matrix_oauth_registrations WHERE issuer_url = $1",
        )
        .bind(issuer_url)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| MatrixOAuthRegistration {
            issuer_url: row.get("issuer_url"),
            homeserver_url: row.get("homeserver_url"),
            client_id: row.get("client_id"),
            metadata_hash: row.get("metadata_hash"),
        }))
    }

    /// Insert or replace a public OAuth client registration for an issuer.
    pub async fn upsert_matrix_oauth_registration(
        &self,
        registration: &MatrixOAuthRegistration,
    ) -> Result<(), StoreError> {
        sqlx_core::query::query(
            "INSERT INTO matrix_oauth_registrations \
                 (issuer_url, homeserver_url, client_id, metadata_hash) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (issuer_url) DO UPDATE \
             SET homeserver_url = EXCLUDED.homeserver_url, \
                 client_id = EXCLUDED.client_id, \
                 metadata_hash = EXCLUDED.metadata_hash",
        )
        .bind(&registration.issuer_url)
        .bind(&registration.homeserver_url)
        .bind(&registration.client_id)
        .bind(&registration.metadata_hash)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Update the reserved sync-position cursor. Currently unused (the
    /// SyncService owns its position) but kept for a future sync model that
    /// manages its own cursor.
    pub async fn update_sync_token(
        &self,
        account_id: Uuid,
        sync_token: &str,
    ) -> Result<(), StoreError> {
        sqlx_core::query::query("UPDATE accounts SET sync_token = $2 WHERE account_id = $1")
            .bind(account_id)
            .bind(sync_token)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
    /// Shared account/room event deletion. Fixed-size committed batches release
    /// row locks and pool slots between attempts; every partial deletion carries
    /// an atomic index obligation. Account teardown enqueues its purge sentinel;
    /// room cleanup enqueues deleted event IDs so a later rejoin is preserved.
    /// Each room batch also atomically invalidates its backfill cursor if it
    /// deletes history; a no-op retry preserves the current cursor.
    pub(crate) async fn delete_event_batches(
        &self,
        account_id: Uuid,
        room_id: Option<&str>,
        through_event_id: Option<i64>,
    ) -> Result<(), StoreError> {
        loop {
            let count: i64 = sqlx_core::query_scalar::query_scalar(
                "WITH deleted AS ( \
                    DELETE FROM events WHERE id IN ( \
                        SELECT id FROM events WHERE account_id = $1 \
                        AND ($2::text IS NULL OR room_id = $2) \
                        AND ($3::bigint IS NULL OR id <= $3) LIMIT 1000 \
                    ) RETURNING event_id \
                 ), obligation AS ( \
                    INSERT INTO search_outbox (account_id, event_id) \
                    SELECT DISTINCT $1, CASE WHEN $2::text IS NULL THEN '' ELSE event_id END FROM deleted \
                 ), reset_backfill AS ( \
                    DELETE FROM room_backfill WHERE account_id = $1 AND room_id = $2 \
                    AND EXISTS (SELECT 1 FROM deleted) \
                 ) SELECT count(*) FROM deleted",
            )
            .bind(account_id)
            .bind(room_id)
            .bind(through_event_id)
            .fetch_one(&self.maintenance_pool)
            .await?;
            if count < 1000 {
                return Ok(());
            }
        }
    }
    pub(crate) async fn delete_state_batches(
        &self,
        account_id: Uuid,
        room_id: Option<&str>,
        through_event_id: Option<i64>,
    ) -> Result<(), StoreError> {
        // Linked reads have no event row. Only account teardown retires
        // replay history, in the same bounded batches as the other metadata.
        let tables: &[&str] = if room_id.is_some() {
            &["room_state", "account_data"]
        } else {
            &["room_state", "account_data", "megolm_replay"]
        };
        for table in tables {
            let filter = if room_id.is_some() {
                " AND room_id = $2 AND NOT preserve_room_after_purge($1, $2, $3)"
            } else {
                ""
            };
            let sql = format!(
                "DELETE FROM {table} WHERE ctid IN (SELECT ctid FROM {table} \
                 WHERE account_id = $1{filter} LIMIT 1000)"
            );
            loop {
                let mut query = sqlx_core::query::query(&sql).bind(account_id);
                if let Some(room_id) = room_id {
                    query = query.bind(room_id).bind(through_event_id);
                }
                let result = query.execute(&self.maintenance_pool).await?;
                if result.rows_affected() < 1000 {
                    break;
                }
            }
        }
        Ok(())
    }
}
