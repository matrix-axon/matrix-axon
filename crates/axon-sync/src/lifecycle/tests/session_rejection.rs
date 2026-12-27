//! A homeserver ending an account's session (ADR 0154, issue 766), driven
//! through the real supervised task against a stub homeserver.

use std::sync::atomic::{AtomicUsize, Ordering};

use axon_core::LiveFrame;
use axon_store::{AccountAuthKind, StoredAccountSession};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::json;

use super::*;
use crate::session_rejection::SessionRejection;

/// How the stub answers a request that carries an access token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Session {
    Accepted,
    /// The device was deleted: tokens and refreshes are refused.
    Ended,
    /// The access token is refused, but the token endpoint is down, so nobody
    /// can say whether the session has ended.
    RefreshUnavailable,
    /// The token endpoint works, but the homeserver refuses what it issues.
    NewTokensRefused,
}

struct Homeserver {
    url: String,
    user_id: String,
    session: Mutex<Session>,
    /// Refuse this many requests, then follow `session`.
    refuse_next: AtomicUsize,
    /// The number in the newest tokens, `access-N` and `refresh-N`. Refreshing
    /// replaces both, and only the newest refresh token works.
    issued: AtomicUsize,
    /// Access tokens with a lower number have expired.
    oldest_access: AtomicUsize,
    /// Refuse this many refreshes, then follow `session`.
    refuse_refreshes: AtomicUsize,
    refused_refreshes: AtomicUsize,
    /// How long the answer to a refresh takes. The tokens are replaced at once.
    refresh_delay: Mutex<Duration>,
    /// Requests that carried an access token, or tried to refresh one.
    authenticated: AtomicUsize,
    synced: AtomicUsize,
}

impl Homeserver {
    fn set(&self, session: Session) {
        *self.session.lock().unwrap() = session;
    }

    /// Expire the access token, and answer the refresh that follows slowly.
    fn expire_access_token(&self, refresh_delay: Duration) {
        *self.refresh_delay.lock().unwrap() = refresh_delay;
        self.oldest_access
            .store(self.issued.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
    }

    /// Answer a refresh the way a server that rotates refresh tokens does.
    async fn refresh(&self, form: &str) -> Response {
        let current = self.issued.load(Ordering::SeqCst);
        let is_current = form
            .split('&')
            .any(|field| field == format!("refresh_token=refresh-{current}"));
        if take_one(&self.refuse_refreshes) || !is_current {
            self.refused_refreshes.fetch_add(1, Ordering::SeqCst);
            return invalid_grant();
        }
        let next = current + 1;
        self.issued.store(next, Ordering::SeqCst);
        let delay = *self.refresh_delay.lock().unwrap();
        tokio::time::sleep(delay).await;
        Json(json!({
            "access_token": format!("access-{next}"),
            "refresh_token": format!("refresh-{next}"),
            "token_type": "Bearer",
            "expires_in": 300,
        }))
        .into_response()
    }

    /// Whether the request carries an access token that has not expired.
    fn has_live_token(&self, request: &Request) -> bool {
        let number = request
            .headers()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer access-"))
            .and_then(|number| number.parse::<usize>().ok());
        number.is_none_or(|number| number >= self.oldest_access.load(Ordering::SeqCst))
    }

    fn requests(&self) -> usize {
        self.authenticated.load(Ordering::SeqCst)
    }

    async fn wait_for_syncs(&self, more: usize) {
        let target = self.synced.load(Ordering::SeqCst) + more;
        eventually("the account syncs", || async {
            self.synced.load(Ordering::SeqCst) >= target
        })
        .await;
    }

    async fn answer(State(hs): State<Arc<Homeserver>>, request: Request) -> Response {
        let path = request.uri().path().to_owned();
        let session = *hs.session.lock().unwrap();
        if path.ends_with("/client/versions") {
            return Json(json!({
                "versions": ["v1.11"],
                "unstable_features": {"org.matrix.simplified_msc3575": true},
            }))
            .into_response();
        }
        if path.ends_with("/auth_metadata") {
            let base = hs.url.trim_end_matches('/');
            return Json(json!({
                "issuer": format!("{base}/"),
                "authorization_endpoint": format!("{base}/authorize"),
                "token_endpoint": format!("{base}/token"),
                "registration_endpoint": format!("{base}/register"),
                "revocation_endpoint": format!("{base}/revoke"),
                "response_types_supported": ["code"],
                "response_modes_supported": ["query", "fragment"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
                "code_challenge_methods_supported": ["S256"],
            }))
            .into_response();
        }
        hs.authenticated.fetch_add(1, Ordering::SeqCst);
        if path == "/token" {
            return match session {
                Session::Accepted | Session::NewTokensRefused => {
                    let form = axum::body::to_bytes(request.into_body(), 64 * 1024)
                        .await
                        .unwrap();
                    hs.refresh(std::str::from_utf8(&form).unwrap()).await
                }
                Session::Ended => invalid_grant(),
                Session::RefreshUnavailable => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
        }
        if take_one(&hs.refuse_next) || session != Session::Accepted || !hs.has_live_token(&request)
        {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"errcode": "M_UNKNOWN_TOKEN", "error": "Token is not active"})),
            )
                .into_response();
        }
        if path.ends_with("/sync") {
            // A long poll, so a healthy account is not a busy one.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let pos = hs.synced.fetch_add(1, Ordering::SeqCst);
            return Json(json!({"pos": pos.to_string(), "lists": {}, "rooms": {}})).into_response();
        }
        if path.ends_with("/account/whoami") {
            return Json(json!({"user_id": hs.user_id, "device_id": "AXON"})).into_response();
        }
        Json(json!({"one_time_key_counts": {"signed_curve25519": 50}})).into_response()
    }
}

/// Use up one of the `left` refusals, if there are any.
fn take_one(left: &AtomicUsize) -> bool {
    left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
        left.checked_sub(1)
    })
    .is_ok()
}

fn invalid_grant() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": "invalid_grant"})),
    )
        .into_response()
}

/// Poll until `check` holds. Generous, because the checks normally pass well
/// inside a second and a loaded machine must not fail them.
async fn eventually<F: std::future::Future<Output = bool>>(what: &str, check: impl Fn() -> F) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !check().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

struct Fixture {
    lc: AccountLifecycle,
    hs: Arc<Homeserver>,
    account_id: Uuid,
    frames: broadcast::Receiver<LiveFrame>,
    _data_dir: tempfile::TempDir,
}

impl Fixture {
    /// An active account of the given kind, with a stored session and no sync
    /// task yet.
    async fn new(auth_kind: AccountAuthKind, session: Session) -> Self {
        let data_dir = tempfile::tempdir().unwrap();
        let lc = lifecycle_with(SyncConfig {
            data_dir: data_dir.path().to_owned(),
            store_key: Some("test-key".to_owned()),
            timeline_limit: 1,
            live_event_buffer: 256,
            ..SyncConfig::default()
        })
        .await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hs = Arc::new(Homeserver {
            url: format!("http://{}/", listener.local_addr().unwrap()),
            user_id: format!("@ended-{}:localhost", Uuid::new_v4().simple()),
            session: Mutex::new(session),
            refuse_next: AtomicUsize::new(0),
            issued: AtomicUsize::new(1),
            oldest_access: AtomicUsize::new(1),
            refuse_refreshes: AtomicUsize::new(0),
            refused_refreshes: AtomicUsize::new(0),
            refresh_delay: Mutex::new(Duration::ZERO),
            authenticated: AtomicUsize::new(0),
            synced: AtomicUsize::new(0),
        });
        let app = Router::new()
            .fallback(Homeserver::answer)
            .with_state(hs.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let account_id = lc
            .store
            .upsert_account(&hs.user_id, &hs.url)
            .await
            .unwrap()
            .account_id;
        match auth_kind {
            AccountAuthKind::Matrix => lc
                .store
                .set_account_matrix_session(account_id, "AXON", "access-1", "test-key")
                .await
                .unwrap(),
            AccountAuthKind::OAuth => lc
                .store
                .set_account_oauth_session(
                    account_id,
                    "AXON",
                    "access-1",
                    "refresh-1",
                    "client",
                    "test-key",
                )
                .await
                .unwrap(),
        };
        Self {
            frames: lc.live_tx.subscribe(),
            lc,
            hs,
            account_id,
            _data_dir: data_dir,
        }
    }

    /// Start sync, and the sign-out task the server wires in.
    async fn start(&self) {
        self.lc
            .tracker
            .spawn(self.lc.clone().sign_out_rejected_sessions());
        self.lc.supervise(self.account().await);
    }

    async fn account(&self) -> Account {
        self.lc
            .store
            .get_account(self.account_id)
            .await
            .unwrap()
            .unwrap()
    }

    fn supervised(&self) -> bool {
        self.lc.tasks.lock().unwrap().contains_key(&self.account_id)
    }

    /// The next lifecycle frame, skipping every other kind.
    async fn next_state_frame(&mut self) -> axon_core::AccountStateFrame {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match self.frames.recv().await {
                    Ok(LiveFrame::AccountStateChanged(frame)) => return frame,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(error) => panic!("live bus closed: {error}"),
                }
            }
        })
        .await
        .expect("an account state frame")
    }

    async fn assert_signed_out(&mut self) {
        eventually("the account is signed out and its sync stopped", || async {
            self.account().await.state == AccountState::Deactivated && !self.supervised()
        })
        .await;
        let account = self.account().await;
        let rejected_at = account.session_rejected_at.expect("records the reason");
        assert!(!account.verified);
        let frame = self.next_state_frame().await;
        assert_eq!(frame.account_id, self.account_id);
        assert_eq!(frame.state, "deactivated");
        assert_eq!(frame.session_rejected_at, Some(rejected_at.to_rfc3339()));

        // The point of the exercise: nothing asks the homeserver again. The
        // loop this replaces made several requests in a tenth of this time.
        let settled = self.hs.requests();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            self.hs.requests(),
            settled,
            "still sending with a dead token"
        );
        assert!(matches!(
            self.lc.manager.get_or_connect(self.account_id).await.err(),
            Some(GatewayError::AccountNotActive(_))
        ));
    }

    async fn finish(self) {
        self.lc.cancel.cancel();
        self.lc.tracker.close();
        self.lc.tracker.wait().await;
        delete_account(&self.lc.store, self.account_id).await;
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_oauth_session_ended_while_syncing_signs_the_account_out() {
    let mut fx = Fixture::new(AccountAuthKind::OAuth, Session::Accepted).await;
    fx.lc
        .store
        .set_account_verified(fx.account_id, true)
        .await
        .unwrap();
    fx.start().await;
    fx.hs.wait_for_syncs(2).await;

    fx.hs.set(Session::Ended);
    let before = fx.hs.requests();
    fx.assert_signed_out().await;
    // Not just stopped in the end: the loop never got going.
    let sent = fx.hs.requests() - before;
    assert!(sent < 60, "sent {sent} requests before giving up");
    fx.finish().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_password_session_ended_while_syncing_signs_the_account_out() {
    let mut fx = Fixture::new(AccountAuthKind::Matrix, Session::Accepted).await;
    fx.start().await;
    fx.hs.wait_for_syncs(2).await;

    fx.hs.set(Session::Ended);
    fx.assert_signed_out().await;
    fx.finish().await;
}

/// The homeserver ended the session while Axon was not running.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_session_already_ended_at_startup_signs_the_account_out() {
    for auth_kind in [AccountAuthKind::OAuth, AccountAuthKind::Matrix] {
        let mut fx = Fixture::new(auth_kind, Session::Ended).await;
        fx.start().await;
        fx.assert_signed_out().await;
        fx.finish().await;
    }
}

/// One refusal that does not repeat costs a restart, never the session.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_single_refusal_keeps_the_account_signed_in() {
    let fx = Fixture::new(AccountAuthKind::Matrix, Session::Accepted).await;
    fx.start().await;
    fx.hs.wait_for_syncs(2).await;

    fx.hs.refuse_next.store(1, Ordering::SeqCst);
    eventually("the refusal is used", || async {
        fx.hs.refuse_next.load(Ordering::SeqCst) == 0
    })
    .await;
    fx.hs.wait_for_syncs(3).await;
    let account = fx.account().await;
    assert_eq!(account.state, AccountState::Active);
    assert_eq!(account.session_rejected_at, None);
    assert!(fx.supervised());
    fx.finish().await;
}

/// A token refresh that does not get through says nothing about the session, and
/// is retried with a backoff.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_refresh_keeps_the_account_signed_in() {
    let fx = Fixture::new(AccountAuthKind::OAuth, Session::Accepted).await;
    fx.start().await;
    fx.hs.wait_for_syncs(2).await;

    fx.hs.set(Session::RefreshUnavailable);
    let before = fx.hs.requests();
    tokio::time::sleep(Duration::from_secs(4)).await;
    // The SDK's offline mode retried this without a pause, thousands of times.
    let sent = fx.hs.requests() - before;
    assert!(sent < 300, "sent {sent} requests in four seconds");
    assert_eq!(fx.account().await.state, AccountState::Active);

    fx.hs.set(Session::Accepted);
    fx.hs.wait_for_syncs(3).await;
    let account = fx.account().await;
    assert_eq!(account.state, AccountState::Active);
    assert_eq!(account.session_rejected_at, None);
    fx.finish().await;
}

/// The two servers disagree, so Axon does not decide that the session is over,
/// but it must not loop either (ADR 0154).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_homeserver_that_refuses_new_tokens_keeps_the_account_signed_in() {
    let fx = Fixture::new(AccountAuthKind::OAuth, Session::Accepted).await;
    fx.start().await;
    fx.hs.wait_for_syncs(2).await;

    fx.hs.set(Session::NewTokensRefused);
    let before = fx.hs.requests();
    tokio::time::sleep(Duration::from_secs(4)).await;
    let sent = fx.hs.requests() - before;
    assert!(sent < 300, "sent {sent} requests in four seconds");
    let account = fx.account().await;
    assert_eq!(account.state, AccountState::Active);
    assert_eq!(account.session_rejected_at, None);

    fx.hs.set(Session::Accepted);
    fx.hs.wait_for_syncs(3).await;
    fx.finish().await;
}

/// The confirmation gives up on a refresh that takes too long, but the new
/// token still has to be stored: the homeserver no longer accepts the old one.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_refresh_that_outlives_the_confirmation_keeps_the_account_signed_in() {
    let fx = Fixture::new(AccountAuthKind::OAuth, Session::Accepted).await;
    fx.start().await;
    fx.hs.wait_for_syncs(2).await;

    fx.hs.refuse_refreshes.store(1, Ordering::SeqCst);
    fx.hs.expire_access_token(Duration::from_secs(4));
    fx.hs.wait_for_syncs(3).await;
    let account = fx.account().await;
    assert_eq!(account.state, AccountState::Active);
    assert_eq!(account.session_rejected_at, None);
    assert_eq!(
        fx.hs.refused_refreshes.load(Ordering::SeqCst),
        1,
        "used a refresh token that had been replaced"
    );
    fx.finish().await;
}

/// Stopping Axon while a refresh is on its way must not lose the new token.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_refresh_in_progress_at_shutdown_is_stored() {
    let fx = Fixture::new(AccountAuthKind::OAuth, Session::Accepted).await;
    fx.start().await;
    fx.hs.wait_for_syncs(2).await;

    fx.hs.expire_access_token(Duration::from_secs(1));
    eventually("the homeserver replaces the token", || async {
        fx.hs.issued.load(Ordering::SeqCst) == 2
    })
    .await;
    fx.lc.cancel.cancel();
    fx.lc.tracker.close();
    fx.lc.tracker.wait().await;
    let stored = fx
        .lc
        .store
        .account_session(fx.account_id, "test-key")
        .await
        .unwrap()
        .unwrap();
    let StoredAccountSession::OAuth { refresh_token, .. } = stored else {
        panic!("an OAuth account keeps its kind of session");
    };
    assert_eq!(refresh_token, "refresh-2");
    fx.finish().await;
}

/// A report about a session that was replaced in the meantime does nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_late_report_does_not_sign_out_a_newer_session() {
    let fx = Fixture::new(AccountAuthKind::Matrix, Session::Accepted).await;
    fx.start().await;
    fx.hs.wait_for_syncs(1).await;
    let old_run = fx.lc.tasks.lock().unwrap()[&fx.account_id].cancel.clone();

    // Log out and back in, holding the identity lock across the race the way a
    // login does, while the report about the old session waits for it.
    fx.lc.logout(fx.account_id).await.unwrap();
    let lock = fx.lc.lock_for(&fx.hs.user_id, &fx.hs.url);
    let guard = lock.lock().await;
    let report = tokio::spawn({
        let lc = fx.lc.clone();
        let account_id = fx.account_id;
        async move {
            lc.sign_out_rejected(SessionRejection {
                account_id,
                run: old_run,
            })
            .await
        }
    });
    fx.lc
        .store
        .set_account_matrix_session(fx.account_id, "AXON2", "access-new", "test-key")
        .await
        .unwrap();
    fx.lc
        .activate_and_supervise(fx.account_id)
        .await
        .expect("reactivated");
    drop(guard);
    report
        .await
        .unwrap()
        .expect("a stale report is not an error");

    let account = fx.account().await;
    assert_eq!(account.state, AccountState::Active);
    assert_eq!(account.session_rejected_at, None);
    assert!(fx.supervised());
    fx.finish().await;
}

/// Signing in again clears the reason, and every lifecycle change is announced.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn lifecycle_changes_are_announced_and_signing_in_clears_the_reason() {
    let mut fx = Fixture::new(AccountAuthKind::Matrix, Session::Ended).await;
    fx.start().await;
    fx.assert_signed_out().await;

    fx.hs.set(Session::Accepted);
    fx.lc
        .activate_and_supervise(fx.account_id)
        .await
        .expect("reactivated");
    let frame = fx.next_state_frame().await;
    assert_eq!((frame.state, frame.session_rejected_at), ("active", None));
    assert_eq!(fx.account().await.session_rejected_at, None);

    fx.lc.logout(fx.account_id).await.unwrap();
    let frame = fx.next_state_frame().await;
    assert_eq!(
        (frame.state, frame.session_rejected_at),
        ("deactivated", None),
        "a logout is not a rejection"
    );
    assert_eq!(fx.account().await.session_rejected_at, None);

    fx.lc.delete(fx.account_id).await.unwrap();
    assert_eq!(fx.next_state_frame().await.state, "deleting");
    fx.finish().await;
}

/// A logout that fails after the account left `active` is still announced: the
/// retry finds it `deactivated` already and has nothing to say.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_logout_that_fails_part_way_is_announced() {
    let mut fx = Fixture::new(AccountAuthKind::Matrix, Session::Accepted).await;
    let name = format!("logout_fails_{}", Uuid::new_v4().simple());
    for sql in [
        format!(
            "CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN RAISE EXCEPTION 'no'; END $$"
        ),
        format!(
            "CREATE TRIGGER {name} BEFORE UPDATE OF verified ON accounts FOR EACH ROW \
             WHEN (NEW.account_id = '{}') EXECUTE FUNCTION {name}()",
            fx.account_id
        ),
    ] {
        execute(&fx.lc, &sql).await;
    }
    let failed = fx.lc.logout(fx.account_id).await;
    execute(&fx.lc, &format!("DROP FUNCTION {name}() CASCADE")).await;

    assert!(
        matches!(failed, Err(LifecycleError::Store(_))),
        "{failed:?}"
    );
    assert_eq!(fx.account().await.state, AccountState::Deactivated);
    assert_eq!(fx.next_state_frame().await.state, "deactivated");
    fx.finish().await;
}

async fn execute(lc: &AccountLifecycle, sql: &str) {
    sqlx_core::query::query(sql)
        .execute(lc.store.pool())
        .await
        .unwrap();
}
