use std::time::{Duration, Instant};

use ruma::OwnedUserId;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::api::{
    AccountDto, AccountState, BackupAction, DeviceListDto, EnableBackupResponse, FlowDto,
    RecoverResponse, VerificationFrameDto, HTTP_REQUEST_TIMEOUT,
};

use super::{
    device_picker_rows, AccountSelection, App, DevicePicker, DevicePickerPhase, Mode, PopupKind,
    RecoveryOrigin, RoomKey, Status, VerificationDirection, VerificationFlow, VerificationStage,
    DEVICE_PICKER_CHECKING_SELF, DEVICE_PICKER_EMPTY, DEVICE_PICKER_FAILED, DEVICE_PICKER_LOADING,
    DEVICE_PICKER_REFRESHING, DEVICE_PICKER_UNKNOWN_SELF, VERIFICATION_IN_PROGRESS,
    VERIFICATION_NOT_RUNNING,
};

pub(super) enum LogoutResolution {
    Match(AccountDto),
    Ambiguous(Vec<String>),
    Missing,
}

pub(super) enum DeleteResolution {
    Match(AccountDto),
    Ambiguous(Vec<String>),
    Missing,
}

pub(super) enum RecoverResolution {
    Match(AccountDto),
    Ambiguous(Vec<String>),
    Missing,
}

/// Last completed recovery attempt for one account in this TUI session.
/// Contains only the displayed result, never the submitted recovery key.
pub(crate) struct RecoveryResult {
    pub(crate) completed_at: chrono::DateTime<chrono::Utc>,
    pub(crate) summary: String,
}

/// Result of a login/logout request run off the event loop. The slow network
/// call happens in a spawned task; this is what it sends back for the main loop
/// to apply (refresh + status) without ever blocking redraws.
pub(crate) enum LifecycleOutcome {
    Login {
        /// The full Matrix ID that was attempted, for failure messaging.
        username: String,
        /// `account_id`s that were already `active` before the attempt, so the
        /// handler can tell a real (re)login from a no-op on an active account.
        prior_account_ids: Vec<Uuid>,
        result: Result<AccountDto, String>,
    },
    /// Account list fetched off-loop as the first phase of logout; the main
    /// loop resolves the target and dispatches to confirm/perform from here.
    LogoutReady {
        target: Option<String>,
        result: Result<Vec<AccountDto>, String>,
    },
    Logout {
        /// The Matrix ID being logged out, for failure messaging.
        user_id: String,
        result: Result<AccountDto, String>,
    },
    RecoverReady {
        target: Option<String>,
        result: Result<Vec<AccountDto>, String>,
    },
    Recover {
        account_id: Uuid,
        user_id: String,
        result: Result<RecoverResponse, String>,
    },
    BackupEnableReady {
        target: Option<String>,
        result: Result<Vec<AccountDto>, String>,
    },
    BackupEnable {
        user_id: String,
        result: Result<EnableBackupResponse, String>,
    },
    /// Account list fetched off-loop as the first phase of delete; the main
    /// loop resolves the target and dispatches to confirm/perform from here.
    DeleteReady {
        target: Option<String>,
        result: Result<Vec<AccountDto>, String>,
    },
    Delete {
        /// The Matrix ID being deleted, for failure messaging.
        user_id: String,
        result: Result<(), String>,
    },
    /// Result of an optimistic send — used to swap the temp ID for the real
    /// one on success or mark the echo as failed without a blocking await.
    MessageSent {
        key: super::RoomKey,
        temp_id: String,
        result: Result<String, String>,
    },
    /// Result of a `/send` media upload + send-media call. Unlike
    /// `MessageSent`, there is no optimistic local echo to reconcile — the
    /// real event arrives over `/v1/ws` like any other mutation.
    MediaSent {
        key: super::RoomKey,
        result: Result<String, String>,
        /// The send's identity and `txn_id`, when `send-media` was called
        /// with one, so a failed send can be repeated without posting twice.
        retry: Option<super::media_send::MediaSendRetry>,
        /// The `/send` as typed, put back when it fails.
        request: super::media_send::MediaSendRequest,
    },
    /// Result of an outgoing `POST …/verify`: the new flow's id, or an error to
    /// surface in the modal (ADR 0028).
    VerifyStarted {
        account_id: Uuid,
        result: Result<String, String>,
    },
    /// Result of `POST …/verify/{flow_id}/accept`.
    VerifyAccepted {
        account_id: Uuid,
        flow_id: String,
        result: Result<(), VerifyAcceptError>,
    },
    /// Result of `POST …/verify/{flow_id}/confirm`. Errors (e.g. a 409 from a
    /// concurrent logout) surface verbatim in the modal.
    VerifyConfirmed {
        account_id: Uuid,
        flow_id: String,
        result: Result<(), String>,
    },
    /// Result of `POST …/verify/{flow_id}/cancel`. Best-effort: errors are shown
    /// only in the status line, since the modal is already closing.
    VerifyCancelled {
        account_id: Uuid,
        flow_id: String,
        result: Result<(), String>,
    },
    /// Result of a read-on-reconnect `GET …/verify/{flow_id}` (ADR 0028 §3). A
    /// 404 is an implicit server-side cancellation.
    VerifyResynced {
        account_id: Uuid,
        flow_id: String,
        result: Result<FlowDto, VerifyResyncError>,
    },
    /// Result of a `GET …/verify` issued on reconnect to discover a request that
    /// arrived while disconnected (ADR 0028 §3). Errors are non-fatal.
    VerifyDiscovered {
        account_id: Uuid,
        result: Result<Vec<FlowDto>, String>,
    },
    /// Optional homeserver display name for `/whoami`, fetched off the event
    /// loop. Applied only while the status line still matches `provisional`, so
    /// a later command is not overwritten by a slow devices GET.
    WhoamiDevice {
        provisional: String,
        enriched: String,
    },
    /// Result of `GET …/devices` for the SAS device picker. Applied only while
    /// that picker is still open for the same account and generation.
    DevicesListed {
        account_id: Uuid,
        generation: u64,
        result: Result<DeviceListDto, String>,
    },
    /// Result of `GET /v1/accounts` while the device picker is waiting to learn
    /// this session's Matrix device id. Applied only for that same generation.
    DevicePickerAccounts {
        account_id: Uuid,
        generation: u64,
        result: Result<Vec<AccountDto>, String>,
    },
}

/// Failure modes of accepting a request.
pub(crate) enum VerifyAcceptError {
    /// The server refused: the flow has ended, or another device accepted it.
    Refused(String),
    /// Anything else, so the request may still wait for the user, or be accepted
    /// after all. `flow` is what the server said when asked again.
    Unsettled {
        error: String,
        flow: Option<Box<FlowDto>>,
    },
}

/// Failure modes of a verification resync. A 404 is treated as an implicit
/// cancellation (ADR 0028 §3); other errors are transient and leave the modal up.
pub(crate) enum VerifyResyncError {
    NotFound,
    Other(String),
}

/// Result of launching an outgoing SAS flow.
#[derive(Clone, Copy, PartialEq, Eq)]
#[must_use]
enum OutgoingVerification {
    Started,
    /// No lifecycle sender. Unit tests omit it; production installs one
    /// before the loop. That is not a user-visible failure.
    NotRunning,
}

/// A picker whose device or account GET should still answer.
///
/// Compared with `<` so `r` at the bound can replace a request that never
/// reported back. `refreshing` covers a ready-list refresh and an account
/// read for an unknown device id. The bound is a stand-in for "the task
/// finished"; the HTTP client applies its own timeout inside `read_request`.
fn device_list_load_is_in_flight(picker: &DevicePicker) -> bool {
    let waiting = picker.refreshing || matches!(picker.phase, DevicePickerPhase::Loading);
    waiting && picker.loading_since.elapsed() < HTTP_REQUEST_TIMEOUT + Duration::from_secs(1)
}

impl App {
    /// Install a fetched account list. Split out from the fetch so startup can
    /// read the accounts off the event loop and apply them here (#189).
    pub(crate) fn apply_account_refresh(&mut self, accounts: Vec<AccountDto>) {
        self.set_accounts(accounts);
        // Apply the CLI --account-id flag once, before user interaction
        if self.accounts.selected == AccountSelection::All {
            if let Some(filter_id) = self.account_filter {
                if let Some(idx) = self
                    .accounts
                    .accounts
                    .iter()
                    .position(|a| a.account_id == filter_id)
                {
                    self.accounts.selected = AccountSelection::Account(idx);
                }
            }
        }
    }

    pub(super) async fn start_login(
        &mut self,
        username: Option<String>,
        password: Option<String>,
        homeserver: Option<String>,
    ) {
        if self.reject_if_lifecycle_busy() {
            return;
        }
        let Some(raw_username) = username else {
            self.clear_lifecycle_input();
            self.mode = Mode::LoginUsername;
            self.status = LOGIN_USERNAME_PROMPT.into();
            return;
        };
        let username = match normalize_matrix_user_id(&raw_username) {
            Ok(username) => username,
            Err(message) => {
                self.input.buffer = raw_username;
                self.move_cursor_to_end();
                self.mode = Mode::LoginUsername;
                self.status = message.into();
                return;
            }
        };
        // A homeserver only ever rides along the inline third token, which the
        // parser allows only when a password is also present, so it is always
        // `None` on the prompt-for-password path below.
        let homeserver = homeserver.map(|value| normalize_homeserver_url(&value));
        let Some(password) = password else {
            self.clear_lifecycle_input();
            self.mode = Mode::LoginPassword {
                username,
                homeserver,
            };
            self.status = "Password: input is hidden; Enter submits, Esc cancels".into();
            return;
        };
        self.perform_login(username, password, homeserver);
    }

    pub(crate) async fn submit_login_username(&mut self) {
        let raw = self.take_input_for_submit();
        // The username step accepts an optional homeserver after the Matrix ID
        // (both single tokens, so there is no ambiguity). This is how a user with
        // a space-bearing password — which must go through the hidden prompt —
        // still pins a homeserver.
        let mut tokens = raw.split_whitespace();
        let raw_username = tokens.next().unwrap_or_default().to_owned();
        let homeserver = tokens.next().map(str::to_owned);
        let extra = tokens.next().is_some();
        let restore = |app: &mut Self, message: &str| {
            app.input.buffer = raw.clone();
            app.move_cursor_to_end();
            app.status = message.into();
        };
        if extra {
            restore(
                self,
                "enter at most a Matrix ID and a homeserver, e.g. @user:example.com hs.example.com",
            );
            return;
        }
        let username = match normalize_matrix_user_id(&raw_username) {
            Ok(username) => username,
            Err(message) => {
                restore(self, &message);
                return;
            }
        };
        let homeserver = homeserver.map(|value| normalize_homeserver_url(&value));
        self.mode = Mode::LoginPassword {
            username,
            homeserver,
        };
        self.status = "Password: input is hidden; Enter submits, Esc cancels".into();
    }

    pub(crate) async fn submit_login_password(
        &mut self,
        username: String,
        homeserver: Option<String>,
    ) {
        let password = self.take_input_for_submit();
        if password.is_empty() {
            self.status = "password cannot be empty".into();
            return;
        }
        self.perform_login(username, password, homeserver);
    }

    pub(crate) fn submit_recovery_key(&mut self, account: AccountDto, origin: RecoveryOrigin) {
        let recovery_key = self.take_input_for_submit();
        if origin == RecoveryOrigin::BackupEnable {
            let recovery_key = recovery_key.trim();
            let recovery_key = (!recovery_key.is_empty()).then(|| recovery_key.to_owned());
            self.perform_enable_backup(account, recovery_key);
            return;
        }
        if recovery_key.trim().is_empty() {
            self.mode = Mode::Compose;
            self.status = Status::from(match origin {
                RecoveryOrigin::PostLogin => {
                    format!("recovery skipped for {}", account.user_id)
                }
                RecoveryOrigin::Command => {
                    format!("recovery cancelled for {}", account.user_id)
                }
                RecoveryOrigin::BackupEnable => {
                    format!("backup enable cancelled for {}", account.user_id)
                }
            });
            return;
        }
        self.perform_recover(account, recovery_key);
    }

    /// Kick off a login without blocking the event loop: the login round-trip
    /// runs in a spawned task (which owns and then drops the password), and its
    /// outcome arrives via [`LifecycleOutcome`]. `homeserver` is an optional base
    /// URL override; when `None`, Axon resolves the homeserver from the Matrix ID.
    fn perform_login(&mut self, username: String, password: String, homeserver: Option<String>) {
        self.clear_lifecycle_input();
        self.mode = Mode::Compose;
        let Some(tx) = self.lifecycle_tx.clone() else {
            return;
        };
        let prior_account_ids = self.active_account_ids();
        self.status = Status::from(format!("logging in {username}…"));
        self.lifecycle_busy = true;
        let client = self.client.clone();
        tokio::spawn(async move {
            let result = client
                .login(&username, &password, homeserver.as_deref())
                .await
                .map_err(|err| err.to_string());
            let _ = tx.send(LifecycleOutcome::Login {
                username,
                prior_account_ids,
                result,
            });
        });
    }

    pub(super) fn start_logout(&mut self, target: Option<String>) {
        if self.reject_if_lifecycle_busy() {
            return;
        }
        let Some(tx) = self.lifecycle_tx.clone() else {
            return;
        };
        self.status = Status::from(match &target {
            Some(t) if !t.is_empty() => format!("logging out {t}…"),
            _ => "logging out…".to_owned(),
        });
        self.lifecycle_busy = true;
        let client = self.client.clone();
        tokio::spawn(async move {
            let result = client.list_accounts().await.map_err(|err| err.to_string());
            let _ = tx.send(LifecycleOutcome::LogoutReady { target, result });
        });
    }

    pub(super) fn start_recover(&mut self, target: Option<String>) {
        if self.reject_if_lifecycle_busy() {
            return;
        }
        let Some(tx) = self.lifecycle_tx.clone() else {
            return;
        };
        self.status = Status::from(match &target {
            Some(t) if !t.is_empty() => format!("preparing recovery for {t}…"),
            _ => "preparing recovery…".to_owned(),
        });
        self.lifecycle_busy = true;
        let client = self.client.clone();
        tokio::spawn(async move {
            let result = client.list_accounts().await.map_err(|err| err.to_string());
            let _ = tx.send(LifecycleOutcome::RecoverReady { target, result });
        });
    }

    pub(super) fn start_backup_enable(&mut self, target: Option<String>) {
        if self.reject_if_lifecycle_busy() {
            return;
        }
        let Some(tx) = self.lifecycle_tx.clone() else {
            return;
        };
        self.status = Status::from(match &target {
            Some(t) if !t.is_empty() => format!("preparing backup enable for {t}…"),
            _ => "preparing backup enable…".to_owned(),
        });
        self.lifecycle_busy = true;
        let client = self.client.clone();
        tokio::spawn(async move {
            let result = client.list_accounts().await.map_err(|err| err.to_string());
            let _ = tx.send(LifecycleOutcome::BackupEnableReady { target, result });
        });
    }

    fn request_recovery(&mut self, account: AccountDto, origin: RecoveryOrigin) {
        self.clear_lifecycle_input();
        self.status = Status::from(match origin {
            RecoveryOrigin::PostLogin | RecoveryOrigin::Command => format!(
                "Recovery key for {}: input is hidden; Enter submits, empty Enter or Esc skips",
                account.user_id
            ),
            RecoveryOrigin::BackupEnable => format!(
                "Recovery key for {}: input is hidden; Enter submits, empty Enter kicks upload \
                 only, Esc cancels",
                account.user_id
            ),
        });
        self.mode = Mode::RecoveryKey { account, origin };
    }

    fn perform_recover(&mut self, account: AccountDto, recovery_key: String) {
        let user_id = account.user_id.clone();
        let recovery_key = Zeroizing::new(recovery_key);
        let Some(tx) = self.lifecycle_tx.clone() else {
            self.clear_lifecycle_input();
            self.mode = Mode::Compose;
            return;
        };
        self.clear_lifecycle_input();
        self.mode = Mode::Compose;
        self.status = Status::from(format!(
            "recovering {user_id}: importing 4S, setting up backup, and retrying stored-message decryption…"
        ));
        self.lifecycle_busy = true;
        let client = self.client.clone();
        let account_id = account.account_id;
        tokio::spawn(async move {
            let result = client
                .recover(account_id, &recovery_key)
                .await
                .map_err(|err| err.to_string());
            let _ = tx.send(LifecycleOutcome::Recover {
                account_id,
                user_id,
                result,
            });
        });
    }

    fn perform_enable_backup(&mut self, account: AccountDto, recovery_key: Option<String>) {
        let user_id = account.user_id.clone();
        let recovery_key = recovery_key.map(Zeroizing::new);
        self.clear_lifecycle_input();
        self.mode = Mode::Compose;
        self.status = Status::from(format!("enabling megolm backup for {user_id}…"));
        let Some(tx) = self.lifecycle_tx.clone() else {
            return;
        };
        self.lifecycle_busy = true;
        let client = self.client.clone();
        let account_id = account.account_id;
        tokio::spawn(async move {
            let result = client
                .enable_backup(account_id, recovery_key.as_ref().map(|key| key.as_str()))
                .await
                .map_err(|err| err.to_string());
            let _ = tx.send(LifecycleOutcome::BackupEnable { user_id, result });
        });
    }

    /// Resolve the account a verification flow should run against, mirroring the
    /// send-side targeting: the active filter when set, otherwise the sole active
    /// account — refusing when the filter is "all" with several active accounts
    /// (ADR 0028 §1).
    fn resolve_verification_account(&self) -> Result<Uuid, String> {
        if let Some(id) = self.active_account_filter() {
            return Ok(id);
        }
        let active = self.active_account_ids();
        match active.len() {
            0 => Err("no active account to verify".to_owned()),
            1 => Ok(active[0]),
            _ => Err(
                "select an account first: the filter is \"all\" and several accounts are active"
                    .to_owned(),
            ),
        }
    }

    /// Start an outgoing SAS flow against a pasted device id (self-verification,
    /// ADR 0028 §1) or a `@user:server` (cross-user verification, ADR 0040).
    /// With no target, open the device picker instead of requiring a pasted id.
    /// Verification is deliberately *not* gated by `lifecycle_busy` (ADR 0028 §4).
    pub(crate) fn start_verification(&mut self, target: Option<String>) {
        let Some(target) = target.filter(|t| !t.trim().is_empty()) else {
            self.open_device_picker();
            return;
        };
        let target = target.trim().to_owned();
        // A `@user:server` argument is a cross-user verification target; anything
        // else is one of our own device ids (self-verification).
        let is_user = target.starts_with('@');
        let account_id = match self.resolve_verification_account() {
            Ok(id) => id,
            Err(message) => {
                self.status = Status::from(message);
                return;
            }
        };
        let _ = self.launch_outgoing_verification(account_id, target, is_user);
    }

    /// Start SAS for an account the caller already chose.
    ///
    /// The device picker passes the account it listed. A pasted `/verify`
    /// resolves the account first, then calls this. No sender means this is
    /// not the running TUI: leave the mode alone, and do not dial.
    fn launch_outgoing_verification(
        &mut self,
        account_id: Uuid,
        target: String,
        is_user: bool,
    ) -> OutgoingVerification {
        if self
            .verification
            .as_ref()
            .is_some_and(|flow| !flow.stage.is_terminal())
        {
            self.status = Status::Info(VERIFICATION_IN_PROGRESS.to_owned());
            return OutgoingVerification::NotRunning;
        }
        let Some(tx) = self.lifecycle_tx.clone() else {
            return OutgoingVerification::NotRunning;
        };
        let (user_id, device_id) = if is_user {
            (target.clone(), String::new())
        } else {
            (String::new(), target.clone())
        };
        self.verification = Some(VerificationFlow {
            account_id,
            user_id,
            device_id,
            flow_id: None,
            direction: VerificationDirection::Outgoing,
            stage: VerificationStage::Starting,
            accepted: false,
            tried_accept: false,
            emoji: None,
            decimals: None,
        });
        self.mode = Mode::Verification;
        self.status = Status::from(format!("starting verification of {target}…"));
        let client = self.client.clone();
        tokio::spawn(async move {
            let (user_arg, device_arg) = if is_user {
                (Some(target.as_str()), None)
            } else {
                (None, Some(target.as_str()))
            };
            let result = client
                .start_verification(account_id, user_arg, device_arg)
                .await
                .map(|resp| resp.flow_id)
                .map_err(|err| err.to_string());
            let _ = tx.send(LifecycleOutcome::VerifyStarted { account_id, result });
        });
        OutgoingVerification::Started
    }

    /// Open the SAS device picker for the account `/verify` would target.
    /// The list is fetched off the event loop; the popup paints immediately.
    ///
    /// No lifecycle sender means the GET cannot report back, so the popup
    /// stays closed. A non-terminal flow stays where it is: Enter on a row
    /// would otherwise replace it.
    pub(crate) fn open_device_picker(&mut self) {
        if self
            .verification
            .as_ref()
            .is_some_and(|flow| !flow.stage.is_terminal())
        {
            self.status = Status::Info(VERIFICATION_IN_PROGRESS.to_owned());
            return;
        }
        let account_id = match self.resolve_verification_account() {
            Ok(id) => id,
            Err(message) => {
                self.status = Status::from(message);
                return;
            }
        };
        if self.lifecycle_tx.is_none() {
            self.status = Status::Info(VERIFICATION_NOT_RUNNING.to_owned());
            return;
        }
        self.device_picker = Some(DevicePicker {
            account_id,
            generation: self.device_picker_generation,
            loading_since: Instant::now(),
            refreshing: false,
            phase: DevicePickerPhase::Loading,
            rows: Vec::new(),
            selection: 0,
        });
        self.popup_scroll = 0;
        self.mode = Mode::Popup(PopupKind::DevicePicker);
        if self.own_matrix_device_id(account_id).is_none() {
            self.hide_device_picker_without_own_id();
            return;
        }
        self.begin_device_load();
    }

    /// Ask for the list again. Ignored while a load is still inside the HTTP
    /// timeout, so holding `r` does not stack one GET per key repeat. Past
    /// that bound, `r` starts another load and a late response is stale.
    /// A ready list, including an empty one, can still be refreshed.
    /// The rows stay until that refresh settles.
    pub(crate) fn retry_device_picker(&mut self) {
        if !matches!(self.mode, Mode::Popup(PopupKind::DevicePicker)) {
            return;
        }
        let Some(account_id) = self.device_picker.as_ref().and_then(|picker| {
            if device_list_load_is_in_flight(picker) {
                None
            } else {
                Some(picker.account_id)
            }
        }) else {
            return;
        };
        if self.own_matrix_device_id(account_id).is_none() {
            self.refresh_unknown_self();
            return;
        }
        self.begin_device_load();
    }

    /// Bump the generation and fetch.
    ///
    /// A first load, a failed load, and an unknown device id clear the rows.
    /// A ready list keeps its rows and selection until the response arrives.
    fn begin_device_load(&mut self) {
        self.device_picker_generation = self.device_picker_generation.wrapping_add(1);
        let generation = self.device_picker_generation;
        let keep_rows = self
            .device_picker
            .as_ref()
            .is_some_and(|picker| matches!(picker.phase, DevicePickerPhase::Ready));
        if let Some(picker) = self.device_picker.as_mut() {
            picker.generation = generation;
            picker.loading_since = Instant::now();
            picker.refreshing = keep_rows;
            if !keep_rows {
                picker.phase = DevicePickerPhase::Loading;
                picker.rows.clear();
                picker.selection = 0;
            }
        }
        if !keep_rows {
            self.popup_scroll = 0;
        }
        self.status = Status::Info(
            if keep_rows {
                DEVICE_PICKER_REFRESHING
            } else {
                DEVICE_PICKER_LOADING
            }
            .to_owned(),
        );
        self.spawn_device_list();
    }

    /// Re-read accounts so a device id that arrived after startup can unblock
    /// the list. Without a lifecycle sender the cache is all there is, and `r`
    /// does not pretend a fetch started.
    fn refresh_unknown_self(&mut self) {
        let Some(account_id) = self.device_picker.as_ref().map(|picker| picker.account_id) else {
            return;
        };
        if self.own_matrix_device_id(account_id).is_some() {
            self.begin_device_load();
            return;
        }
        let Some(tx) = self.lifecycle_tx.clone() else {
            self.status = Status::Info(DEVICE_PICKER_UNKNOWN_SELF.to_owned());
            return;
        };
        self.device_picker_generation = self.device_picker_generation.wrapping_add(1);
        let generation = self.device_picker_generation;
        if let Some(picker) = self.device_picker.as_mut() {
            picker.generation = generation;
            picker.loading_since = Instant::now();
            picker.refreshing = true;
            picker.phase = DevicePickerPhase::UnknownSelf;
            picker.rows.clear();
            picker.selection = 0;
        }
        self.status = Status::Info(DEVICE_PICKER_CHECKING_SELF.to_owned());
        let client = self.client.clone();
        tokio::spawn(async move {
            let result = client.list_accounts().await.map_err(|err| err.to_string());
            let _ = tx.send(LifecycleOutcome::DevicePickerAccounts {
                account_id,
                generation,
                result,
            });
        });
    }

    /// Refuse the list. Without this session's id every device is a candidate,
    /// including the one SAS cannot complete.
    fn hide_device_picker_without_own_id(&mut self) {
        self.device_picker_generation = self.device_picker_generation.wrapping_add(1);
        let generation = self.device_picker_generation;
        if let Some(picker) = self.device_picker.as_mut() {
            picker.generation = generation;
            picker.refreshing = false;
            picker.phase = DevicePickerPhase::UnknownSelf;
            picker.rows.clear();
            picker.selection = 0;
        }
        self.popup_scroll = 0;
        self.status = Status::Info(DEVICE_PICKER_UNKNOWN_SELF.to_owned());
    }

    fn own_matrix_device_id(&self, account_id: Uuid) -> Option<String> {
        self.accounts
            .client_visible
            .iter()
            .find(|account| account.account_id == account_id)
            .and_then(|account| account.device_id.clone())
            .filter(|id| !id.is_empty())
    }

    /// Drop picker state once its popup is gone, so a later mode (logout,
    /// account switch, Ctrl-J, and the rest) cannot keep a list for an
    /// account that is no longer on screen.
    pub(crate) fn discard_device_picker_if_closed(&mut self) {
        if self.device_picker.is_some()
            && !matches!(self.mode, Mode::Popup(PopupKind::DevicePicker))
        {
            self.device_picker = None;
        }
    }

    fn spawn_device_list(&mut self) {
        let Some(picker) = self.device_picker.as_ref() else {
            return;
        };
        let account_id = picker.account_id;
        let generation = picker.generation;
        let Some(tx) = self.lifecycle_tx.clone() else {
            return;
        };
        let client = self.client.clone();
        tokio::spawn(async move {
            let result = client
                .list_devices(account_id)
                .await
                .map_err(|err| err.to_string());
            let _ = tx.send(LifecycleOutcome::DevicesListed {
                account_id,
                generation,
                result,
            });
        });
    }

    fn apply_device_list(
        &mut self,
        account_id: Uuid,
        generation: u64,
        result: Result<DeviceListDto, String>,
    ) {
        let mode_ok = matches!(self.mode, Mode::Popup(PopupKind::DevicePicker));
        let picker_ok = self.device_picker.as_ref().is_some_and(|picker| {
            picker.account_id == account_id && picker.generation == generation
        });
        if !mode_ok {
            self.device_picker = None;
            return;
        }
        if !picker_ok {
            return;
        }
        let Some(own) = self.own_matrix_device_id(account_id) else {
            self.hide_device_picker_without_own_id();
            return;
        };
        match result {
            Ok(list) => {
                let rows = device_picker_rows(&list.devices, &own);
                let empty = rows.is_empty();
                if let Some(picker) = self.device_picker.as_mut() {
                    picker.rows = rows;
                    picker.selection = 0;
                    picker.refreshing = false;
                    picker.phase = DevicePickerPhase::Ready;
                }
                self.popup_scroll = 0;
                self.status = Status::Info(if empty {
                    DEVICE_PICKER_EMPTY.to_owned()
                } else {
                    "Select a device to verify".to_owned()
                });
            }
            Err(error) => {
                let keep_rows = self
                    .device_picker
                    .as_ref()
                    .is_some_and(|picker| picker.refreshing);
                if keep_rows {
                    if let Some(picker) = self.device_picker.as_mut() {
                        picker.refreshing = false;
                    }
                    self.status =
                        Status::Info(format!("Could not refresh the device list: {error}"));
                } else {
                    if let Some(picker) = self.device_picker.as_mut() {
                        picker.refreshing = false;
                        picker.rows.clear();
                        picker.selection = 0;
                        picker.phase = DevicePickerPhase::Failed(error);
                    }
                    self.popup_scroll = 0;
                    self.status = Status::Info(DEVICE_PICKER_FAILED.to_owned());
                }
            }
        }
    }

    /// Apply an account-list read started because this session's device id was
    /// missing. A stale generation is dropped, including its account list, so
    /// a newer login is not overwritten by an older read.
    fn apply_device_picker_accounts(
        &mut self,
        account_id: Uuid,
        generation: u64,
        result: Result<Vec<AccountDto>, String>,
    ) {
        let matches = matches!(self.mode, Mode::Popup(PopupKind::DevicePicker))
            && self.device_picker.as_ref().is_some_and(|picker| {
                picker.account_id == account_id && picker.generation == generation
            });
        if !matches {
            return;
        }
        if let Some(picker) = self.device_picker.as_mut() {
            picker.refreshing = false;
        }
        match result {
            Ok(accounts) => {
                self.set_accounts(accounts);
                if self.own_matrix_device_id(account_id).is_some() {
                    self.begin_device_load();
                } else if let Some(picker) = self.device_picker.as_mut() {
                    picker.phase = DevicePickerPhase::UnknownSelf;
                    picker.rows.clear();
                    picker.selection = 0;
                    self.status = Status::Info(DEVICE_PICKER_UNKNOWN_SELF.to_owned());
                }
            }
            Err(error) => {
                self.status = Status::Info(format!("Could not refresh accounts: {error}"));
            }
        }
    }

    pub(crate) fn move_device_picker_selection(&mut self, delta: isize) {
        let Some(picker) = self.device_picker.as_mut() else {
            return;
        };
        let len = picker.rows.len();
        if len == 0 {
            picker.selection = 0;
            return;
        }
        let current = picker.selection.min(len.saturating_sub(1));
        let next = match delta.cmp(&0) {
            std::cmp::Ordering::Less => current.saturating_sub(delta.unsigned_abs()),
            std::cmp::Ordering::Equal => current,
            std::cmp::Ordering::Greater => current.saturating_add(delta as usize).min(len - 1),
        };
        picker.selection = next;
    }

    /// Enter on a row. Loading, empty, and failed lists do not start a flow.
    ///
    /// The account is the one the picker listed. Re-resolving from the
    /// current filter would verify device X against whichever account became
    /// selected while the list was open.
    pub(crate) fn verify_selected_device(&mut self) {
        let Some((account_id, device_id)) = self.device_picker.as_ref().and_then(|picker| {
            if !matches!(picker.phase, DevicePickerPhase::Ready) {
                return None;
            }
            picker
                .rows
                .get(picker.selection)
                .map(|row| (picker.account_id, row.device_id.clone()))
        }) else {
            return;
        };
        if self.launch_outgoing_verification(account_id, device_id, false)
            == OutgoingVerification::Started
        {
            self.device_picker = None;
            self.popup_scroll = 0;
        }
    }

    /// Leave the picker with `/verify ` in the composer so a device id can be pasted.
    pub(crate) fn paste_device_id_from_picker(&mut self) {
        self.device_picker = None;
        self.popup_scroll = 0;
        self.mode = Mode::Compose;
        self.reset_completion_state();
        self.input.buffer = "/verify ".to_owned();
        self.move_cursor_to_end();
        self.status = Status::Info("paste a device id and press Enter".to_owned());
    }

    pub(crate) fn close_device_picker(&mut self) {
        self.device_picker = None;
        self.popup_scroll = 0;
        self.mode = Mode::Compose;
        self.status = Status::Info(String::new());
    }

    /// Auto-open the modal for a peer-initiated request (ADR 0028 §2). Ignores a
    /// new request while a non-terminal flow is already on screen.
    pub(crate) fn open_incoming_verification(
        &mut self,
        account_id: Uuid,
        flow_id: String,
        user_id: String,
        device_id: String,
        needs_accept: bool,
    ) {
        if self
            .verification
            .as_ref()
            .is_some_and(|flow| !flow.stage.is_terminal())
        {
            return;
        }
        // An incoming request takes the modal. The picker is not a flow, so it
        // loses, and a list still in flight must not reopen it.
        self.device_picker = None;
        self.popup_scroll = 0;
        self.verification = Some(VerificationFlow {
            account_id,
            user_id,
            device_id,
            flow_id: Some(flow_id),
            direction: VerificationDirection::Incoming,
            stage: if needs_accept {
                VerificationStage::Requested {
                    since: Instant::now(),
                }
            } else {
                VerificationStage::Waiting
            },
            accepted: false,
            tried_accept: false,
            emoji: None,
            decimals: None,
        });
        self.mode = Mode::Verification;
        self.status = Status::from(
            if needs_accept {
                "verification requested — accept it here or on another device"
            } else {
                "verification requested — compare the emoji"
            }
            .to_owned(),
        );
    }

    /// Close the modal if the request that it asked about now goes on without the
    /// user having accepted it here. Another Axon client has it, and `Esc` or `n`
    /// here would cancel the verification there. Returns whether it closed.
    ///
    /// Call it after an update to a flow that was unanswered before.
    pub(crate) fn close_if_accepted_elsewhere(&mut self) -> bool {
        let goes_on = self.verification.as_ref().is_some_and(|flow| {
            !flow.stage.is_terminal() && !matches!(flow.stage, VerificationStage::Requested { .. })
        });
        if goes_on {
            self.close_verification();
            self.status = Status::from("verification accepted in another Axon client".to_owned());
            self.discover_incoming_verification();
        }
        goes_on
    }

    /// Whether to surface an incoming verification request, applying the
    /// client-side suppression of unsolicited cross-user requests (ADR 0040). A
    /// self-verification request (the peer is our own account user) is always
    /// shown. A cross-user request is shown only when the
    /// `accept_incoming_verification` display option is set. Otherwise there is
    /// no modal, and the request stays open for the user's other devices. An
    /// older server has already accepted it, so there it is cancelled.
    pub(crate) fn should_open_incoming_verification(
        &self,
        account_id: Uuid,
        payload: &VerificationFrameDto,
    ) -> bool {
        if self.verification.as_ref().is_some_and(|flow| {
            flow.is_pending_outgoing_target(
                account_id,
                &payload.user_id,
                payload.device_id.as_deref(),
            )
        }) {
            return false;
        }
        self.should_open_incoming_verification_target(
            account_id,
            &payload.flow_id,
            &payload.user_id,
            payload.needs_accept,
        )
    }

    pub(crate) fn should_open_incoming_verification_target(
        &self,
        account_id: Uuid,
        flow_id: &str,
        user_id: &str,
        needs_accept: Option<bool>,
    ) -> bool {
        if self
            .left_verifications
            .contains(&(account_id, flow_id.to_owned()))
        {
            return false;
        }
        let own_user = self
            .accounts
            .accounts
            .iter()
            .find(|account| account.account_id == account_id)
            .map(|account| account.user_id.as_str());
        let is_cross_user = !user_id.is_empty() && own_user.is_some_and(|own| own != user_id);
        if is_cross_user && !self.display.accept_incoming_verification {
            if needs_accept.is_some() {
                return false;
            }
            let client = self.client.clone();
            let flow_id = flow_id.to_owned();
            tokio::spawn(async move {
                let _ = client.cancel_verification(account_id, &flow_id).await;
            });
            return false;
        }
        true
    }

    /// Accept the peer's request on this device (the user pressed `y`).
    pub(crate) fn accept_active_verification(&mut self) {
        let Some(flow) = self.verification.as_mut() else {
            return;
        };
        let (Some(flow_id), account_id) = (flow.flow_id.clone(), flow.account_id) else {
            return;
        };
        let Some(tx) = self.lifecycle_tx.clone() else {
            return;
        };
        flow.stage = VerificationStage::Waiting;
        flow.accepted = true;
        flow.tried_accept = true;
        self.status = Status::from("verification accepted — waiting for emoji…".to_owned());
        let client = self.client.clone();
        tokio::spawn(async move {
            let result = match client.accept_verification(account_id, &flow_id).await {
                Ok(()) => Ok(()),
                Err(err) if err.is_not_found() || err.is_conflict() => {
                    Err(VerifyAcceptError::Refused(err.to_string()))
                }
                Err(err) => Err(VerifyAcceptError::Unsettled {
                    error: err.to_string(),
                    flow: client
                        .get_flow(account_id, &flow_id)
                        .await
                        .ok()
                        .map(Box::new),
                }),
            };
            let _ = tx.send(LifecycleOutcome::VerifyAccepted {
                account_id,
                flow_id,
                result,
            });
        });
    }

    /// Confirm the SAS values match (the user pressed `y`).
    pub(crate) fn confirm_active_verification(&mut self) {
        let Some(flow) = self.verification.as_mut() else {
            return;
        };
        let (Some(flow_id), account_id) = (flow.flow_id.clone(), flow.account_id) else {
            return;
        };
        flow.stage = VerificationStage::Confirming;
        self.status = Status::from("confirming verification…".to_owned());
        let Some(tx) = self.lifecycle_tx.clone() else {
            return;
        };
        let client = self.client.clone();
        tokio::spawn(async move {
            let result = client
                .confirm_verification(account_id, &flow_id)
                .await
                .map_err(|err| err.to_string());
            let _ = tx.send(LifecycleOutcome::VerifyConfirmed {
                account_id,
                flow_id,
                result,
            });
        });
    }

    /// Cancel the active flow (the user pressed `n`, or `Esc` on a live flow).
    /// The modal transitions to a terminal state immediately; the cancel call is
    /// best-effort.
    pub(crate) fn cancel_active_verification(&mut self) {
        let Some(flow) = self.verification.as_mut() else {
            return;
        };
        let target = flow
            .flow_id
            .clone()
            .map(|flow_id| (flow.account_id, flow_id));
        flow.stage = VerificationStage::Ended("Verification cancelled".to_owned());
        self.status = Status::from("verification cancelled".to_owned());
        let (Some((account_id, flow_id)), Some(tx)) = (target, self.lifecycle_tx.clone()) else {
            return;
        };
        self.left_verifications
            .insert((account_id, flow_id.clone()));
        let client = self.client.clone();
        tokio::spawn(async move {
            let result = client
                .cancel_verification(account_id, &flow_id)
                .await
                .map_err(|err| err.to_string());
            let _ = tx.send(LifecycleOutcome::VerifyCancelled {
                account_id,
                flow_id,
                result,
            });
        });
    }

    /// Discover a verification request that arrived while disconnected, or while
    /// the modal showed another one (ADR 0028 §3). Only runs when no flow is
    /// already on screen and a single account is unambiguously targetable.
    pub(crate) fn discover_incoming_verification(&mut self) {
        if self
            .verification
            .as_ref()
            .is_some_and(|flow| !flow.stage.is_terminal())
        {
            return;
        }
        let Ok(account_id) = self.resolve_verification_account() else {
            return;
        };
        let Some(tx) = self.lifecycle_tx.clone() else {
            return;
        };
        let client = self.client.clone();
        tokio::spawn(async move {
            let result = client
                .list_flows(account_id)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(LifecycleOutcome::VerifyDiscovered { account_id, result });
        });
    }

    /// Re-read the active flow's state on WS reconnect (ADR 0028 §3).
    pub(crate) fn resync_active_verification(&mut self) {
        let Some(flow) = self.verification.as_ref() else {
            return;
        };
        if flow.stage.is_terminal() {
            return;
        }
        let (Some(flow_id), account_id) = (flow.flow_id.clone(), flow.account_id) else {
            return;
        };
        let Some(tx) = self.lifecycle_tx.clone() else {
            return;
        };
        let client = self.client.clone();
        tokio::spawn(async move {
            let result = match client.get_flow(account_id, &flow_id).await {
                Ok(flow) => Ok(flow),
                Err(err) if err.is_not_found() => Err(VerifyResyncError::NotFound),
                Err(err) => Err(VerifyResyncError::Other(err.to_string())),
            };
            let _ = tx.send(LifecycleOutcome::VerifyResynced {
                account_id,
                flow_id,
                result,
            });
        });
    }

    /// Either prompt for confirmation or log out immediately, per the
    /// `confirm_logout` display option.
    pub(crate) fn request_logout(&mut self, account: AccountDto) {
        if self.display.confirm_logout {
            self.clear_lifecycle_input();
            self.status = Status::from(format!("Log out {}? [y/N]", account.user_id));
            self.mode = Mode::ConfirmLogout { account };
        } else {
            self.perform_logout(account);
        }
    }

    pub(crate) fn cancel_logout_confirmation(&mut self) {
        self.mode = Mode::Compose;
        self.status = Status::Info(String::new());
    }

    /// Kick off a logout without blocking the event loop; the result arrives via
    /// [`LifecycleOutcome`].
    pub(crate) fn perform_logout(&mut self, account: AccountDto) {
        let user_id = account.user_id.clone();
        self.clear_lifecycle_input();
        self.mode = Mode::Compose;
        let Some(tx) = self.lifecycle_tx.clone() else {
            return;
        };
        self.status = Status::from(format!("logging out {user_id}…"));
        self.lifecycle_busy = true;
        let client = self.client.clone();
        let account_id = account.account_id;
        tokio::spawn(async move {
            let result = client
                .logout(account_id)
                .await
                .map_err(|err| err.to_string());
            let _ = tx.send(LifecycleOutcome::Logout { user_id, result });
        });
    }

    pub(super) fn start_delete(&mut self, target: Option<String>) {
        if self.reject_if_lifecycle_busy() {
            return;
        }
        let Some(tx) = self.lifecycle_tx.clone() else {
            return;
        };
        self.status = Status::from(match &target {
            Some(t) if !t.is_empty() => format!("preparing to delete {t}…"),
            _ => "preparing to delete…".to_owned(),
        });
        self.lifecycle_busy = true;
        let client = self.client.clone();
        tokio::spawn(async move {
            let result = client.list_accounts().await.map_err(|err| err.to_string());
            let _ = tx.send(LifecycleOutcome::DeleteReady { target, result });
        });
    }

    pub(crate) fn request_delete(&mut self, account: AccountDto) {
        self.clear_lifecycle_input();
        self.status = Status::from(format!(
            "Permanently delete {}? Type YES to confirm, or Esc to cancel",
            account.user_id
        ));
        self.mode = Mode::ConfirmDelete { account };
    }

    pub(crate) fn cancel_delete_confirmation(&mut self) {
        self.clear_lifecycle_input();
        self.mode = Mode::Compose;
        self.status = Status::Info("deletion cancelled".to_owned());
    }

    pub(crate) fn perform_delete(&mut self, account: AccountDto) {
        let user_id = account.user_id.clone();
        self.clear_lifecycle_input();
        self.mode = Mode::Compose;
        let Some(tx) = self.lifecycle_tx.clone() else {
            return;
        };
        self.status = Status::from(format!("deleting {user_id}…"));
        self.lifecycle_busy = true;
        let client = self.client.clone();
        let account_id = account.account_id;
        tokio::spawn(async move {
            let result = client
                .delete_account(account_id)
                .await
                .map_err(|err| err.to_string());
            let _ = tx.send(LifecycleOutcome::Delete { user_id, result });
        });
    }

    /// Apply the result of a spawned login/logout once it lands on the event
    /// loop: refresh views and report a final status. Runs only fast, local
    /// Axon calls, so blocking here is acceptable.
    pub(crate) async fn handle_lifecycle_outcome(&mut self, outcome: LifecycleOutcome) {
        if let LifecycleOutcome::MessageSent {
            key,
            temp_id,
            result,
        } = outcome
        {
            match result {
                Ok(event_id) => {
                    if let Some(events) = self.messages.events.get_mut(&key) {
                        if let Some(e) = events.iter_mut().find(|e| e.event_id == temp_id) {
                            e.event_id = event_id.clone();
                        }
                    }
                    self.live.pending_own_event_id = Some(event_id.clone());
                    self.status = Status::EventAction {
                        debug: format!("sent: {event_id}"),
                        redacted: "sent",
                    };
                }
                Err(err) => {
                    if let Some(events) = self.messages.events.get_mut(&key) {
                        if let Some(e) = events.iter_mut().find(|e| e.event_id == temp_id) {
                            e.body = Some(format!("[send failed: {err}]"));
                        }
                    }
                    self.status = Status::Info(format!("send failed: {err}"));
                }
            }
            return;
        }
        if let LifecycleOutcome::WhoamiDevice {
            provisional,
            enriched,
        } = outcome
        {
            if self.status.text(false) == provisional {
                self.status = Status::Info(enriched.clone());
                if self.pending_command_response.as_deref() == Some(provisional.as_str()) {
                    self.pending_command_response = Some(enriched);
                }
            }
            return;
        }
        if let LifecycleOutcome::DevicesListed {
            account_id,
            generation,
            result,
        } = outcome
        {
            self.apply_device_list(account_id, generation, result);
            return;
        }
        if let LifecycleOutcome::DevicePickerAccounts {
            account_id,
            generation,
            result,
        } = outcome
        {
            self.apply_device_picker_accounts(account_id, generation, result);
            return;
        }
        if let LifecycleOutcome::MediaSent {
            key,
            result,
            retry,
            request,
        } = outcome
        {
            self.media_send_busy = false;
            // The user may have switched rooms while the upload was in
            // flight; only claim the status line for the room the send
            // actually targeted (the same staleness discipline other
            // background results apply before mutating visible state).
            let same_room = self
                .selected_room()
                .is_some_and(|room| RoomKey::from(room) == key);
            self.settle_media_send(&key, result.is_ok(), retry, request);
            match result {
                Ok(event_id) => {
                    self.live.pending_own_event_id = Some(event_id.clone());
                    self.status = if same_room {
                        Status::EventAction {
                            debug: format!("sent: {event_id}"),
                            redacted: "sent",
                        }
                    } else {
                        Status::Info(format!("sent to {}: {event_id}", key.room_id))
                    };
                }
                Err(err) => {
                    self.status = if same_room {
                        Status::Info(format!("send failed: {err}"))
                    } else {
                        Status::Info(format!("send failed in {}: {err}", key.room_id))
                    };
                }
            }
            return;
        }
        self.lifecycle_busy = false;
        // An ended session found by the reads below waits for the result.
        self.ended_sessions_after_command = true;
        if !matches!(self.mode, Mode::Popup(_)) {
            self.pending_command_response = None;
        }
        match outcome {
            LifecycleOutcome::Login {
                username,
                prior_account_ids,
                result,
            } => match result {
                Ok(account) => {
                    let warning = self.refresh_after_lifecycle_change().await;
                    if let Some(idx) = self
                        .accounts
                        .accounts
                        .iter()
                        .position(|a| a.account_id == account.account_id)
                    {
                        self.accounts.selected = AccountSelection::Account(idx);
                        self.sync_room_selection_to_account_filter();
                        self.load_selected_timeline().await;
                    }
                    let already_active = prior_account_ids.contains(&account.account_id);
                    if should_offer_post_login_recovery(already_active, account.verified) {
                        self.request_recovery(account, RecoveryOrigin::PostLogin);
                    } else {
                        self.status =
                            lifecycle_login_status(already_active, &account.user_id, warning);
                    }
                }
                Err(error) => {
                    self.status = Status::from(format!("login failed for {username}: {error}"));
                }
            },
            LifecycleOutcome::LogoutReady { target, result } => {
                self.lifecycle_busy = false;
                match result {
                    Ok(accounts) => {
                        // Filter to Active accounts (set_accounts) instead of a raw
                        // assignment: the latter briefly flashed every account —
                        // including logged-out ones — into the account pane during
                        // logout. resolve_logout_target re-filters to Active anyway.
                        self.set_accounts(accounts);
                        match self.resolve_logout_target(target.as_deref()) {
                            LogoutResolution::Match(account) => self.request_logout(account),
                            LogoutResolution::Ambiguous(options) => {
                                self.restore_logout_input(target.as_deref());
                                self.status = Status::from(format!(
                                    "logout target is ambiguous: {} - press Tab to choose",
                                    options.join(", ")
                                ));
                            }
                            LogoutResolution::Missing => {
                                self.restore_logout_input(target.as_deref());
                                self.status = if target.as_deref().is_some_and(|v| !v.is_empty()) {
                                    Status::from(format!(
                                        "no active account matches: {}",
                                        target.unwrap_or_default()
                                    ))
                                } else {
                                    Status::from("no active accounts".to_owned())
                                };
                            }
                        }
                    }
                    Err(err) => {
                        self.restore_logout_input(target.as_deref());
                        self.status = Status::from(format!("logout failed: {err}"));
                    }
                }
            }
            LifecycleOutcome::Logout { user_id, result } => match result {
                Ok(account) => {
                    let warning = self.refresh_after_lifecycle_change().await;
                    self.status = lifecycle_success_status("logged out", &account.user_id, warning);
                }
                Err(error) => {
                    self.status = Status::from(format!("logout failed for {user_id}: {error}"));
                }
            },
            LifecycleOutcome::RecoverReady { target, result } => {
                self.lifecycle_busy = false;
                match result {
                    Ok(accounts) => {
                        self.set_accounts(accounts);
                        match self.resolve_recover_target(target.as_deref()) {
                            RecoverResolution::Match(account) => {
                                self.request_recovery(account, RecoveryOrigin::Command);
                            }
                            RecoverResolution::Ambiguous(options) => {
                                self.restore_recover_input(target.as_deref());
                                self.status = Status::from(format!(
                                    "recovery target is ambiguous: {} - press Tab to choose",
                                    options.join(", ")
                                ));
                            }
                            RecoverResolution::Missing => {
                                self.restore_recover_input(target.as_deref());
                                self.status = if target.as_deref().is_some_and(|v| !v.is_empty()) {
                                    Status::from(format!(
                                        "no active account matches: {}",
                                        target.unwrap_or_default()
                                    ))
                                } else {
                                    Status::from("no active accounts".to_owned())
                                };
                            }
                        }
                    }
                    Err(err) => {
                        self.restore_recover_input(target.as_deref());
                        self.status = Status::from(format!("recovery failed: {err}"));
                    }
                }
            }
            LifecycleOutcome::Recover {
                account_id,
                user_id,
                result,
            } => {
                let completed_at = chrono::Utc::now();
                let status = match result {
                    Ok(response) => {
                        let warning = self.refresh_after_lifecycle_change().await;
                        recovery_success_status(&response, warning)
                    }
                    Err(error) => Status::from(format!("recovery failed for {user_id}: {error}")),
                };
                let summary = status.text(false);
                self.last_recovery_results.insert(
                    account_id,
                    RecoveryResult {
                        completed_at,
                        summary: summary.clone(),
                    },
                );
                match self.pending_recovery_response.as_mut() {
                    Some(pending) => {
                        pending.push_str("\n\n");
                        pending.push_str(&summary);
                    }
                    None => self.pending_recovery_response = Some(summary),
                }
                self.present_pending_recovery_response();
            }
            LifecycleOutcome::BackupEnableReady { target, result } => {
                self.lifecycle_busy = false;
                match result {
                    Ok(accounts) => {
                        self.set_accounts(accounts);
                        match self.resolve_recover_target(target.as_deref()) {
                            RecoverResolution::Match(account) => {
                                if account.verified != Some(true) {
                                    self.restore_backup_enable_input(target.as_deref());
                                    self.status = Status::from(format!(
                                        "account is not verified; recover or verify first: {}",
                                        account.user_id
                                    ));
                                } else {
                                    self.request_recovery(account, RecoveryOrigin::BackupEnable);
                                }
                            }
                            RecoverResolution::Ambiguous(options) => {
                                self.restore_backup_enable_input(target.as_deref());
                                self.status = Status::from(format!(
                                    "backup enable target is ambiguous: {} - press Tab to choose",
                                    options.join(", ")
                                ));
                            }
                            RecoverResolution::Missing => {
                                self.restore_backup_enable_input(target.as_deref());
                                self.status = if target.as_deref().is_some_and(|v| !v.is_empty()) {
                                    Status::from(format!(
                                        "no active account matches: {}",
                                        target.unwrap_or_default()
                                    ))
                                } else {
                                    Status::from("no active accounts".to_owned())
                                };
                            }
                        }
                    }
                    Err(err) => {
                        self.restore_backup_enable_input(target.as_deref());
                        self.status = Status::from(format!("backup enable failed: {err}"));
                    }
                }
            }
            LifecycleOutcome::BackupEnable { user_id, result } => match result {
                Ok(response) => {
                    let warning = self.refresh_after_lifecycle_change().await;
                    self.status =
                        backup_enable_success_status(&user_id, response.backup_action, warning);
                }
                Err(error) => {
                    self.status =
                        Status::from(format!("backup enable failed for {user_id}: {error}"));
                }
            },
            LifecycleOutcome::DeleteReady { target, result } => {
                self.lifecycle_busy = false;
                match result {
                    Ok(accounts) => {
                        self.accounts.client_visible = accounts.clone();
                        self.accounts.inactive_ids = accounts
                            .iter()
                            .filter(|a| a.state != AccountState::Active)
                            .map(|a| a.account_id)
                            .collect();
                        self.accounts.accounts = accounts;
                        match self.resolve_delete_target(target.as_deref()) {
                            DeleteResolution::Match(account) => self.request_delete(account),
                            DeleteResolution::Ambiguous(options) => {
                                self.restore_delete_input(target.as_deref());
                                self.status = Status::from(format!(
                                    "delete target is ambiguous: {} - press Tab to choose",
                                    options.join(", ")
                                ));
                            }
                            DeleteResolution::Missing => {
                                self.restore_delete_input(target.as_deref());
                                self.status = if target.as_deref().is_some_and(|v| !v.is_empty()) {
                                    Status::from(format!(
                                        "no account matches: {}",
                                        target.unwrap_or_default()
                                    ))
                                } else {
                                    Status::from("no accounts".to_owned())
                                };
                            }
                        }
                    }
                    Err(err) => {
                        self.restore_delete_input(target.as_deref());
                        self.status = Status::from(format!("delete failed: {err}"));
                    }
                }
            }
            LifecycleOutcome::Delete { user_id, result } => match result {
                Ok(()) => {
                    let warning = self.refresh_after_lifecycle_change().await;
                    self.status = lifecycle_success_status("deleted", &user_id, warning);
                }
                Err(error) => {
                    self.status = Status::from(format!("delete failed for {user_id}: {error}"));
                }
            },
            LifecycleOutcome::VerifyStarted { account_id, result } => match result {
                Ok(flow_id) => {
                    if let Some(flow) = self.verification.as_mut() {
                        if flow.account_id == account_id && flow.flow_id.is_none() {
                            flow.flow_id = Some(flow_id);
                            if flow.stage == VerificationStage::Starting {
                                flow.stage = VerificationStage::Waiting;
                            }
                            self.status = Status::from(
                                "verification started — waiting for emoji…".to_owned(),
                            );
                        }
                    }
                }
                Err(error) => {
                    self.end_active_verification(
                        account_id,
                        None,
                        format!("verification failed: {error}"),
                    );
                }
            },
            LifecycleOutcome::VerifyAccepted {
                account_id,
                flow_id,
                result,
            } => match result {
                Ok(()) => {}
                Err(VerifyAcceptError::Refused(error)) => {
                    self.end_active_verification(
                        account_id,
                        Some(&flow_id),
                        format!("verification failed: {error}"),
                    );
                }
                Err(VerifyAcceptError::Unsettled { error, flow: read }) => {
                    if let Some(flow) = self
                        .verification
                        .as_mut()
                        .filter(|flow| flow.matches(account_id, &flow_id))
                    {
                        if flow.stage == VerificationStage::Waiting {
                            flow.accepted = false;
                            flow.ask_to_accept();
                            if let Some(read) = read {
                                flow.apply_flow(&read);
                            }
                            // If it goes on, the server took the accept, and only
                            // its answer got lost.
                            flow.accepted = !flow.stage.is_terminal()
                                && !matches!(flow.stage, VerificationStage::Requested { .. });
                        }
                        // The server cancels a request that it could not accept.
                        if matches!(
                            flow.stage,
                            VerificationStage::Requested { .. } | VerificationStage::Ended(_)
                        ) {
                            self.status = Status::from(format!("could not accept: {error}"));
                        }
                    }
                }
            },
            LifecycleOutcome::VerifyConfirmed {
                account_id,
                flow_id,
                result,
            } => match result {
                Ok(()) => {
                    self.status =
                        Status::from("verification confirmed — awaiting peer…".to_owned());
                }
                Err(error) => {
                    self.end_active_verification(
                        account_id,
                        Some(&flow_id),
                        format!("verification failed: {error}"),
                    );
                }
            },
            LifecycleOutcome::VerifyCancelled {
                account_id,
                flow_id,
                result,
            } => {
                if let Err(error) = result {
                    // The request may still wait, so it can ask again.
                    self.left_verifications.remove(&(account_id, flow_id));
                    self.status = Status::from(format!("verification cancel failed: {error}"));
                }
            }
            LifecycleOutcome::VerifyResynced {
                account_id,
                flow_id,
                result,
            } => match result {
                Ok(flow_dto) => {
                    if let Some(flow) = self.verification.as_mut() {
                        if flow.matches(account_id, &flow_id) && !flow.stage.is_terminal() {
                            let unanswered = flow.is_unanswered();
                            flow.apply_flow(&flow_dto);
                            if !(unanswered && self.close_if_accepted_elsewhere()) {
                                let stage_label =
                                    format!("{:?}", flow_dto.stage).to_ascii_lowercase();
                                self.status = Status::from(format!(
                                    "verification resync: server stage is {stage_label}"
                                ));
                            }
                        }
                    }
                }
                Err(VerifyResyncError::NotFound) => {
                    self.end_active_verification(
                        account_id,
                        Some(&flow_id),
                        "Verification ended — the flow was cancelled by the server".to_owned(),
                    );
                }
                Err(VerifyResyncError::Other(error)) => {
                    self.status = Status::from(format!("verification resync failed: {error}"));
                }
            },
            LifecycleOutcome::VerifyDiscovered { account_id, result } => {
                if self
                    .verification
                    .as_ref()
                    .is_some_and(|flow| !flow.stage.is_terminal())
                {
                    // A live frame opened a modal while the list was in flight.
                } else if let Ok(flows) = result {
                    if let Some(flow) = flows.into_iter().find(|flow| {
                        !matches!(
                            flow.stage,
                            crate::api::FlowStage::Done | crate::api::FlowStage::Cancelled
                        ) && flow.needs_accept != Some(false)
                            && self.should_open_incoming_verification_target(
                                account_id,
                                &flow.flow_id,
                                &flow.user_id,
                                flow.needs_accept,
                            )
                    }) {
                        self.open_incoming_verification(
                            account_id,
                            flow.flow_id.clone(),
                            flow.user_id.clone(),
                            flow.device_id.clone().unwrap_or_default(),
                            flow.needs_accept == Some(true),
                        );
                        if let Some(active) = self.verification.as_mut() {
                            active.apply_flow(&flow);
                        }
                    }
                }
            }
            LifecycleOutcome::MessageSent { .. } => unreachable!(),
            LifecycleOutcome::MediaSent { .. } => unreachable!(),
            LifecycleOutcome::WhoamiDevice { .. } => unreachable!(),
            LifecycleOutcome::DevicesListed { .. } => unreachable!(),
            LifecycleOutcome::DevicePickerAccounts { .. } => unreachable!(),
        }
        self.discard_device_picker_if_closed();
        self.queue_completed_command_response();
    }

    /// Transition the active verification modal to a terminal error state and set
    /// the status, but only when the open flow still matches the operation that
    /// failed (guards against a stale outcome clobbering a newer flow).
    fn end_active_verification(
        &mut self,
        account_id: Uuid,
        flow_id: Option<&str>,
        message: String,
    ) {
        let matches = self.verification.as_ref().is_some_and(|flow| {
            flow.account_id == account_id
                && flow_id.is_none_or(|id| flow.flow_id.as_deref() == Some(id))
                && !flow.stage.is_terminal()
        });
        if matches {
            if let Some(flow) = self.verification.as_mut() {
                flow.stage = VerificationStage::Ended(message.clone());
            }
        }
        self.status = Status::from(message);
    }

    fn reject_if_lifecycle_busy(&mut self) -> bool {
        if self.lifecycle_busy {
            self.status = Status::from("an account operation is already in progress".to_owned());
            return true;
        }
        false
    }

    fn active_account_ids(&self) -> Vec<Uuid> {
        self.accounts
            .accounts
            .iter()
            .filter(|account| account.state == AccountState::Active)
            .map(|account| account.account_id)
            .collect()
    }

    async fn refresh_after_lifecycle_change(&mut self) -> Option<String> {
        let had_selection = self.selected_room().map(RoomKey::from);
        let mut warnings = Vec::new();
        match self.client.list_accounts().await {
            Ok(accounts) => self.set_accounts(accounts),
            Err(err) => warnings.push(format!("account refresh failed: {err}")),
        }
        // Login, logout, recover, backup enable, and delete all land here.
        // A second account, or one that was logged out, can already have
        // invites. `invite.added` only covers ones that arrive later.
        // The target-resolution outcomes do not call this, so they do not
        // refresh before the active set has changed.
        self.request_invites_refresh();
        match self.client.list_rooms(self.account_filter).await {
            Ok(rooms) => {
                self.apply_room_refresh(rooms);
                let new_selection = self.selected_room().map(RoomKey::from);
                if new_selection.is_some() && new_selection != had_selection {
                    self.load_selected_timeline().await;
                }
            }
            Err(err) => {
                warnings.push(format!("room refresh failed: {err}"));
            }
        }
        (!warnings.is_empty()).then(|| warnings.join("; "))
    }

    /// Recovery results belong in the normal command-response popup, after
    /// any existing interaction has ended. Present all waiting results
    /// together, in completion order, only once.
    pub(crate) fn present_pending_recovery_response(&mut self) {
        if self.mode != Mode::Compose || self.is_mid_command() {
            return;
        }
        if let Some(response) = self.pending_recovery_response.take() {
            self.status = Status::from(response.clone());
            self.pending_command_response = Some(response);
        }
    }

    pub(super) fn resolve_logout_target(&self, target: Option<&str>) -> LogoutResolution {
        let active: Vec<_> = self
            .accounts
            .accounts
            .iter()
            .filter(|account| account.state == AccountState::Active)
            .cloned()
            .collect();
        let target = target.unwrap_or_default().trim();
        let matches = if target.is_empty() {
            active
        } else if let Ok(account_id) = Uuid::parse_str(target) {
            active
                .into_iter()
                .filter(|account| account.account_id == account_id)
                .collect()
        } else if let Some(canonical) = canonical_logout_target(target) {
            active
                .into_iter()
                .filter(|account| account.user_id == canonical)
                .collect()
        } else {
            let localpart = target.trim_start_matches('@');
            active
                .into_iter()
                .filter(|account| matrix_user_localpart(&account.user_id) == Some(localpart))
                .collect()
        };

        match matches.as_slice() {
            [account] => LogoutResolution::Match(account.clone()),
            [_, _, ..] => LogoutResolution::Ambiguous(
                matches.into_iter().map(|account| account.user_id).collect(),
            ),
            [] => LogoutResolution::Missing,
        }
    }

    pub(super) fn resolve_recover_target(&self, target: Option<&str>) -> RecoverResolution {
        let active: Vec<_> = self
            .accounts
            .accounts
            .iter()
            .filter(|account| account.state == AccountState::Active)
            .cloned()
            .collect();
        let target = target.unwrap_or_default().trim();
        let matches = resolve_account_matches(active, target);
        match matches.as_slice() {
            [account] => RecoverResolution::Match(account.clone()),
            [_, _, ..] => RecoverResolution::Ambiguous(
                matches.into_iter().map(|account| account.user_id).collect(),
            ),
            [] => RecoverResolution::Missing,
        }
    }

    fn restore_recover_input(&mut self, target: Option<&str>) {
        self.mode = Mode::Compose;
        self.input.buffer = match target.filter(|value| !value.is_empty()) {
            Some(target) => format!("/recover {target}"),
            None => "/recover".to_owned(),
        };
        self.move_cursor_to_end();
    }

    fn restore_backup_enable_input(&mut self, target: Option<&str>) {
        self.mode = Mode::Compose;
        self.input.buffer = match target.filter(|value| !value.is_empty()) {
            Some(target) => format!("/backup enable {target}"),
            None => "/backup enable".to_owned(),
        };
        self.move_cursor_to_end();
    }

    fn restore_logout_input(&mut self, target: Option<&str>) {
        self.mode = Mode::Compose;
        self.input.buffer = match target.filter(|value| !value.is_empty()) {
            Some(target) => format!("/logout {target}"),
            None => "/logout".to_owned(),
        };
        self.move_cursor_to_end();
    }

    pub(super) fn resolve_delete_target(&self, target: Option<&str>) -> DeleteResolution {
        let deletable: Vec<_> = self
            .accounts
            .accounts
            .iter()
            .filter(|account| account.state != AccountState::Deleting)
            .cloned()
            .collect();
        let target = target.unwrap_or_default().trim();
        let matches = if target.is_empty() {
            deletable
        } else if let Ok(account_id) = Uuid::parse_str(target) {
            deletable
                .into_iter()
                .filter(|account| account.account_id == account_id)
                .collect()
        } else if let Some(canonical) = canonical_logout_target(target) {
            deletable
                .into_iter()
                .filter(|account| account.user_id == canonical)
                .collect()
        } else {
            let localpart = target.trim_start_matches('@');
            deletable
                .into_iter()
                .filter(|account| matrix_user_localpart(&account.user_id) == Some(localpart))
                .collect()
        };

        match matches.as_slice() {
            [account] => DeleteResolution::Match(account.clone()),
            [_, _, ..] => DeleteResolution::Ambiguous(
                matches.into_iter().map(|account| account.user_id).collect(),
            ),
            [] => DeleteResolution::Missing,
        }
    }

    fn restore_delete_input(&mut self, target: Option<&str>) {
        self.mode = Mode::Compose;
        self.input.buffer = match target.filter(|value| !value.is_empty()) {
            Some(target) => format!("/delete {target}"),
            None => "/delete".to_owned(),
        };
        self.move_cursor_to_end();
    }

    pub(crate) fn delete_candidates(&self, target: &str) -> Vec<String> {
        let target = target.trim();
        let matches: Vec<_> = self
            .accounts
            .accounts
            .iter()
            .filter(|account| account.state != AccountState::Deleting)
            .filter(|account| {
                if target.is_empty() {
                    true
                } else if let Some(canonical) = canonical_logout_target(target) {
                    account.user_id.starts_with(&canonical)
                } else {
                    matrix_user_localpart(&account.user_id).is_some_and(|localpart| {
                        localpart.starts_with(target.trim_start_matches('@'))
                    })
                }
            })
            .collect();
        matches
            .iter()
            .map(|account| {
                if matches
                    .iter()
                    .filter(|candidate| candidate.user_id == account.user_id)
                    .count()
                    > 1
                {
                    account.account_id.to_string()
                } else {
                    account.user_id.clone()
                }
            })
            .collect()
    }

    pub(crate) fn active_logout_candidates(&self, target: &str) -> Vec<String> {
        let target = target.trim();
        let matches: Vec<_> = self
            .accounts
            .accounts
            .iter()
            .filter(|account| account.state == AccountState::Active)
            .filter(|account| {
                if target.is_empty() {
                    true
                } else if let Some(canonical) = canonical_logout_target(target) {
                    account.user_id.starts_with(&canonical)
                } else {
                    matrix_user_localpart(&account.user_id).is_some_and(|localpart| {
                        localpart.starts_with(target.trim_start_matches('@'))
                    })
                }
            })
            .collect();
        matches
            .iter()
            .map(|account| {
                if matches
                    .iter()
                    .filter(|candidate| candidate.user_id == account.user_id)
                    .count()
                    > 1
                {
                    account.account_id.to_string()
                } else {
                    account.user_id.clone()
                }
            })
            .collect()
    }

    pub(crate) fn active_recover_candidates(&self, target: &str) -> Vec<String> {
        self.active_account_candidates(target)
    }

    fn active_account_candidates(&self, target: &str) -> Vec<String> {
        let target = target.trim();
        let matches: Vec<_> = self
            .accounts
            .accounts
            .iter()
            .filter(|account| account.state == AccountState::Active)
            .filter(|account| {
                if target.is_empty() {
                    true
                } else if let Some(canonical) = canonical_logout_target(target) {
                    account.user_id.starts_with(&canonical)
                } else {
                    matrix_user_localpart(&account.user_id).is_some_and(|localpart| {
                        localpart.starts_with(target.trim_start_matches('@'))
                    })
                }
            })
            .collect();
        account_completion_values(&matches)
    }

    pub(crate) fn cancel_lifecycle_input(&mut self) {
        self.clear_lifecycle_input();
        self.mode = Mode::Compose;
        self.status = Status::Info(String::new());
    }

    pub(crate) fn cancel_recovery_input(&mut self, account: AccountDto, origin: RecoveryOrigin) {
        self.clear_lifecycle_input();
        self.mode = Mode::Compose;
        self.status = Status::from(match origin {
            RecoveryOrigin::PostLogin => format!("recovery skipped for {}", account.user_id),
            RecoveryOrigin::Command => format!("recovery cancelled for {}", account.user_id),
            RecoveryOrigin::BackupEnable => {
                format!("backup enable cancelled for {}", account.user_id)
            }
        });
    }

    fn clear_lifecycle_input(&mut self) {
        self.clear_input_buffer();
        self.input.logout_command_completion = None;
        self.input.recover_command_completion = None;
        self.input.backup_command_completion = None;
        self.input.delete_command_completion = None;
    }
}

fn resolve_account_matches(accounts: Vec<AccountDto>, target: &str) -> Vec<AccountDto> {
    if target.is_empty() {
        accounts
    } else if let Ok(account_id) = Uuid::parse_str(target) {
        accounts
            .into_iter()
            .filter(|account| account.account_id == account_id)
            .collect()
    } else if let Some(canonical) = canonical_logout_target(target) {
        accounts
            .into_iter()
            .filter(|account| account.user_id == canonical)
            .collect()
    } else {
        let localpart = target.trim_start_matches('@');
        accounts
            .into_iter()
            .filter(|account| matrix_user_localpart(&account.user_id) == Some(localpart))
            .collect()
    }
}

fn account_completion_values(accounts: &[&AccountDto]) -> Vec<String> {
    accounts
        .iter()
        .map(|account| {
            if accounts
                .iter()
                .filter(|candidate| candidate.user_id == account.user_id)
                .count()
                > 1
            {
                account.account_id.to_string()
            } else {
                account.user_id.clone()
            }
        })
        .collect()
}

/// Username-step prompt. Mentions the optional homeserver so users who must use
/// the hidden password prompt (e.g. a password with spaces) can still pin one.
const LOGIN_USERNAME_PROMPT: &str =
    "Matrix ID (optionally a homeserver after it): @user:example.com [hs.example.com]";

/// Make a user-supplied homeserver acceptable as Axon's `homeserver_url`: a bare
/// host gets `https://`, while an explicit scheme is left intact (so a loopback
/// dev server can be reached with `http://localhost:8008`).
fn normalize_homeserver_url(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    }
}

fn normalize_matrix_user_id(value: &str) -> Result<String, String> {
    let value = value.trim();
    let candidate = if value.starts_with('@') {
        value.to_owned()
    } else if value.contains(':') {
        format!("@{value}")
    } else if let Some((localpart, server_name)) = value.split_once('@') {
        if localpart.is_empty() || server_name.is_empty() || server_name.contains('@') {
            return Err(matrix_user_id_error());
        }
        format!("@{localpart}:{server_name}")
    } else {
        return Err(matrix_user_id_error());
    };

    OwnedUserId::try_from(candidate.as_str())
        .map(|_| candidate)
        .map_err(|_| matrix_user_id_error())
}

fn canonical_logout_target(value: &str) -> Option<String> {
    let value = value.trim();
    (value.contains(':') || (!value.starts_with('@') && value.contains('@')))
        .then(|| normalize_matrix_user_id(value).ok())
        .flatten()
}

fn matrix_user_id_error() -> String {
    "enter a Matrix ID as @name:domain, name:domain, or name@domain".to_owned()
}

fn matrix_user_localpart(user_id: &str) -> Option<&str> {
    user_id
        .strip_prefix('@')?
        .split_once(':')
        .map(|(local, _)| local)
}

fn lifecycle_success_status(action: &str, user_id: &str, warning: Option<String>) -> Status {
    Status::from(match warning {
        Some(warning) => format!("{action}: {user_id}; {warning}"),
        None => format!("{action}: {user_id}"),
    })
}

/// Status for a completed login. An `already_active` account is the server's
/// idempotent no-op: nothing changed and the password was never consulted, so
/// say so rather than implying a fresh authentication succeeded.
fn lifecycle_login_status(already_active: bool, user_id: &str, warning: Option<String>) -> Status {
    let summary = if already_active {
        format!("already logged in: {user_id} (no changes)")
    } else {
        format!("logged in: {user_id}")
    };
    Status::from(match warning {
        Some(warning) => format!("{summary}; {warning}"),
        None => summary,
    })
}

fn backup_enable_success_status(
    user_id: &str,
    action: BackupAction,
    warning: Option<String>,
) -> Status {
    let summary = backup_action_summary(user_id, action);
    Status::from(match warning {
        Some(warning) => format!("{summary}; {warning}"),
        None => summary,
    })
}

fn backup_action_summary(user_id: &str, action: BackupAction) -> String {
    match action {
        BackupAction::Joined => format!("joined existing megolm backup: {user_id}"),
        BackupAction::Enabled => format!("enabled megolm backup: {user_id}"),
        BackupAction::ExportPending => {
            format!("megolm backup export pending for {user_id}; retry /backup enable")
        }
        BackupAction::Failed => {
            format!("megolm backup enable failed for {user_id}; retry /backup enable")
        }
        BackupAction::AlreadyUploading => {
            format!("already uploading megolm keys to backup: {user_id}")
        }
    }
}

fn recovery_success_status(response: &RecoverResponse, warning: Option<String>) -> Status {
    let account = &response.account;
    let verification = match account.verified {
        Some(true) => "device verified",
        Some(false) => "device remains unverified",
        None => "device verification unavailable",
    };
    let mut lines = vec![format!(
        "4S secret storage imported: {} ({verification})",
        account.user_id
    )];
    lines.extend(account.backup.status_lines());
    lines.push(match response.backup_action {
        Some(action) => backup_action_summary(&account.user_id, action),
        None => "megolm backup action unavailable from this server".to_owned(),
    });
    lines.push(match &response.redecrypt {
        Some(stats) => {
            let explanation = if stats.timed_out {
                "; timed out (incomplete)"
            } else if stats.attempted < stats.selected {
                "; incomplete: some selected messages were not attempted"
            } else if stats.selected == 0 {
                "; no stored messages to re-decrypt"
            } else {
                ""
            };
            format!(
                "stored-message re-decryption: {} selected, {} attempted, {} decrypted, {} still pending{}",
                stats.selected,
                stats.attempted,
                stats.decrypted,
                stats.still_pending,
                explanation
            )
        }
        None => "stored-message re-decryption results unavailable from this server".to_owned(),
    });
    if let Some(warning) = warning {
        lines.push(warning);
    }
    Status::from(lines.join("\n"))
}

fn should_offer_post_login_recovery(already_active: bool, verified: Option<bool>) -> bool {
    !already_active && verified != Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::AxonClient;
    use crate::app::{Mode, RecoveryOrigin};
    use crate::config::TuiConfig;

    #[test]
    fn normalizes_supported_matrix_username_forms() {
        assert_eq!(
            normalize_matrix_user_id("@alice:example.com").unwrap(),
            "@alice:example.com"
        );
        assert_eq!(
            normalize_matrix_user_id("alice:example.com").unwrap(),
            "@alice:example.com"
        );
        assert_eq!(
            normalize_matrix_user_id("alice@example.com").unwrap(),
            "@alice:example.com"
        );
    }

    #[test]
    fn rejects_login_localpart_without_server() {
        assert!(normalize_matrix_user_id("alice").is_err());
        assert!(normalize_matrix_user_id("@alice").is_err());
    }

    #[tokio::test]
    async fn recovery_failure_is_queued_for_overflow_handling() {
        let mut app = App::new(
            AxonClient::new("http://127.0.0.1:8080".to_owned(), None),
            None,
            TuiConfig::test_default(),
            ratatui_image::picker::Picker::halfblocks(),
        );

        app.handle_lifecycle_outcome(LifecycleOutcome::Recover {
            account_id: Uuid::from_u128(1),
            user_id: "@alice:example.com".to_owned(),
            result: Err("the recovery key was rejected by Axon".to_owned()),
        })
        .await;

        assert_eq!(
            app.pending_command_response.as_deref(),
            Some("recovery failed for @alice:example.com: the recovery key was rejected by Axon")
        );
    }

    #[tokio::test]
    async fn logout_ready_keeps_only_active_accounts_in_pane() {
        let mut app = App::new(
            AxonClient::new("http://127.0.0.1:8080".to_owned(), None),
            None,
            TuiConfig::test_default(),
            ratatui_image::picker::Picker::halfblocks(),
        );

        let mk = |n: u128, user: &str, state| AccountDto {
            account_id: Uuid::from_u128(n),
            user_id: user.to_owned(),
            state,
            device_id: None,
            verified: Some(false),
            own_identity_changed: false,
            session_rejected_at: None,
            backup: Default::default(),
            media_upload_limit: None,
        };
        // Two active and one deactivated account come back from list_accounts.
        // Empty target resolves to Ambiguous (two active), so the handler stops
        // after populating the pane — exactly the window where the flash occurred.
        app.handle_lifecycle_outcome(LifecycleOutcome::LogoutReady {
            target: None,
            result: Ok(vec![
                mk(1, "@alice:example.com", AccountState::Active),
                mk(2, "@bob:example.com", AccountState::Deactivated),
                mk(3, "@carol:example.com", AccountState::Active),
            ]),
        })
        .await;

        // The deactivated account must not appear in the account pane.
        let shown: Vec<&str> = app
            .accounts
            .accounts
            .iter()
            .map(|a| a.user_id.as_str())
            .collect();
        assert_eq!(shown, ["@alice:example.com", "@carol:example.com"]);
        assert!(app
            .accounts
            .accounts
            .iter()
            .all(|a| a.state == AccountState::Active));
        // Resolving a target has not changed who is active yet.
        assert!(!app.invites_fetch_inflight);
    }

    #[tokio::test]
    async fn an_account_change_refreshes_pending_invites() {
        let mut app = App::new(
            AxonClient::new("http://127.0.0.1:1".to_owned(), None),
            None,
            TuiConfig::test_default(),
            ratatui_image::picker::Picker::halfblocks(),
        );
        let warning = app.refresh_after_lifecycle_change().await;
        assert!(warning.is_some());
        assert!(app.invites_fetch_inflight);
    }

    #[test]
    fn login_status_distinguishes_no_op_from_fresh_login() {
        assert_eq!(
            lifecycle_login_status(false, "@alice:example.com", None).text(false),
            "logged in: @alice:example.com"
        );
        assert_eq!(
            lifecycle_login_status(true, "@alice:example.com", None).text(false),
            "already logged in: @alice:example.com (no changes)"
        );
        assert_eq!(
            lifecycle_login_status(
                true,
                "@alice:example.com",
                Some("room refresh failed".to_owned())
            )
            .text(false),
            "already logged in: @alice:example.com (no changes); room refresh failed"
        );
    }

    #[test]
    fn post_login_recovery_is_offered_only_after_changed_unverified_login() {
        assert!(should_offer_post_login_recovery(false, Some(false)));
        assert!(should_offer_post_login_recovery(false, None));
        assert!(!should_offer_post_login_recovery(false, Some(true)));
        assert!(!should_offer_post_login_recovery(true, Some(false)));
    }

    #[test]
    fn recovery_success_separates_import_verification_backup_and_decryption() {
        for (verified, verification) in [
            (Some(true), "device verified"),
            (Some(false), "device remains unverified"),
            (None, "device verification unavailable"),
        ] {
            let response: RecoverResponse = serde_json::from_value(serde_json::json!({
                "account_id": Uuid::nil(), "user_id": "@alice:example.com",
                "state": "active", "verified": verified,
                "backup": {"exists_on_server": false},
                "backup_action": "failed",
                "redecrypt": {
                    "selected": 11, "attempted": 7, "decrypted": 3,
                    "still_pending": 8, "timed_out": true
                }
            }))
            .unwrap();
            let status = recovery_success_status(&response, Some("room refresh failed".to_owned()))
                .text(false);
            assert!(status.starts_with(&format!(
                "4S secret storage imported: @alice:example.com ({verification})"
            )));
            assert!(status.contains("megolm backup: none on homeserver"));
            assert!(status.contains("megolm backup enable failed"));
            assert!(status.contains(
                "11 selected, 7 attempted, 3 decrypted, 8 still pending; timed out (incomplete)"
            ));
            assert!(status.ends_with("room refresh failed"));
            assert!(!status.contains("recovered encryption keys"));
        }
    }

    #[test]
    fn recovery_success_reports_backup_actions_even_when_no_message_decrypted() {
        for (action, expected) in [
            ("joined", "joined existing megolm backup"),
            ("enabled", "enabled megolm backup"),
            (
                "already_uploading",
                "already uploading megolm keys to backup",
            ),
            ("export_pending", "megolm backup export pending"),
            ("failed", "megolm backup enable failed"),
        ] {
            let response: RecoverResponse = serde_json::from_value(serde_json::json!({
                "account_id": Uuid::nil(), "user_id": "@alice:example.com",
                "state": "active", "verified": true,
                "backup": {"exists_on_server": true},
                "backup_action": action,
                "redecrypt": {
                    "selected": 0, "attempted": 0, "decrypted": 0,
                    "still_pending": 0, "timed_out": false
                }
            }))
            .unwrap();
            let status = recovery_success_status(&response, None).text(false);
            assert!(status.contains(expected), "{action}: {status}");
            assert!(status.contains("0 selected, 0 attempted, 0 decrypted, 0 still pending"));
            assert!(status.contains("no stored messages to re-decrypt"));
            assert!(!status.contains("timed out"));
            assert!(!status.contains("recovered encryption keys"));
        }
    }

    #[test]
    fn recovery_success_reports_unavailable_results_from_older_servers() {
        let response: RecoverResponse = serde_json::from_value(serde_json::json!({
            "account_id": Uuid::nil(), "user_id": "@alice:example.com",
            "state": "active", "verified": true
        }))
        .unwrap();
        let status = recovery_success_status(&response, None).text(false);
        assert!(status.contains("megolm backup: existence unknown"));
        assert!(status.contains("megolm backup action unavailable from this server"));
        assert!(
            status.contains("stored-message re-decryption results unavailable from this server")
        );
        assert!(!status.contains("0 decrypted"));
        assert!(!status.contains("recovered encryption keys"));
    }

    #[test]
    fn recovery_success_explains_partial_attempts_without_a_timeout() {
        let response: RecoverResponse = serde_json::from_value(serde_json::json!({
            "account_id": Uuid::nil(), "user_id": "@alice:example.com", "state": "active",
            "redecrypt": {"selected": 10, "attempted": 2, "decrypted": 1,
                "still_pending": 9, "timed_out": false}
        }))
        .unwrap();
        let status = recovery_success_status(&response, None).text(false);
        assert!(status.contains("10 selected, 2 attempted, 1 decrypted, 9 still pending"));
        assert!(status.contains("incomplete: some selected messages were not attempted"));
        assert!(!status.contains("timed out"));
    }

    #[test]
    fn backup_enable_success_reports_action() {
        assert_eq!(
            backup_enable_success_status("@alice:example.com", BackupAction::Enabled, None)
                .text(false),
            "enabled megolm backup: @alice:example.com"
        );
        assert_eq!(
            backup_enable_success_status("@alice:example.com", BackupAction::Joined, None)
                .text(false),
            "joined existing megolm backup: @alice:example.com"
        );
        assert_eq!(
            backup_enable_success_status("@alice:example.com", BackupAction::ExportPending, None)
                .text(false),
            "megolm backup export pending for @alice:example.com; retry /backup enable"
        );
        assert_eq!(
            backup_enable_success_status(
                "@alice:example.com",
                BackupAction::AlreadyUploading,
                None
            )
            .text(false),
            "already uploading megolm keys to backup: @alice:example.com"
        );
    }

    #[tokio::test]
    async fn backup_enable_ready_refuses_unverified_account() {
        let mut app = App::new(
            AxonClient::new("http://127.0.0.1:8080".to_owned(), None),
            None,
            TuiConfig::test_default(),
            ratatui_image::picker::Picker::halfblocks(),
        );
        let mut account = AccountDto {
            account_id: Uuid::from_u128(1),
            user_id: "@alice:example.com".to_owned(),
            state: AccountState::Active,
            device_id: None,
            verified: Some(false),
            own_identity_changed: false,
            session_rejected_at: None,
            backup: Default::default(),
            media_upload_limit: None,
        };

        app.handle_lifecycle_outcome(LifecycleOutcome::BackupEnableReady {
            target: None,
            result: Ok(vec![account.clone()]),
        })
        .await;

        assert_eq!(app.mode, Mode::Compose);
        assert!(app
            .status
            .text(false)
            .contains("account is not verified; recover or verify first"));

        account.verified = Some(true);
        app.handle_lifecycle_outcome(LifecycleOutcome::BackupEnableReady {
            target: None,
            result: Ok(vec![account.clone()]),
        })
        .await;

        assert!(matches!(
            app.mode,
            Mode::RecoveryKey {
                origin: RecoveryOrigin::BackupEnable,
                ..
            }
        ));
        assert!(app.status.text(false).contains("kicks upload only"));
    }

    #[tokio::test]
    async fn backup_enable_failure_is_queued_for_overflow_handling() {
        let mut app = App::new(
            AxonClient::new("http://127.0.0.1:8080".to_owned(), None),
            None,
            TuiConfig::test_default(),
            ratatui_image::picker::Picker::halfblocks(),
        );

        app.handle_lifecycle_outcome(LifecycleOutcome::BackupEnable {
            user_id: "@alice:example.com".to_owned(),
            result: Err("conflict: account is not verified; recover or verify first".to_owned()),
        })
        .await;

        assert_eq!(
            app.pending_command_response.as_deref(),
            Some(
                "backup enable failed for @alice:example.com: conflict: account is not verified; recover or verify first"
            )
        );
    }

    #[test]
    fn normalizes_homeserver_url_scheme() {
        // Bare host gains https://; an explicit scheme is preserved so loopback
        // dev servers can stay on http://.
        assert_eq!(
            normalize_homeserver_url("homeserver.example.org"),
            "https://homeserver.example.org"
        );
        assert_eq!(
            normalize_homeserver_url("  matrix.example.org  "),
            "https://matrix.example.org"
        );
        assert_eq!(
            normalize_homeserver_url("https://matrix.example.org"),
            "https://matrix.example.org"
        );
        assert_eq!(
            normalize_homeserver_url("http://localhost:8008"),
            "http://localhost:8008"
        );
    }

    #[test]
    fn canonicalizes_logout_targets_with_server_information() {
        assert_eq!(
            canonical_logout_target("@alice:example.com").as_deref(),
            Some("@alice:example.com")
        );
        assert_eq!(
            canonical_logout_target("alice:example.com").as_deref(),
            Some("@alice:example.com")
        );
        assert_eq!(
            canonical_logout_target("alice@example.com").as_deref(),
            Some("@alice:example.com")
        );
        assert_eq!(canonical_logout_target("alice"), None);
        assert_eq!(canonical_logout_target("@alice"), None);
    }
}
