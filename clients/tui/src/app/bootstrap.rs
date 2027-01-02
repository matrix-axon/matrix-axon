//! Non-blocking startup (issue #189).
//!
//! The TUI used to run five sequential `await`s — accounts, rooms, read
//! markers, the first timeline, drafts — on the main task *before* the first
//! `terminal.draw`. Nothing was painted and no key was handled until all five
//! finished, so connecting to a server with thousands of rooms looked like a
//! hang rather than a load.
//!
//! Startup is now a chain of stages driven by [`BootstrapOutcome`]s: each
//! stage's network work is spawned, its result comes back through the main
//! loop's channel, and the loop draws between every stage. The ordering the
//! stages need is preserved by construction — a stage is only spawned from the
//! previous stage's handler — rather than by five awaits in a row:
//!
//! 1. **Accounts.** Nothing else can be account-scoped until these land.
//! 2. **Rooms.** Needs the account list to drop rooms belonging to logged-out
//!    accounts, and it is what picks the launch room.
//! 3. **Device state** (read markers *and* drafts, one concurrent batch).
//! 4. **Space selection**, when there are joined spaces: hydrate their order
//!    and the first group's membership before choosing the first leaf.
//! 5. **The launch room's timeline**, once markers are applied.
//!
//! The flat launch stays an await. The space launch uses the sidebar worker.
//! Read markers must be in place before either launch installs its timeline,
//! or the marker that installation fabricates wins
//! the monotonic merge and permanently discards the real one (ADR 0048/0089).
//! A launch loads one bounded timeline page; membership reads use the bounded
//! space worker pool.
//!
//! The [`BootstrapOutcome::Rooms`] stage doubles as the post-startup room
//! refresh: a live frame for an unknown room asks for one, and requests are
//! coalesced so a backlog of such frames cannot stack up N full room fetches.
//!
//! Pending invites are fetched beside the room list, on this same channel.
//! That read does not advance startup. The rooms outcome is still what moves
//! the chain on to device state.

use std::future::Future;
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::api::{
    AccountDto, ApiError, AxonClient, DeviceStateDto, InviteListSnapshot, RoomListSnapshot,
};

use super::drafts::DRAFTS_NAMESPACE;
use super::read_markers::READ_MARKERS_NAMESPACE;
use super::{App, RoomKey, Status};

const ACCOUNT_REFRESH_RETRY_DELAY: Duration = Duration::from_secs(30);

/// One merged device-state read per account, for a single namespace.
pub(crate) type DeviceStateReads = Vec<(Uuid, Result<DeviceStateDto, ApiError>)>;

/// A completed startup stage, applied by the main loop.
pub(crate) enum BootstrapOutcome {
    Accounts(Result<Vec<AccountDto>, ApiError>),
    AccountRefresh {
        generation: u64,
        result: Result<Vec<AccountDto>, ApiError>,
    },
    IdentityAcknowledged {
        room: RoomKey,
        result: Result<(), ApiError>,
    },
    Keyword(super::keywords::KeywordOutcome),
    /// A `/packs` read or switch finished.
    ImagePacks(super::image_packs::ImagePacksOutcome),
    /// Also delivers post-startup refreshes; see the module docs.
    Rooms(Result<RoomListSnapshot, ApiError>),
    DeviceState {
        markers: DeviceStateReads,
        drafts: DeviceStateReads,
    },
    /// A pending-invite list. Applied whenever it arrives. It does not advance
    /// [`BootstrapStage`].
    Invites(Result<InviteListSnapshot, ApiError>),
}

/// How far startup has got. Rendered in the rooms-panel title so a slow first
/// connect shows progress rather than an empty list that reads as "no rooms".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BootstrapStage {
    Accounts,
    Rooms,
    DeviceState,
    Spaces,
    Done,
}

impl BootstrapStage {
    /// The label for the rooms-panel title, or `None` once startup is complete.
    pub(crate) fn label(self) -> Option<&'static str> {
        match self {
            Self::Accounts => Some("connecting"),
            Self::Rooms => Some("loading rooms"),
            Self::DeviceState => Some("loading read state"),
            Self::Spaces => Some("loading spaces"),
            Self::Done => None,
        }
    }

    pub(crate) fn is_done(self) -> bool {
        self == Self::Done
    }
}

/// Read one device-state namespace for every account, concurrently.
///
/// Sequential would cost `accounts × RTT` on a path that used to block the
/// event loop; this is the shape the draft read already used.
async fn read_namespace(
    client: &AxonClient,
    device_id: Uuid,
    account_ids: &[Uuid],
    namespace: &str,
) -> DeviceStateReads {
    let reads = account_ids.iter().map(|account_id| {
        let client = client.clone();
        let account_id = *account_id;
        async move {
            (
                account_id,
                client
                    .get_device_state(device_id, account_id, namespace)
                    .await,
            )
        }
    });
    futures_util::future::join_all(reads).await
}

#[derive(Default)]
pub(super) struct AccountRefresh {
    pub(super) generation: u64,
    inflight: bool,
    dirty: bool,
    retry_at: Option<Instant>,
}

impl App {
    pub(crate) fn request_account_refresh(&mut self) {
        if self.bootstrap_tx.is_none() {
            return;
        }
        if self.bootstrap == BootstrapStage::Accounts || self.account_refresh.inflight {
            self.account_refresh.dirty = true;
            return;
        }
        self.account_refresh.inflight = true;
        self.account_refresh.dirty = false;
        self.account_refresh.retry_at = None;
        let generation = self.account_refresh.generation;
        let client = self.client.clone();
        self.spawn_bootstrap(async move {
            BootstrapOutcome::AccountRefresh {
                generation,
                result: client.list_accounts().await,
            }
        });
    }

    pub(crate) fn poll_account_refresh(&mut self, now: Instant) {
        if self
            .account_refresh
            .retry_at
            .is_some_and(|retry_at| now >= retry_at)
        {
            self.request_account_refresh();
        }
    }

    /// Spawn `work` and deliver its outcome to the main loop.
    pub(super) fn spawn_bootstrap<F>(&self, work: F)
    where
        F: Future<Output = BootstrapOutcome> + Send + 'static,
    {
        let Some(tx) = self.bootstrap_tx.clone() else {
            return;
        };
        tokio::spawn(async move {
            let _ = tx.send(work.await);
        });
    }

    /// Record how long the stage that just finished took, and start the clock
    /// for the next one.
    pub(super) fn note_stage_elapsed(&mut self, stage: &'static str) {
        let now = std::time::Instant::now();
        let elapsed = now.saturating_duration_since(self.bootstrap_stage_started);
        self.bootstrap_stage_started = now;
        self.bootstrap_timings.push((stage, elapsed));
    }

    /// Kick off stage 1. Called once, before the event loop starts drawing.
    pub(crate) fn start_bootstrap(&mut self) {
        self.bootstrap = BootstrapStage::Accounts;
        self.bootstrap_stage_started = std::time::Instant::now();
        let client = self.client.clone();
        self.spawn_bootstrap(
            async move { BootstrapOutcome::Accounts(client.list_accounts().await) },
        );
    }

    /// Ask for a fresh room list, coalescing concurrent requests.
    ///
    /// A WS backlog can produce many "room I don't know" frames at once; each
    /// used to `await` a full unpaginated `GET /v1/rooms` on the main task and
    /// re-trigger the per-room title fan-out. At most one fetch is in flight,
    /// and at most one more is remembered behind it.
    pub(crate) fn request_rooms_refresh(&mut self) {
        self.request_rooms(false);
    }

    /// The same for a refresh nobody asked for, such as after a sign-in in
    /// another client. "refreshed N rooms" would only replace what the status
    /// line says, the result of a command for example.
    pub(crate) fn request_quiet_rooms_refresh(&mut self) {
        self.request_rooms(true);
    }

    fn request_rooms(&mut self, quiet: bool) {
        if self.rooms_fetch_inflight {
            // One fetch serves every request behind it, and reports if any of
            // them wants it to.
            self.rooms_fetch_again_quiet =
                quiet && (self.rooms_fetch_again_quiet || !self.rooms_fetch_again);
            self.rooms_fetch_again = true;
            return;
        }
        self.rooms_fetch_inflight = true;
        self.rooms_fetch_quiet = quiet;
        self.rooms_fetch_had_selection = self.selected_room().is_some();
        let client = self.client.clone();
        let account_filter = self.account_filter;
        self.spawn_bootstrap(async move {
            BootstrapOutcome::Rooms(client.list_rooms(account_filter).await)
        });
    }

    /// Spaces, rooms, and pending invites.
    ///
    /// `/refresh` and the refresh shortcut both call this, so one of them
    /// cannot grow a list the other forgets.
    pub(crate) fn refresh_lists(&mut self) {
        self.refresh_room_info(std::time::Instant::now());
        self.refresh_space_children(std::time::Instant::now());
        self.refresh_image_packs();
        self.request_account_refresh();
        self.refresh_spaces();
        self.request_rooms_refresh();
        self.request_invites_refresh();
    }

    /// Record a `Connected` live frame, returning whether it warrants a
    /// device-state re-read.
    ///
    /// Exactly the first frame is skipped: startup's own device-state fetch is
    /// already covering that state, so re-reading it there is duplicate work.
    /// Every later frame is a genuine reconnect, and the lossy bus may have
    /// dropped `device_state` frames while the socket was down (ADR 0048).
    ///
    /// This deliberately does not key on startup being finished. On a slow
    /// server the room stage alone can run for tens of seconds, long enough for
    /// the socket to drop and reconnect before the DeviceState stage lands, and
    /// those reconnects need the re-read exactly as much as later ones (#210).
    pub(crate) fn note_connected_frame(&mut self) -> bool {
        let warrants_reread = self.seen_first_connect;
        self.seen_first_connect = true;
        warrants_reread
    }

    /// Re-read both device-state namespaces for every known account.
    ///
    /// Used by startup and by every WS (re)connect — the lossy bus may have
    /// dropped `device_state` frames while the socket was down (ADR 0048).
    ///
    /// Coalesced like [`Self::request_rooms_refresh`], and for a sharper reason
    /// than saving a request. `apply_draft_reads` treats the merged view as
    /// authoritative and drops local keys the fetch omits, so two overlapping
    /// reads whose outcomes land out of order would let the *older* view delete
    /// a draft the newer one had just installed — silent data loss. The old
    /// code awaited this on the main task, which serialised it for free; making
    /// it a spawn (#189) removed that guarantee, and allowing reconnect
    /// re-reads during bootstrap (#210) made overlap reachable. One in flight,
    /// at most one remembered behind it, so outcomes arrive in dispatch order.
    pub(crate) fn request_device_state(&mut self) {
        if self.device_state_inflight {
            self.device_state_again = true;
            return;
        }
        self.device_state_inflight = true;
        // Writes from here on are newer than the view this fetch will return,
        // so the merge must not treat them as keys the server tombstoned.
        self.drafts_written_since_fetch.clear();
        let client = self.client.clone();
        let device_id = self.device_id;
        let account_ids: Vec<Uuid> = self
            .accounts
            .accounts
            .iter()
            .map(|a| a.account_id)
            .collect();
        self.spawn_bootstrap(async move {
            let (markers, drafts) = tokio::join!(
                read_namespace(&client, device_id, &account_ids, READ_MARKERS_NAMESPACE),
                read_namespace(&client, device_id, &account_ids, DRAFTS_NAMESPACE),
            );
            BootstrapOutcome::DeviceState { markers, drafts }
        });
    }

    /// Apply one completed stage and start the next.
    pub(crate) async fn handle_bootstrap_outcome(&mut self, outcome: BootstrapOutcome) {
        match outcome {
            BootstrapOutcome::Accounts(result) => {
                match result {
                    Ok(accounts) => self.apply_account_refresh(accounts),
                    Err(err) => {
                        self.status = Status::from(format!("account refresh failed: {err}"));
                    }
                }
                self.note_stage_elapsed("accounts");
                // Advance even on failure: a server that cannot list accounts
                // still has rooms worth trying, and a stuck stage would leave
                // the panel saying "connecting" forever.
                self.bootstrap = BootstrapStage::Rooms;
                if self.account_refresh.dirty {
                    self.request_account_refresh();
                }
                self.request_rooms_refresh();
                self.request_invites_refresh();
            }
            BootstrapOutcome::AccountRefresh { generation, result } => {
                self.account_refresh.inflight = false;
                // An invalidation or lifecycle snapshot during the read wins.
                if self.account_refresh.dirty || generation != self.account_refresh.generation {
                    self.request_account_refresh();
                } else {
                    match result {
                        Ok(accounts) => {
                            let inactive = self.accounts.inactive_ids.clone();
                            self.set_accounts(accounts);
                            // A room list that arrived before this read was
                            // filtered by the old set of active accounts.
                            if inactive != self.accounts.inactive_ids {
                                self.request_quiet_rooms_refresh();
                            }
                        }
                        Err(err) => {
                            if err.is_transient() {
                                self.account_refresh.retry_at =
                                    Some(Instant::now() + ACCOUNT_REFRESH_RETRY_DELAY);
                            }
                            if !self.is_mid_command() && matches!(self.status, Status::Debug(_)) {
                                self.status =
                                    Status::Debug(format!("account refresh failed: {err}"));
                            }
                        }
                    }
                }
            }
            BootstrapOutcome::IdentityAcknowledged { room, result } => {
                self.apply_room_identity_action(room, result);
            }
            BootstrapOutcome::Keyword(outcome) => self.apply_keyword_outcome(outcome),
            BootstrapOutcome::ImagePacks(outcome) => self.apply_image_packs_outcome(outcome),
            BootstrapOutcome::Rooms(result) => {
                // Keep this read marked in flight while applying it so overflow
                // recovery queues behind it without replacing its selection flag.
                let quiet = self.rooms_fetch_quiet;
                match result {
                    Ok(rooms) => self.apply_room_snapshot(rooms, quiet),
                    Err(err) => {
                        // Permit the next overflow frame to retry after failure.
                        self.title_update_overflow = None;
                        // A join watch owns the status line. A failed read is
                        // not evidence the room joined, and a 504's status
                        // must not grow the word "failed".
                        if !self.is_mid_command() && self.pending_join_open.is_none() {
                            self.status = Status::from(format!("room refresh failed: {err}"));
                        }
                        self.retire_pending_join_open_after_failed_read();
                    }
                }
                self.rooms_fetch_inflight = false;
                // Decide this before any coalesced re-request goes out:
                // `request_rooms_refresh` re-reads the selection into
                // `rooms_fetch_had_selection` for the fetch it dispatches, and
                // the fetch that just landed is the one whose flag this needs.
                // Reading it after the re-dispatch sees the *new* fetch's value
                // — `true`, because this refresh just made a selection — and
                // silently skips the timeline load (#201 review).
                let revealed_first_selection = self.bootstrap.is_done()
                    && !self.rooms_fetch_had_selection
                    && self.selected_room().is_some();
                if self.rooms_fetch_again {
                    self.rooms_fetch_again = false;
                    self.request_rooms(self.rooms_fetch_again_quiet);
                }
                if self.bootstrap == BootstrapStage::Rooms {
                    self.note_stage_elapsed("rooms");
                    self.bootstrap = BootstrapStage::DeviceState;
                    self.request_device_state();
                } else if revealed_first_selection {
                    // A refresh revealed the first room this session: open it,
                    // as the inline refresh path used to.
                    self.open_selected_timeline(quiet).await;
                } else {
                    self.open_replacement_room(quiet).await;
                }
            }
            BootstrapOutcome::DeviceState { markers, drafts } => {
                self.device_state_inflight = false;
                // Markers before the first timeline load: see the module docs.
                self.apply_read_marker_reads(markers);
                self.apply_draft_reads(drafts);
                if self.device_state_again {
                    self.device_state_again = false;
                    self.request_device_state();
                }
                if self.bootstrap == BootstrapStage::DeviceState {
                    self.note_stage_elapsed("device state");
                    if self.space_launch_pending() {
                        self.bootstrap = BootstrapStage::Spaces;
                        self.finish_space_launch(std::time::Instant::now());
                    } else {
                        self.bootstrap = BootstrapStage::Done;
                        self.load_selected_timeline().await;
                        self.note_stage_elapsed("first timeline");
                    }
                }
            }
            BootstrapOutcome::Invites(result) => {
                // Keep the in-flight flag set while applying so live maps are
                // still the ones this fetch owns. The flag drops after.
                self.apply_invite_fetch(result);
                self.invites_fetch_inflight = false;
                if self.invites_fetch_again {
                    self.invites_fetch_again = false;
                    self.request_invites_refresh();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TuiConfig;
    use ratatui_image::picker::Picker;
    use tokio::sync::mpsc;

    fn app() -> (App, mpsc::UnboundedReceiver<BootstrapOutcome>) {
        let mut app = App::new(
            AxonClient::new("http://127.0.0.1:1".to_owned(), None),
            None,
            TuiConfig::test_default(),
            Picker::halfblocks(),
        );
        let (tx, rx) = mpsc::unbounded_channel();
        app.set_bootstrap_sender(tx);
        (app, rx)
    }

    #[tokio::test]
    async fn background_account_refresh_preserves_an_explicit_all_selection() {
        use crate::app::AccountSelection;

        let (mut app, _rx) = app();
        let account_id = Uuid::new_v4();
        app.account_filter = Some(account_id);
        let account = AccountDto {
            account_id,
            user_id: "@alice:example.com".to_owned(),
            state: crate::api::AccountState::Active,
            device_id: None,
            verified: None,
            own_identity_changed: false,
            session_rejected_at: None,
            backup: Default::default(),
            media_upload_limit: None,
        };
        app.handle_bootstrap_outcome(BootstrapOutcome::Accounts(Ok(vec![account.clone()])))
            .await;
        assert_eq!(app.accounts.selected, AccountSelection::Account(0));
        app.accounts.selected = AccountSelection::All;

        let mut updated = account;
        updated.own_identity_changed = true;
        app.handle_bootstrap_outcome(BootstrapOutcome::AccountRefresh {
            generation: app.account_refresh.generation,
            result: Ok(vec![updated]),
        })
        .await;
        assert_eq!(app.accounts.selected, AccountSelection::All);
        assert!(app.accounts.accounts[0].own_identity_changed);
    }

    #[tokio::test]
    async fn transient_background_account_refresh_retries_after_the_delay() {
        let (mut app, _rx) = app();
        app.bootstrap = BootstrapStage::Done;
        app.request_account_refresh();
        let generation = app.account_refresh.generation;
        app.handle_bootstrap_outcome(BootstrapOutcome::AccountRefresh {
            generation,
            result: Err(ApiError::Request("request timed out".to_owned())),
        })
        .await;
        let retry_at = app.account_refresh.retry_at.unwrap();
        app.poll_account_refresh(retry_at - Duration::from_millis(1));
        assert!(!app.account_refresh.inflight);
        app.poll_account_refresh(retry_at);
        assert!(app.account_refresh.inflight);
        assert!(app.account_refresh.retry_at.is_none());
        app.handle_bootstrap_outcome(BootstrapOutcome::AccountRefresh {
            generation,
            result: Ok(Vec::new()),
        })
        .await;
        assert!(!app.account_refresh.inflight);
        assert!(app.account_refresh.retry_at.is_none());
    }

    /// The stages advance in order, each one starting the next. The ordering is
    /// what protects the read-marker invariant: device state must be applied
    /// before the launch room's timeline load fabricates a marker of its own.
    #[tokio::test]
    async fn stages_advance_in_order() {
        let (mut app, _rx) = app();
        assert_eq!(app.bootstrap, BootstrapStage::Accounts);

        app.handle_bootstrap_outcome(BootstrapOutcome::Accounts(Ok(Vec::new())))
            .await;
        assert_eq!(app.bootstrap, BootstrapStage::Rooms);
        assert!(
            app.rooms_fetch_inflight,
            "the accounts stage should start the room fetch"
        );

        app.handle_bootstrap_outcome(BootstrapOutcome::Rooms(Ok(Vec::new().into())))
            .await;
        assert_eq!(app.bootstrap, BootstrapStage::DeviceState);

        app.handle_bootstrap_outcome(BootstrapOutcome::DeviceState {
            markers: Vec::new(),
            drafts: Vec::new(),
        })
        .await;
        assert!(app.bootstrap.is_done());
        assert!(app.bootstrap.label().is_none());
    }

    /// A failed stage still advances. Leaving it parked would strand the panel
    /// on "connecting…" and never fetch the rooms, which are worth trying even
    /// when the account list read failed.
    #[tokio::test]
    async fn a_failed_stage_still_advances() {
        let (mut app, _rx) = app();
        app.handle_bootstrap_outcome(BootstrapOutcome::Accounts(Err(ApiError::Request(
            "boom".to_owned(),
        ))))
        .await;
        assert_eq!(app.bootstrap, BootstrapStage::Rooms);
        assert!(app.rooms_fetch_inflight);
    }

    /// N room refreshes while one is in flight collapse to one follow-up, not N.
    ///
    /// This is the WS-backlog case: every live frame for a room the client does
    /// not know asks for a refresh, and each used to run a full unpaginated
    /// `GET /v1/rooms` on the main task plus its per-room title fan-out (#189).
    #[tokio::test]
    async fn concurrent_room_refresh_requests_coalesce() {
        let (mut app, _rx) = app();
        app.bootstrap = BootstrapStage::Done;

        app.request_rooms_refresh();
        assert!(app.rooms_fetch_inflight);
        assert!(!app.rooms_fetch_again);

        for _ in 0..5 {
            app.request_rooms_refresh();
        }
        assert!(
            app.rooms_fetch_again,
            "further requests are remembered, not spawned"
        );

        // The in-flight fetch lands: exactly one more goes out.
        app.handle_bootstrap_outcome(BootstrapOutcome::Rooms(Ok(Vec::new().into())))
            .await;
        assert!(app.rooms_fetch_inflight);
        assert!(!app.rooms_fetch_again);

        // And that one settles with nothing queued behind it.
        app.handle_bootstrap_outcome(BootstrapOutcome::Rooms(Ok(Vec::new().into())))
            .await;
        assert!(!app.rooms_fetch_inflight);
        assert!(!app.rooms_fetch_again);
    }

    fn account(user_id: &str, ended: bool) -> AccountDto {
        AccountDto {
            account_id: Uuid::new_v4(),
            user_id: user_id.to_owned(),
            state: if ended {
                crate::api::AccountState::Deactivated
            } else {
                crate::api::AccountState::Active
            },
            device_id: None,
            verified: None,
            own_identity_changed: false,
            session_rejected_at: ended.then(|| "2026-12-26T18:00:00+00:00".to_owned()),
            backup: Default::default(),
            media_upload_limit: None,
        }
    }

    fn room_of(account: &AccountDto) -> crate::api::RoomDto {
        crate::api::RoomDto {
            account_id: account.account_id,
            ..test_room("!room:example.com")
        }
    }

    const ANNOUNCEMENT: &str = "The homeserver signed out @bob:example.com.";

    /// A session that ended while the TUI was closed. Startup's own reports,
    /// "loaded N rooms" for one, come after the account list.
    #[tokio::test]
    async fn a_session_ended_before_startup_is_announced_after_it() {
        let (mut app, _rx) = app();
        let alice = account("@alice:example.com", false);
        let bob = account("@bob:example.com", true);
        let now = Instant::now();
        app.handle_bootstrap_outcome(BootstrapOutcome::Accounts(Ok(vec![alice.clone(), bob])))
            .await;
        app.poll_ended_sessions(now);
        assert!(!app.status.text(false).starts_with(ANNOUNCEMENT));
        let rooms = vec![room_of(&alice)];
        app.handle_bootstrap_outcome(BootstrapOutcome::Rooms(Ok(rooms.into())))
            .await;
        app.poll_ended_sessions(now);
        assert_eq!(app.status.text(false), "loaded 1 rooms");

        app.handle_bootstrap_outcome(BootstrapOutcome::DeviceState {
            markers: Vec::new(),
            drafts: Vec::new(),
        })
        .await;
        assert!(app.bootstrap.is_done());
        // There is no server here, and that error is shown first.
        let now = Instant::now();
        app.poll_ended_sessions(now);
        assert!(app.status.text(false).starts_with("timeline load failed"));
        app.poll_ended_sessions(now + crate::app::ENDED_SESSION_PAUSE);
        assert!(app.status.text(false).starts_with(ANNOUNCEMENT));
    }

    /// The frame starts an account read and a room read, which end in either
    /// order. Neither may hide the announcement, or say anything of its own.
    #[tokio::test]
    async fn a_live_sign_out_is_announced_whichever_read_ends_first() {
        for rooms_first in [false, true] {
            let (mut app, alice, mut bob) = app_in_bobs_room().await;

            assert_eq!(
                app.handle_live_frame(crate::api::LiveFrame::AccountStateChanged),
                crate::app::LiveFrameAction::None
            );
            assert!(app.rooms_fetch_inflight && app.account_refresh.inflight);
            assert!(app.invites_fetch_inflight);

            bob.state = crate::api::AccountState::Deactivated;
            bob.session_rejected_at = Some("2026-12-26T18:00:00+00:00".to_owned());
            let now = Instant::now();
            for rooms in [rooms_first, !rooms_first] {
                let outcome = if rooms {
                    BootstrapOutcome::Rooms(Ok(vec![room_of(&alice)].into()))
                } else {
                    BootstrapOutcome::AccountRefresh {
                        generation: app.account_refresh.generation,
                        result: Ok(vec![alice.clone(), bob.clone()]),
                    }
                };
                app.handle_bootstrap_outcome(outcome).await;
                if app.rooms_fetch_inflight {
                    app.poll_ended_sessions(now);
                }
                assert_eq!(app.status.text(false), "logged out @carol:example.com");
            }
            // The one that the changed set of accounts asked for.
            assert!(app.rooms_fetch_inflight);
            app.handle_bootstrap_outcome(BootstrapOutcome::Rooms(Ok(vec![room_of(&alice)].into())))
                .await;
            assert!(!app.rooms_fetch_inflight);
            assert_eq!(app.status.text(false), "logged out @carol:example.com");
            app.poll_ended_sessions(now);
            assert!(app.status.text(false).starts_with(ANNOUNCEMENT));
        }
    }

    /// Answers every request, whatever its order: a timeline with one message,
    /// or an empty list.
    async fn timeline_stub(event: serde_json::Value) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buffer = [0_u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match socket.read(&mut buffer).await {
                        Ok(read) if read > 0 => request.extend_from_slice(&buffer[..read]),
                        _ => break,
                    }
                }
                let line = String::from_utf8_lossy(&request);
                let data = if line.lines().next().unwrap_or("").contains("/timeline") {
                    serde_json::json!({ "events": [event], "next_cursor": null })
                } else {
                    serde_json::json!([])
                };
                let body = serde_json::json!({ "data": data }).to_string();
                let _ = socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                             content-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });
        format!("http://{address}")
    }

    /// Bob's room is selected, and Bob's session ends. Alice's is the next one.
    async fn app_in_bobs_room() -> (App, AccountDto, AccountDto) {
        let (mut app, _rx) = app();
        let alice = account("@alice:example.com", false);
        let bob = account("@bob:example.com", false);
        let url = timeline_stub(serde_json::json!({
            "account_id": alice.account_id,
            "room_id": "!room:example.com",
            "event_id": "$alices:example.com",
            "type": "m.room.message",
            "sender": "@alice:example.com",
            "origin_ts": 1,
            "arrival_order": 1,
            "body": "hello",
            "redacted": false,
        }))
        .await;
        app.client = AxonClient::new(url, None);
        app.bootstrap = BootstrapStage::Done;
        app.set_accounts(vec![alice.clone(), bob.clone()]);
        app.apply_room_refresh(vec![room_of(&bob), room_of(&alice)]);
        assert_eq!(app.selected_room().unwrap().account_id, bob.account_id);
        app.status = "logged out @carol:example.com".into();
        (app, alice, bob)
    }

    async fn end_bobs_session(
        app: &mut App,
        alice: &AccountDto,
        bob: &AccountDto,
        rooms_first: bool,
    ) {
        app.handle_live_frame(crate::api::LiveFrame::AccountStateChanged);
        let mut bob = bob.clone();
        bob.state = crate::api::AccountState::Deactivated;
        bob.session_rejected_at = Some("2026-12-26T18:00:00+00:00".to_owned());
        for rooms in [rooms_first, !rooms_first] {
            let outcome = if rooms {
                BootstrapOutcome::Rooms(Ok(vec![room_of(alice)].into()))
            } else {
                BootstrapOutcome::AccountRefresh {
                    generation: app.account_refresh.generation,
                    result: Ok(vec![alice.clone(), bob.clone()]),
                }
            };
            app.handle_bootstrap_outcome(outcome).await;
        }
        assert_eq!(app.selected_room().unwrap().account_id, alice.account_id);
    }

    /// Text typed in a room must not be sent to, or saved as the draft of, the
    /// room that takes its place when its account is signed out elsewhere.
    #[tokio::test]
    async fn a_live_sign_out_does_not_carry_text_to_another_room() {
        for rooms_first in [false, true] {
            let (mut app, alice, bob) = app_in_bobs_room().await;
            let alices = RoomKey::from(&room_of(&alice));
            let bobs = RoomKey::from(&room_of(&bob));
            app.drafts.insert(alices.clone(), "for alice".to_owned());
            app.insert_str("for bob");
            app.note_draft_activity();
            app.thread_panel = Some("$thread:example.com".to_owned());

            end_bobs_session(&mut app, &alice, &bob, rooms_first).await;
            assert_eq!(app.input.buffer, "for alice");
            assert_eq!(app.compose_room.as_ref(), Some(&alices));
            assert_eq!(app.thread_panel, None);
            assert_eq!(app.messages.events[&alices].len(), 1, "it is opened");
            assert_eq!(app.status.text(false), "logged out @carol:example.com");

            app.note_draft_activity();
            assert_eq!(app.drafts[&alices], "for alice");
            assert_eq!(app.drafts[&bobs], "for bob", "kept for the next sign-in");
        }
    }

    /// The room list alone settles the text, before any timeline is loaded: no
    /// room may be left to load, as when the only account is signed out.
    #[tokio::test]
    async fn text_leaves_the_entry_line_with_its_room() {
        for rooms_left in [false, true] {
            let (mut app, alice, bob) = app_in_bobs_room().await;
            app.insert_str("for bob");
            app.note_draft_activity();
            let rooms = if rooms_left {
                vec![room_of(&alice)]
            } else {
                Vec::new()
            };
            app.apply_room_refresh(rooms);
            assert_eq!(app.input.buffer, "");
            assert_eq!(app.drafts[&RoomKey::from(&room_of(&bob))], "for bob");
        }
    }

    /// A reply, a thread and an edit each name a message of the old room.
    #[tokio::test]
    async fn a_live_sign_out_cancels_what_targets_a_message_of_the_old_room() {
        let event_id = || "$bobs:example.com".to_owned();
        for target in ["reply", "thread", "edit"] {
            let (mut app, alice, bob) = app_in_bobs_room().await;
            match target {
                "reply" => app.pending_reply = Some(event_id()),
                "thread" => app.pending_thread = Some(event_id()),
                _ => {
                    app.mode = crate::app::Mode::Editing {
                        event_id: event_id(),
                    }
                }
            }
            app.insert_str("text");

            end_bobs_session(&mut app, &alice, &bob, false).await;
            assert_eq!(app.mode, crate::app::Mode::Compose, "{target}");
            assert_eq!(app.pending_reply, None);
            assert_eq!(app.pending_thread, None);
            assert_eq!(app.input.buffer, "", "{target}");
            assert_eq!(
                app.status.text(false),
                if target == "edit" {
                    "canceled: the room is no longer listed"
                } else {
                    "reply canceled: the room is no longer listed"
                }
            );
        }
    }

    /// A login in progress is not about a room, so it goes on. It borrowed the
    /// entry line, so the new room's draft waits until it ends.
    #[tokio::test]
    async fn a_prompt_that_outlives_its_room_does_not_cost_the_next_one_its_draft() {
        let (mut app, alice, bob) = app_in_bobs_room().await;
        let alices = RoomKey::from(&room_of(&alice));
        app.drafts.insert(alices.clone(), "for alice".to_owned());
        app.insert_str("for bob");
        app.note_draft_activity();
        app.clear_input_buffer();
        app.mode = crate::app::Mode::LoginUsername;
        app.pending_reply = Some("$bobs:example.com".to_owned());
        app.insert_str("@bob:exam");
        end_bobs_session(&mut app, &alice, &bob, false).await;
        assert_eq!(app.mode, crate::app::Mode::LoginUsername);
        assert_eq!(app.input.buffer, "@bob:exam");
        assert_eq!(app.status.text(false), "logged out @carol:example.com");

        app.cancel_lifecycle_input();
        app.note_draft_activity();
        app.flush_pending_draft_now();
        assert_eq!(app.input.buffer, "for alice");
        assert_eq!(app.drafts[&alices], "for alice");
    }

    /// A prompt can also end without a key. The next key then finds the new
    /// room's draft, not an empty line.
    #[tokio::test]
    async fn a_key_after_a_prompt_acts_on_the_new_rooms_draft() {
        use crossterm::event::{KeyCode, KeyEvent};

        for paste in [false, true] {
            let (mut app, alice, bob) = app_in_bobs_room().await;
            let alices = RoomKey::from(&room_of(&alice));
            app.drafts.insert(alices, "for alice".to_owned());
            app.note_draft_activity();
            app.mode = crate::app::Mode::LoginUsername;
            end_bobs_session(&mut app, &alice, &bob, false).await;
            app.cancel_lifecycle_input();
            if paste {
                app.handle_paste("!".to_owned());
            } else {
                app.handle_key(KeyEvent::from(KeyCode::Char('!'))).await;
            }
            assert_eq!(app.input.buffer, "for alice!");
        }
    }

    /// An incoming verification opens over the text and leaves it on the entry
    /// line, so it is still the old room's draft.
    #[tokio::test]
    async fn a_verification_does_not_carry_text_to_another_room() {
        for rooms_first in [false, true] {
            let (mut app, alice, bob) = app_in_bobs_room().await;
            let alices = RoomKey::from(&room_of(&alice));
            let bobs = RoomKey::from(&room_of(&bob));
            app.insert_str("for bob");
            app.note_draft_activity();
            app.open_incoming_verification(
                alice.account_id,
                "flow".to_owned(),
                "@alice:example.com".to_owned(),
                "DEVICE".to_owned(),
                true,
            );
            end_bobs_session(&mut app, &alice, &bob, rooms_first).await;
            assert_eq!(app.mode, crate::app::Mode::Verification);
            assert_eq!(app.drafts[&bobs], "for bob");

            app.close_verification();
            app.note_draft_activity();
            app.flush_pending_draft_now();
            assert_eq!(app.input.buffer, "");
            assert_eq!(app.drafts.get(&alices), None);
            assert_eq!(app.drafts[&bobs], "for bob");
        }
    }

    /// A command is no draft, so nothing can bring it back. It has to be said.
    #[tokio::test]
    async fn a_command_that_loses_its_room_is_discarded_with_a_notice() {
        let (mut app, alice, bob) = app_in_bobs_room().await;
        app.insert_str("/send ~/cat.jpg a caption");
        app.note_draft_activity();
        end_bobs_session(&mut app, &alice, &bob, false).await;
        assert_eq!(app.input.buffer, "");
        assert_eq!(
            app.status.text(false),
            "command discarded: the room is no longer listed"
        );
        assert!(app.drafts.is_empty());
    }

    /// The notice is shown for a while: the announcement waits, and opening the
    /// new room does not replace it, on `/refresh` either.
    #[tokio::test]
    async fn the_notice_about_a_lost_room_is_not_replaced_at_once() {
        const NOTICE: &str = "reply canceled: the room is no longer listed";
        let (mut app, alice, bob) = app_in_bobs_room().await;
        app.pending_reply = Some("$bobs:example.com".to_owned());
        end_bobs_session(&mut app, &alice, &bob, true).await;
        app.handle_bootstrap_outcome(BootstrapOutcome::Rooms(Ok(vec![room_of(&alice)].into())))
            .await;
        assert!(!app.rooms_fetch_inflight);
        let now = Instant::now();
        app.poll_ended_sessions(now);
        assert_eq!(app.status.text(false), NOTICE);
        app.poll_ended_sessions(now + crate::app::ENDED_SESSION_PAUSE);
        assert!(app.status.text(false).starts_with(ANNOUNCEMENT));

        let (mut app, alice, _bob) = app_in_bobs_room().await;
        app.pending_reply = Some("$bobs:example.com".to_owned());
        app.request_rooms_refresh();
        app.handle_bootstrap_outcome(BootstrapOutcome::Rooms(Ok(vec![room_of(&alice)].into())))
            .await;
        assert_eq!(app.status.text(false), NOTICE);
        assert!(app
            .messages
            .events
            .contains_key(&RoomKey::from(&room_of(&alice))));
    }

    /// A prompt keeps the status line, so the notice waits until it has ended,
    /// and then for the prompt's result to be read, if it has one.
    #[tokio::test]
    async fn a_notice_about_a_lost_room_waits_for_the_prompt_to_end() {
        for (reply, notice) in [
            (false, "command discarded: the room is no longer listed"),
            (true, "reply canceled: the room is no longer listed"),
        ] {
            for result in ["", "verification left to your other client"] {
                let (mut app, alice, bob) = app_in_bobs_room().await;
                if reply {
                    app.pending_reply = Some("$bobs:example.com".to_owned());
                } else {
                    app.insert_str("/send ~/cat.jpg a caption");
                }
                app.note_draft_activity();
                app.open_incoming_verification(
                    alice.account_id,
                    "flow".to_owned(),
                    "@alice:example.com".to_owned(),
                    "DEVICE".to_owned(),
                    true,
                );
                let prompt = app.status.text(false);
                end_bobs_session(&mut app, &alice, &bob, true).await;
                app.handle_bootstrap_outcome(BootstrapOutcome::Rooms(Ok(
                    vec![room_of(&alice)].into()
                )))
                .await;
                let mut now = Instant::now();
                app.poll_ended_sessions(now);
                assert_eq!(app.status.text(false), prompt);

                app.close_verification();
                app.status = result.into();
                app.poll_ended_sessions(now);
                if !result.is_empty() {
                    assert_eq!(app.status.text(false), result);
                    now += crate::app::ENDED_SESSION_PAUSE;
                    app.poll_ended_sessions(now);
                }
                assert_eq!(app.status.text(false), notice);
                app.poll_ended_sessions(now + crate::app::ENDED_SESSION_PAUSE / 2);
                assert_eq!(app.status.text(false), notice);
                app.poll_ended_sessions(now + crate::app::ENDED_SESSION_PAUSE);
                assert!(app.status.text(false).starts_with(ANNOUNCEMENT));
            }
        }
    }

    /// The message pane is empty then, and the status line says why.
    #[tokio::test]
    async fn a_failed_load_of_the_next_room_is_not_replaced_at_once() {
        let (mut app, alice, bob) = app_in_bobs_room().await;
        // Nothing listens on a port that was just given back.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        app.client = AxonClient::new(url, None);
        end_bobs_session(&mut app, &alice, &bob, true).await;
        app.handle_bootstrap_outcome(BootstrapOutcome::Rooms(Ok(vec![room_of(&alice)].into())))
            .await;
        assert!(!app.rooms_fetch_inflight);
        let now = Instant::now();
        app.poll_ended_sessions(now);
        assert!(app.status.text(false).starts_with("timeline load failed"));
        app.poll_ended_sessions(now + crate::app::ENDED_SESSION_PAUSE);
        assert!(app.status.text(false).starts_with(ANNOUNCEMENT));
    }

    /// Nobody may be at the terminal when an account is signed out elsewhere,
    /// so the room that comes up is read only once there is a key or a paste.
    #[tokio::test]
    async fn a_room_that_opens_unattended_is_not_read_until_a_key() {
        use crossterm::event::{KeyCode, KeyEvent};

        for paste in [false, true] {
            let (mut app, alice, bob) = app_in_bobs_room().await;
            let alices = RoomKey::from(&room_of(&alice));
            end_bobs_session(&mut app, &alice, &bob, false).await;
            let mut live = app.messages.events[&alices][0].clone();
            live.event_id = "$live:example.com".to_owned();
            live.origin_ts = 2;
            live.arrival_order = 2;
            app.handle_live_frame(crate::api::LiveFrame::Timeline(Box::new(live)));
            assert_eq!(app.messages.events[&alices].len(), 2);
            assert!(!app.read_markers.contains_key(&alices));
            assert!(!app.receipt_targets.contains_key(&alices));
            assert!(app.pending_marker_put.is_none());

            if paste {
                app.handle_paste("x".to_owned());
            } else {
                app.handle_key(KeyEvent::from(KeyCode::Char('x'))).await;
            }
            assert_eq!(app.read_markers[&alices].event_id, "$live:example.com");
            assert_eq!(app.receipt_targets[&alices].event_id, "$live:example.com");
            assert!(app.pending_marker_put.is_some());
        }
    }

    /// `/refresh` is the user's own, so the room it brings up is read at once.
    #[tokio::test]
    async fn a_room_that_a_refresh_opens_is_read() {
        let (mut app, alice, _bob) = app_in_bobs_room().await;
        app.request_rooms_refresh();
        app.handle_bootstrap_outcome(BootstrapOutcome::Rooms(Ok(vec![room_of(&alice)].into())))
            .await;
        assert!(app
            .read_markers
            .contains_key(&RoomKey::from(&room_of(&alice))));
    }

    /// An account with no rooms leaves nothing selected. The last room's text
    /// goes with it, and a `/` typed in the pane starts a command.
    #[tokio::test]
    async fn a_command_can_start_from_an_account_with_no_rooms() {
        use crossterm::event::{KeyCode, KeyEvent};

        let (mut app, _alice, bob) = app_in_bobs_room().await;
        app.apply_room_refresh(vec![room_of(&bob)]);
        app.insert_str("for bob");
        app.note_draft_activity();
        app.mode = crate::app::Mode::AccountList;
        app.accounts.selected = crate::app::AccountSelection::All;
        app.handle_key(KeyEvent::from(KeyCode::Down)).await;
        app.note_draft_activity();
        assert!(app.selected_room().is_none(), "Alice has none");
        assert_eq!(app.input.buffer, "");
        assert_eq!(app.drafts[&RoomKey::from(&room_of(&bob))], "for bob");

        app.handle_key(KeyEvent::from(KeyCode::Char('/'))).await;
        app.note_draft_activity();
        assert_eq!(app.mode, crate::app::Mode::Compose);
        assert_eq!(app.input.buffer, "/");
    }

    /// The same when the selection has moved and its timeline is still to come.
    #[tokio::test]
    async fn a_command_can_start_from_a_list_before_its_room_is_loaded() {
        use crossterm::event::{KeyCode, KeyEvent};

        for mode in [
            crate::app::Mode::RoomList,
            crate::app::Mode::AccountList,
            crate::app::Mode::MessageList,
        ] {
            let (mut app, _alice, _bob) = app_in_bobs_room().await;
            app.note_draft_activity();
            app.mode = mode;
            app.prepare_room_selection(1);
            app.handle_key(KeyEvent::from(KeyCode::Char('/'))).await;
            app.note_draft_activity();
            assert_eq!(app.input.buffer, "/");
        }
    }

    /// `/join`, an invite and a search jump read the room list too, and may
    /// have no room of their own to open. The tick opens the replacement.
    #[tokio::test]
    async fn a_replacement_room_is_opened_whatever_read_the_room_list() {
        let (mut app, alice, _bob) = app_in_bobs_room().await;
        let alices = RoomKey::from(&room_of(&alice));
        app.apply_room_refresh(vec![room_of(&alice)]);
        app.status = "joined; not in the room list yet".into();
        assert!(!app.messages.events.contains_key(&alices));
        app.open_replacement_room(true).await;
        assert_eq!(app.messages.events[&alices].len(), 1);
        assert_eq!(app.status.text(false), "joined; not in the room list yet");

        // Only once, and not over a room that something else has opened.
        app.messages.events.clear();
        app.open_replacement_room(true).await;
        assert!(app.messages.events.is_empty());
    }

    /// A jump in history selects a room itself, and must not be undone.
    #[tokio::test]
    async fn an_explicit_selection_is_not_opened_again() {
        let (mut app, alice, _bob) = app_in_bobs_room().await;
        app.apply_room_refresh(vec![room_of(&alice)]);
        app.prepare_room_selection(0);
        app.last_jump_ts = Some(1);
        app.open_replacement_room(true).await;
        assert_eq!(app.last_jump_ts, Some(1));
        assert!(app.messages.events.is_empty());
    }

    /// Rooms that arrive while their account still counts as signed out are
    /// dropped, so the account read that corrects this asks for them again.
    #[tokio::test]
    async fn rooms_that_arrive_before_their_account_is_active_are_read_again() {
        let (mut app, _rx) = app();
        app.bootstrap = BootstrapStage::Done;
        let mut bob = account("@bob:example.com", true);
        app.set_accounts(vec![bob.clone()]);
        app.handle_live_frame(crate::api::LiveFrame::AccountStateChanged);
        app.handle_bootstrap_outcome(BootstrapOutcome::Rooms(Ok(vec![room_of(&bob)].into())))
            .await;
        assert!(app.rooms.rooms.is_empty());
        assert!(!app.rooms_fetch_inflight);

        bob.state = crate::api::AccountState::Active;
        bob.session_rejected_at = None;
        for signed_in in [true, false] {
            app.account_refresh.inflight = true;
            app.handle_bootstrap_outcome(BootstrapOutcome::AccountRefresh {
                generation: app.account_refresh.generation,
                result: Ok(vec![bob.clone()]),
            })
            .await;
            assert_eq!(app.rooms_fetch_inflight, signed_in, "only on a change");
            if signed_in {
                app.handle_bootstrap_outcome(BootstrapOutcome::Rooms(Ok(
                    vec![room_of(&bob)].into()
                )))
                .await;
                assert_eq!(app.rooms.rooms.len(), 1);
            }
        }
    }

    /// `/refresh` still reports, even if it shares its fetch with a quiet one.
    #[tokio::test]
    async fn a_quiet_refresh_does_not_silence_a_requested_one() {
        let (mut app, _rx) = app();
        app.bootstrap = BootstrapStage::Done;
        let alice = account("@alice:example.com", false);
        app.apply_room_refresh(vec![room_of(&alice)]);
        for requests in [[true, false], [false, true]] {
            app.status = "before".into();
            app.request_quiet_rooms_refresh();
            for quiet in requests {
                app.request_rooms(quiet);
            }
            for expected in ["before", "refreshed 1 rooms"] {
                app.handle_bootstrap_outcome(BootstrapOutcome::Rooms(Ok(
                    vec![room_of(&alice)].into()
                )))
                .await;
                assert_eq!(app.status.text(false), expected);
            }
        }
    }

    fn test_room(room_id: &str) -> crate::api::RoomDto {
        crate::api::RoomDto {
            account_id: Uuid::new_v4(),
            account_user_id: Some("@alice:example.com".to_owned()),
            room_id: room_id.to_owned(),
            name: Some("Room".to_owned()),
            topic: None,
            avatar_url: None,
            display_name: None,
            canonical_alias: None,
            room_type: None,
            last_activity_ts: 0,
            last_event_id: None,
            notification_count: 0,
            highlight_count: 0,
            tags: Vec::new(),
            is_direct: false,
        }
    }

    /// A refresh that both reveals the session's first room *and* has a
    /// coalesced follow-up queued behind it must still open that room.
    ///
    /// `request_rooms_refresh` re-reads the selection into
    /// `rooms_fetch_had_selection` for whatever fetch it dispatches. Deciding
    /// the timeline load after the coalesced re-dispatch therefore read the
    /// *follow-up's* flag — `true`, because the refresh that just landed made
    /// the selection — and the message pane stayed empty under a selected
    /// room. Two live frames for unknown rooms arriving together is exactly
    /// the WS-backlog case this module's coalescing exists for.
    #[tokio::test]
    async fn a_coalesced_refresh_still_opens_the_first_room() {
        let (mut app, _rx) = app();
        app.bootstrap = BootstrapStage::Done;

        app.request_rooms_refresh();
        app.request_rooms_refresh();
        assert!(app.rooms_fetch_again, "the second request coalesces");
        assert!(
            !app.rooms_fetch_had_selection,
            "nothing is selected when the first fetch goes out"
        );

        // `load_selected_timeline` sets this before it awaits, and nothing else
        // on this path does, so it witnesses the call without a live server.
        app.force_terminal_clear = false;
        let rooms = vec![test_room("!revealed:example.com")];
        app.handle_bootstrap_outcome(BootstrapOutcome::Rooms(Ok(rooms.into())))
            .await;

        assert!(
            app.selected_room().is_some(),
            "the landed refresh reveals and selects the first room"
        );
        assert!(
            app.rooms_fetch_inflight,
            "and the coalesced follow-up still goes out"
        );
        assert!(
            app.force_terminal_clear,
            "the revealed room's timeline must load even though the coalesced \
             follow-up overwrote rooms_fetch_had_selection"
        );
    }

    /// Only the *first* `Connected` frame is redundant with startup's own
    /// device-state fetch. A reconnect that lands mid-bootstrap — which a
    /// server slow enough to spend tens of seconds on the room stage makes
    /// reachable — must still re-read, or `device_state` frames the lossy bus
    /// dropped while the socket was down are never recovered (#210).
    #[test]
    fn only_the_first_connected_frame_skips_the_device_state_reread() {
        let (mut app, _rx) = app();

        assert!(
            !app.note_connected_frame(),
            "the first connect is covered by startup's own fetch"
        );

        // Still mid-bootstrap: the old `is_done()` guard skipped these.
        app.bootstrap = BootstrapStage::Rooms;
        assert!(
            app.note_connected_frame(),
            "a reconnect during startup still has to re-read"
        );

        app.bootstrap = BootstrapStage::Done;
        assert!(
            app.note_connected_frame(),
            "and so does every reconnect after startup"
        );
    }

    /// Two device-state reads must never be in flight at once.
    ///
    /// `apply_draft_reads` treats the merged view as authoritative and drops
    /// local keys it omits, so an older outcome landing after a newer one would
    /// delete a draft the newer view had just installed. Coalescing keeps
    /// outcomes in dispatch order, which is the property the old awaited call
    /// had for free.
    #[tokio::test]
    async fn concurrent_device_state_requests_coalesce() {
        let (mut app, _rx) = app();
        app.bootstrap = BootstrapStage::Done;

        app.request_device_state();
        assert!(app.device_state_inflight);
        assert!(!app.device_state_again);

        for _ in 0..4 {
            app.request_device_state();
        }
        assert!(
            app.device_state_again,
            "further reads are remembered, not spawned alongside"
        );

        app.handle_bootstrap_outcome(BootstrapOutcome::DeviceState {
            markers: Vec::new(),
            drafts: Vec::new(),
        })
        .await;
        assert!(app.device_state_inflight, "exactly one follow-up goes out");
        assert!(!app.device_state_again);

        app.handle_bootstrap_outcome(BootstrapOutcome::DeviceState {
            markers: Vec::new(),
            drafts: Vec::new(),
        })
        .await;
        assert!(!app.device_state_inflight);
        assert!(!app.device_state_again);
    }

    /// Every stage before `Done` names itself for the rooms-panel title.
    #[test]
    fn every_pending_stage_has_a_label() {
        for stage in [
            BootstrapStage::Accounts,
            BootstrapStage::Rooms,
            BootstrapStage::DeviceState,
        ] {
            assert!(stage.label().is_some(), "{stage:?} needs a label");
        }
        assert!(BootstrapStage::Done.label().is_none());
    }
}
