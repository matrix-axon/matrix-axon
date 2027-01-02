use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION};
use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::time::sleep;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use crate::search::SearchRequest;

const LIVE_RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const LIVE_RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Timeout for read-only / probe requests (list calls, timeline fetches, etc.).
pub(crate) const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Message-mutation timeout. These routes can block on the sync engine acquiring
/// encryption keys; lifecycle operations such as recovery are deliberately not
/// capped here because their documented work can legitimately exceed 60 seconds.
const MESSAGE_MUTATION_TIMEOUT: Duration = Duration::from_secs(60);
/// Generous timeout for lifecycle operations (login, logout, recover, delete).
/// Recovery imports the megolm key backup and cross-signing keys, which can
/// legitimately exceed 60 s on a real account.
const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Media downloads run on a shared worker pool, so a stalled response must not
/// hold one of those workers forever.
const MEDIA_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_MEDIA_BYTES: usize = 20 * 1024 * 1024;
/// Staging an upload legitimately takes longer than an ordinary mutation (it's
/// bounded by the whole file's transfer time, not a single small JSON body),
/// so it gets its own, more generous timeout.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the server gives each step of a `send-media` (ADR 0142 section 8),
/// with its default configuration: the original's upload
/// (`media.upstream_upload_timeout_secs`), the thumbnail's upload, and the
/// event send (`sync.send_mutation_timeout_secs`). The TUI sends no thumbnail
/// of its own, but the server makes one for an image.
const SERVER_SEND_MEDIA_STEPS: [Duration; 3] = [
    Duration::from_secs(60),
    Duration::from_secs(10),
    Duration::from_secs(30),
];
/// The 5 s a client thumbnail may take before the send (ADR 0142 section 8).
/// The TUI sends no client thumbnail today. The 5 s is counted anyway, so
/// this ceiling matches the web client's and still covers the server's
/// longest send if the TUI ever starts sending one.
const SERVER_CLIENT_THUMBNAIL_BUDGET: Duration = Duration::from_secs(5);
/// How far past the server's ceiling the TUI waits, so that the server's own
/// timeout answers rather than the TUI hanging up on a send that may land.
const PAST_SERVER: Duration = Duration::from_secs(5);
/// `send-media`'s timeout: the server's ceiling plus [`PAST_SERVER`], 110 s
/// with the defaults (#1212). Under `MESSAGE_MUTATION_TIMEOUT`'s 60 s the TUI
/// gave up first and called a send failed that the server then posted.
pub(crate) const SEND_MEDIA_TIMEOUT: Duration = Duration::from_secs(
    SERVER_SEND_MEDIA_STEPS[0].as_secs()
        + SERVER_SEND_MEDIA_STEPS[1].as_secs()
        + SERVER_SEND_MEDIA_STEPS[2].as_secs()
        + SERVER_CLIENT_THUMBNAIL_BUDGET.as_secs()
        + PAST_SERVER.as_secs(),
);
/// `/metadata` carries eight snapshots the server caps at 128 KiB each
/// (docs/room-metadata.md), so the whole response gets headroom above that.
const ROOM_METADATA_LIMIT: usize = 2 * 1024 * 1024;
/// `/image-packs` lists at most 1,000 packs, each with a name and a credit but
/// no images, and 256 that are unavailable.
const IMAGE_PACKS_LIMIT: usize = 8 * 1024 * 1024;
/// `/info` can carry one identity warning per room member.
const ROOM_INFO_LIMIT: usize = 2 * 1024 * 1024;
/// `/upgrade` carries only a pair of optional room IDs.
const ROOM_UPGRADE_LIMIT: usize = 64 * 1024;
/// Bound each `/members/page` response before decoding to support even
/// the larger batches used when refreshing several loaded pages.
pub(crate) const ROOM_MEMBER_PAGE_LIMIT: usize = 2 * 1024 * 1024;
/// `GET /v1/invites` is one row per pending invite. Larger bodies fail
/// instead of allocating from a peer-chosen length.
const INVITE_LIST_LIMIT: usize = 1024 * 1024;
pub(crate) const HIERARCHY_PAGE_SIZE: usize = 100;
/// `/space` pages: one screenful at a time, like the web panel.
pub(crate) const SPACE_CHILDREN_PAGE_SIZE: usize = 50;
/// `/discovery` is one room's summary. The server caps a name at 1 KiB and a
/// topic at 8 KiB (ADR 0128 decision 10).
const ROOM_DISCOVERY_LIMIT: usize = 128 * 1024;
pub(crate) const HIERARCHY_PAGE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const HIERARCHY_BYTE_BUDGET_ERROR: &str = "space hierarchy byte budget exhausted";
pub(crate) const RESPONSE_SIZE_LIMIT_ERROR: &str = "API response exceeds size limit";

/// A hierarchy read was refused by a local size limit.
/// The walk records these as budget exhaustion. Other callers of the shared
/// body reader still see an ordinary request error with the same text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HierarchyLimit {
    /// The walk has already spent its total byte budget. No request is sent.
    TotalBytes,
    /// This page exceeded the per-response cap.
    PageBytes,
}

/// `space_hierarchy` either hit [`HierarchyLimit`] or failed for another reason.
#[derive(Debug)]
pub(crate) enum HierarchyReadError {
    Limit(HierarchyLimit),
    Other(ApiError),
}

/// User-facing text for a local hierarchy size limit.
/// Walk failures use this too, so the two displays cannot drift.
pub(crate) fn hierarchy_limit_message(limit: HierarchyLimit) -> &'static str {
    match limit {
        HierarchyLimit::TotalBytes => HIERARCHY_BYTE_BUDGET_ERROR,
        HierarchyLimit::PageBytes => RESPONSE_SIZE_LIMIT_ERROR,
    }
}

impl fmt::Display for HierarchyReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Limit(limit) => f.write_str(hierarchy_limit_message(*limit)),
            Self::Other(err) => write!(f, "{err}"),
        }
    }
}

/// The shared body reader distinguishes a local size cap from every other
/// failure. Hierarchy walks map the cap to [`HierarchyLimit`]; other callers
/// keep the existing request-error text.
enum BoundedBodyError {
    TooLarge,
    Other(ApiError),
}

#[derive(Debug, Clone)]
pub struct AxonClient {
    http: reqwest::Client,
    base_url: String,
    token: Option<String>,
}

impl AxonClient {
    pub fn new(base_url: String, token: Option<String>) -> Self {
        let base_url = base_url.trim_end_matches('/').to_owned();
        let mut default_headers = HeaderMap::new();
        if let Some(ref t) = token {
            if let Ok(v) = HeaderValue::from_str(&bearer_value_str(t)) {
                default_headers.insert(AUTHORIZATION, v);
            }
        }
        let http = reqwest::ClientBuilder::new()
            .default_headers(default_headers)
            .build()
            .expect("failed to build HTTP client");
        Self {
            http,
            base_url,
            token,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn has_bearer_token(&self) -> bool {
        self.token.is_some()
    }

    pub async fn list_rooms(&self, account_id: Option<Uuid>) -> Result<RoomListSnapshot, ApiError> {
        let started = Instant::now();
        let mut request = self.http.get(format!("{}/v1/rooms", self.base_url));
        if let Some(account_id) = account_id {
            request = request.query(&[("account_id", account_id)]);
        }
        let rooms = self.send(read_request(request)).await?;
        Ok(RoomListSnapshot {
            rooms,
            started,
            account_filter: account_id,
        })
    }

    /// Every pending invite, across accounts.
    ///
    /// The query is always omitted. The TUI filters by account itself.
    /// A 404 is an older server that has no invite list: an empty inbox, and
    /// not an error the status line should show (ADR 0130).
    pub async fn list_invites(&self) -> Result<InviteListSnapshot, ApiError> {
        let started = Instant::now();
        let request = self.http.get(format!("{}/v1/invites", self.base_url));
        match self
            .send_bounded(read_request(request), INVITE_LIST_LIMIT)
            .await
        {
            Ok(invites) => Ok(InviteListSnapshot {
                invites,
                started,
                not_found: false,
            }),
            Err(err) if err.is_not_found() => Ok(InviteListSnapshot {
                invites: Vec::new(),
                started,
                not_found: true,
            }),
            Err(err) => Err(err),
        }
    }

    pub async fn list_accounts(&self) -> Result<Vec<AccountDto>, ApiError> {
        let request = self.http.get(format!("{}/v1/accounts", self.base_url));
        self.send(read_request(request)).await
    }

    /// One account by id (`GET /v1/accounts/{account_id}`), in whatever
    /// lifecycle state it is.
    pub async fn get_account(&self, account_id: Uuid) -> Result<AccountDto, ApiError> {
        let request = self
            .http
            .get(format!("{}/v1/accounts/{}", self.base_url, account_id));
        self.send(read_request(request)).await
    }

    /// The optional features this server supports (`GET /v1/capabilities`,
    /// ADR 0132 section 8). A server that predates the route answers `404`,
    /// which means none of them.
    pub async fn get_capabilities(&self) -> Result<CapabilitiesDto, ApiError> {
        let request = self.http.get(format!("{}/v1/capabilities", self.base_url));
        self.send(read_request(request)).await
    }

    /// Local membership only: sidebar reads must never trigger discovery.
    /// Return the consumed byte count so the owner can budget the entire walk.
    pub(crate) async fn space_hierarchy(
        &self,
        account_id: Uuid,
        room_id: &str,
        cursor: Option<&str>,
        remaining_bytes: usize,
    ) -> Result<(SpaceHierarchyPage, usize), HierarchyReadError> {
        if remaining_bytes == 0 {
            return Err(HierarchyReadError::Limit(HierarchyLimit::TotalBytes));
        }
        let mut request = self
            .http
            .get(format!(
                "{}/v1/accounts/{}/rooms/{}/space/hierarchy",
                self.base_url,
                account_id,
                path_segment(room_id)
            ))
            .query(&[
                ("limit", HIERARCHY_PAGE_SIZE.to_string()),
                ("enrich", "false".to_owned()),
            ]);
        if let Some(cursor) = cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        match self
            .send_bounded_counted(
                read_request(request),
                remaining_bytes.min(HIERARCHY_PAGE_BYTES),
            )
            .await
        {
            Ok(page) => Ok(page),
            Err(BoundedBodyError::TooLarge) => {
                Err(HierarchyReadError::Limit(HierarchyLimit::PageBytes))
            }
            Err(BoundedBodyError::Other(err)) => Err(HierarchyReadError::Other(err)),
        }
    }

    /// One page of a space's direct children for `/space` (ADR 0135).
    /// `enrich` asks Axon to crawl the space directory; the server decides
    /// whether that is due, so a repeated read cannot drive homeserver
    /// traffic. Return the consumed byte count so a walk can budget itself.
    pub(crate) async fn space_children_page(
        &self,
        account_id: Uuid,
        room_id: &str,
        cursor: Option<&str>,
        enrich: bool,
        remaining_bytes: usize,
    ) -> Result<(SpaceChildrenPage, usize), HierarchyReadError> {
        if remaining_bytes == 0 {
            return Err(HierarchyReadError::Limit(HierarchyLimit::TotalBytes));
        }
        let mut request = self
            .http
            .get(format!(
                "{}/v1/accounts/{}/rooms/{}/space/hierarchy",
                self.base_url,
                account_id,
                path_segment(room_id)
            ))
            .query(&[
                ("limit", SPACE_CHILDREN_PAGE_SIZE.to_string()),
                ("enrich", enrich.to_string()),
            ]);
        if let Some(cursor) = cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        match self
            .send_bounded_counted(
                read_request(request),
                remaining_bytes.min(HIERARCHY_PAGE_BYTES),
            )
            .await
        {
            Ok(page) => Ok(page),
            Err(BoundedBodyError::TooLarge) => {
                Err(HierarchyReadError::Limit(HierarchyLimit::PageBytes))
            }
            Err(BoundedBodyError::Other(err)) => Err(HierarchyReadError::Other(err)),
        }
    }

    /// What Axon knows about one unjoined space child (`GET …/discovery`,
    /// ADR 0128 decision 5). A local read that may schedule one room-summary
    /// request when the room qualifies and its summary is due.
    pub(crate) async fn room_discovery(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<RoomDiscoveryDto, ApiError> {
        self.room_read(account_id, room_id, "discovery", ROOM_DISCOVERY_LIMIT)
            .await
    }

    pub async fn space_order(&self) -> Result<PreferenceDto, ApiError> {
        let request = self
            .http
            .get(format!("{}/v1/preferences/space_order", self.base_url));
        self.send_bounded(read_request(request), 128 * 1024).await
    }

    pub async fn put_space_order(
        &self,
        device_id: Uuid,
        spaces: &[String],
    ) -> Result<(), ApiError> {
        let value = serde_json::json!({ "spaces": spaces });
        if serde_json::to_vec(&value)?.len() > 64 * 1024 {
            return Err(ApiError::Request("space order exceeds 64 KiB".to_owned()));
        }
        let request = self
            .http
            .put(format!("{}/v1/preferences/space_order", self.base_url))
            .json(&serde_json::json!({ "device_id": device_id, "value": value }));
        let _: Value = self.send_bounded(read_request(request), 128 * 1024).await?;
        Ok(())
    }

    /// Log a Matrix account in through Axon. `homeserver_url` is sent only when
    /// the caller supplies an override (the inline `/login` third argument);
    /// otherwise it is omitted and Axon resolves the canonical homeserver from
    /// the Matrix ID's server name (ADR 0023). Either way the TUI talks only to
    /// Axon.
    pub async fn login(
        &self,
        username: &str,
        password: &str,
        homeserver_url: Option<&str>,
    ) -> Result<AccountDto, ApiError> {
        let mut body = serde_json::json!({
            "username": username,
            "password": password,
        });
        if let Some(homeserver_url) = homeserver_url {
            body["homeserver_url"] = serde_json::Value::String(homeserver_url.to_owned());
        }
        let request = self
            .http
            .post(format!("{}/v1/accounts/login", self.base_url))
            .json(&body);
        self.send(lifecycle(request)).await
    }

    pub async fn logout(&self, account_id: Uuid) -> Result<AccountDto, ApiError> {
        let request = self
            .http
            .post(format!("{}/v1/accounts/{account_id}/logout", self.base_url));
        self.send(lifecycle(request)).await
    }

    pub async fn recover(
        &self,
        account_id: Uuid,
        recovery_key: &str,
    ) -> Result<RecoverResponse, ApiError> {
        let request = self
            .http
            .post(format!(
                "{}/v1/accounts/{account_id}/recover",
                self.base_url
            ))
            .json(&serde_json::json!({ "recovery_key": recovery_key }));
        self.send(lifecycle(request)).await
    }

    /// Originate, export-resume, or kick megolm backup upload (ADR 0098).
    /// `recovery_key` is required for create/export/replace; `None` is
    /// kick-upload only. The key is consumed once and never persisted.
    pub async fn enable_backup(
        &self,
        account_id: Uuid,
        recovery_key: Option<&str>,
    ) -> Result<EnableBackupResponse, ApiError> {
        let body = match recovery_key {
            Some(recovery_key) => serde_json::json!({ "recovery_key": recovery_key }),
            None => serde_json::json!({}),
        };
        let request = self
            .http
            .post(format!(
                "{}/v1/accounts/{account_id}/backup/enable",
                self.base_url
            ))
            .json(&body);
        self.send(lifecycle(request)).await
    }

    pub async fn delete_account(&self, account_id: Uuid) -> Result<(), ApiError> {
        let request = self
            .http
            .delete(format!("{}/v1/accounts/{account_id}", self.base_url));
        self.send_no_body(lifecycle(request)).await
    }

    pub async fn room_timeline(
        &self,
        account_id: Uuid,
        room_id: &str,
        cursor: Option<&str>,
        at_ts: Option<i64>,
        limit: usize,
    ) -> Result<TimelinePage, ApiError> {
        let mut request = self
            .room_timeline_request(account_id, room_id, limit)
            .query(&[("display_order", true)]);
        if let Some(cursor) = cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        if let Some(at_ts) = at_ts {
            let at_ts = at_ts.to_string();
            request = request.query(&[("at_ts", at_ts.as_str())]);
        }
        self.send(read_request(request)).await
    }

    /// Calendar probes use original timestamps even when the room displays
    /// imported events after its setup.
    pub async fn room_timeline_by_date(
        &self,
        account_id: Uuid,
        room_id: &str,
        at_ts: i64,
        limit: usize,
    ) -> Result<TimelinePage, ApiError> {
        let request = self
            .room_timeline_request(account_id, room_id, limit)
            .query(&[("at_ts", at_ts)]);
        self.send(read_request(request)).await
    }

    pub async fn room_timeline_after(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
        limit: usize,
    ) -> Result<TimelinePage, ApiError> {
        let request = self
            .room_timeline_request(account_id, room_id, limit)
            .query(&[("display_order", "true"), ("after_event_id", event_id)]);
        self.send(read_request(request)).await
    }

    pub async fn room_timeline_from_date(
        &self,
        account_id: Uuid,
        room_id: &str,
        from_ts: i64,
        limit: usize,
    ) -> Result<TimelinePage, ApiError> {
        let request = self
            .room_timeline_request(account_id, room_id, limit)
            .query(&[("display_order", true)])
            .query(&[("from_ts", from_ts)]);
        self.send(read_request(request)).await
    }

    fn room_timeline_request(
        &self,
        account_id: Uuid,
        room_id: &str,
        limit: usize,
    ) -> reqwest::RequestBuilder {
        self.http
            .get(format!(
                "{}/v1/accounts/{}/rooms/{}/timeline",
                self.base_url,
                account_id,
                path_segment(room_id)
            ))
            .query(&[("limit", limit)])
    }

    pub async fn search(&self, params: &SearchRequest) -> Result<SearchPage, ApiError> {
        let mut request = self.http.get(format!("{}/v1/search", self.base_url));
        request = request.query(&[("q", params.q.as_str())]);
        if let Some(account_id) = params.account_id {
            request = request.query(&[("account_id", account_id)]);
        }
        if let Some(room_id) = params.room_id.as_deref() {
            request = request.query(&[("room_id", room_id)]);
        }
        if let Some(sender) = params.sender.as_deref() {
            request = request.query(&[("sender", sender)]);
        }
        if let Some(from) = params.from {
            request = request.query(&[("from", from)]);
        }
        if let Some(to) = params.to {
            request = request.query(&[("to", to)]);
        }
        request = request.query(&[("sort", params.sort.as_str())]);
        let limit = params.limit.to_string();
        request = request.query(&[("limit", limit.as_str())]);
        if let Some(cursor) = params.cursor.as_deref() {
            request = request.query(&[("cursor", cursor)]);
        }
        self.send(read_request(request)).await
    }

    /// Read one namespace of per-device state (M12): the server's last-write-
    /// wins merged view across all the account's devices, tombstoned keys
    /// absent. `device_id` names this client install; the merge is account-wide.
    pub async fn get_device_state(
        &self,
        device_id: Uuid,
        account_id: Uuid,
        namespace: &str,
    ) -> Result<DeviceStateDto, ApiError> {
        let request = self
            .http
            .get(format!(
                "{}/v1/devices/{device_id}/state/{}",
                self.base_url,
                path_segment(namespace)
            ))
            .query(&[("account_id", account_id)]);
        self.send(read_request(request)).await
    }

    /// Merge-upsert per-device state (M12). Only the keys in `entries` are
    /// touched; a `None` value deletes the key (a server-side tombstone so the
    /// deletion wins the cross-device merge). The change fans out to sibling
    /// devices as a `device_state.changed` WS frame carrying this `device_id`.
    pub async fn put_device_state(
        &self,
        device_id: Uuid,
        account_id: Uuid,
        namespace: &str,
        entries: &HashMap<String, Option<Value>>,
    ) -> Result<(), ApiError> {
        let request = self
            .http
            .put(format!(
                "{}/v1/devices/{device_id}/state/{}",
                self.base_url,
                path_segment(namespace)
            ))
            .query(&[("account_id", account_id)])
            .json(&serde_json::json!({ "entries": entries }));
        // The response carries only the server's `updated_at`, which this
        // client doesn't consume (server-clock LWW).
        let _: Value = self.send(read_request(request)).await?;
        Ok(())
    }

    /// Typed cached state snapshots for `/whereami` (ADR 0114). A local read
    /// on the server; nothing here contacts a homeserver.
    pub async fn room_metadata(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<RoomMetadataDto, ApiError> {
        self.room_read(account_id, room_id, "metadata", ROOM_METADATA_LIMIT)
            .await
    }

    /// `GET …/info` provides member counts and identity changes. `/metadata` is the
    /// source for the state fields because it tells unknown from unset.
    pub async fn room_info(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<RoomInfoDto, ApiError> {
        self.room_read(account_id, room_id, "info", ROOM_INFO_LIMIT)
            .await
    }

    /// Cached aliases maintained by this account's homeserver and directory
    /// publication. The server acquires due values in the background.
    pub async fn room_homeserver_details(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<RoomHomeserverDetailsDto, ApiError> {
        self.room_read(account_id, room_id, "homeserver_details", 128 * 1024)
            .await
    }

    pub async fn acknowledge_identity_change(
        &self,
        account_id: Uuid,
        change: &RoomIdentityChange,
    ) -> Result<(), ApiError> {
        let action = change
            .kind
            .action()
            .ok_or_else(|| ApiError::Request("unsupported identity warning kind".to_owned()))?;
        let request = self
            .http
            .post(format!(
                "{}/v1/accounts/{account_id}/users/{}/identity/{action}",
                self.base_url,
                path_segment(&change.user_id),
            ))
            .json(&serde_json::json!({ "fingerprint": change.fingerprint }));
        self.send_no_body(message_mutation(request)).await
    }

    pub async fn room_upgrade(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<RoomUpgradeDto, ApiError> {
        self.room_read(account_id, room_id, "upgrade", ROOM_UPGRADE_LIMIT)
            .await
    }

    /// One byte-capped `GET …/rooms/{room_id}/{resource}` cached-state read.
    async fn room_read<T: DeserializeOwned>(
        &self,
        account_id: Uuid,
        room_id: &str,
        resource: &str,
        limit: usize,
    ) -> Result<T, ApiError> {
        let request = self.http.get(format!(
            "{}/v1/accounts/{}/rooms/{}/{resource}",
            self.base_url,
            account_id,
            path_segment(room_id)
        ));
        self.send_bounded(read_request(request), limit).await
    }

    /// `GET …/members` for display-name seeding and space timelines.
    /// Uncapped: a large roster must still resolve sender names.
    pub async fn room_members(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<Vec<MemberDto>, ApiError> {
        self.send(read_request(self.members_request(account_id, room_id)))
            .await
    }

    /// The paginated roster for `/whereami`. The cursor is opaque and scoped
    /// to the room, account and query. An empty query requests the roster.
    pub(crate) async fn room_member_page(
        &self,
        account_id: Uuid,
        room_id: &str,
        query: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<RoomMemberPage, ApiError> {
        let mut request = self
            .http
            .get(format!(
                "{}/v1/accounts/{}/rooms/{}/members/page",
                self.base_url,
                account_id,
                path_segment(room_id)
            ))
            .query(&[("limit", limit)]);
        if !query.is_empty() {
            request = request.query(&[("q", query)]);
        }
        if let Some(cursor) = cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        let page: RoomMemberPage = self
            .send_bounded(read_request(request), ROOM_MEMBER_PAGE_LIMIT)
            .await?;
        if page.members.len() > limit
            || page.next_cursor.as_ref().is_some_and(|cursor| {
                cursor.is_empty() || cursor.len() > 4096 || page.members.is_empty()
            })
        {
            return Err(ApiError::Request("invalid member page".into()));
        }
        Ok(page)
    }

    fn members_request(&self, account_id: Uuid, room_id: &str) -> reqwest::RequestBuilder {
        self.http.get(format!(
            "{}/v1/accounts/{}/rooms/{}/members",
            self.base_url,
            account_id,
            path_segment(room_id)
        ))
    }

    pub async fn send_message(
        &self,
        account_id: Uuid,
        room_id: &str,
        body: &str,
        formatted: Option<(&str, &str)>,
        relation: SendRelation<'_>,
    ) -> Result<SendResultDto, ApiError> {
        let request = self.http.post(format!(
            "{}/v1/accounts/{}/rooms/{}/send",
            self.base_url,
            account_id,
            path_segment(room_id)
        ));
        let mut payload = serde_json::json!({ "body": body });
        if let Some((fmt, fb)) = formatted {
            payload["format"] = serde_json::json!(fmt);
            payload["formatted_body"] = serde_json::json!(fb);
        }
        // ADR 0032 M4 send contract: the server builds the `m.relates_to` envelope
        // from these convenience fields (plain reply, or `m.thread` membership).
        if let Some(reply_to) = relation.reply_to {
            payload["reply_to"] = serde_json::json!(reply_to);
        }
        if let Some(thread_root) = relation.thread_root {
            payload["thread_root"] = serde_json::json!(thread_root);
        }
        let request = message_mutation(request).json(&payload);
        self.send(request).await
    }

    pub async fn edit_message(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
        body: &str,
        formatted: Option<(&str, &str)>,
    ) -> Result<SendResultDto, ApiError> {
        let request = self.http.put(format!(
            "{}/v1/accounts/{}/rooms/{}/events/{}",
            self.base_url,
            account_id,
            path_segment(room_id),
            path_segment(event_id)
        ));
        let mut payload = serde_json::json!({ "body": body });
        if let Some((fmt, fb)) = formatted {
            payload["format"] = serde_json::json!(fmt);
            payload["formatted_body"] = serde_json::json!(fb);
        }
        let request = message_mutation(request).json(&payload);
        self.send(request).await
    }

    pub async fn redact_event(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
        reason: Option<&str>,
    ) -> Result<SendResultDto, ApiError> {
        let request = self.http.delete(format!(
            "{}/v1/accounts/{}/rooms/{}/events/{}",
            self.base_url,
            account_id,
            path_segment(room_id),
            path_segment(event_id)
        ));
        let mut request = message_mutation(request);
        if let Some(reason) = reason {
            request = request.query(&[("reason", reason)]);
        }
        self.send(request).await
    }

    pub async fn react(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
        key: &str,
    ) -> Result<SendResultDto, ApiError> {
        let request = self.http.post(format!(
            "{}/v1/accounts/{}/rooms/{}/events/{}/reactions",
            self.base_url,
            account_id,
            path_segment(room_id),
            path_segment(event_id)
        ));
        let request = message_mutation(request).json(&serde_json::json!({ "key": key }));
        self.send(request).await
    }

    /// Start a poll (ADR 0155 section 7). Sending the same `txn_id` again joins
    /// the first attempt instead of posting a second poll.
    pub async fn create_poll(
        &self,
        account_id: Uuid,
        room_id: &str,
        poll: &NewPollRequest,
        txn_id: Uuid,
    ) -> Result<SendResultDto, ApiError> {
        #[derive(serde::Serialize)]
        struct Body<'a> {
            #[serde(flatten)]
            poll: &'a NewPollRequest,
            txn_id: Uuid,
        }
        let request = self.http.post(format!(
            "{}/v1/accounts/{}/rooms/{}/polls",
            self.base_url,
            account_id,
            path_segment(room_id)
        ));
        self.send(message_mutation(request).json(&Body { poll, txn_id }))
            .await
    }

    /// Vote in a poll, replacing any earlier vote. No answers withdraws it.
    pub async fn vote_in_poll(
        &self,
        account_id: Uuid,
        room_id: &str,
        poll_id: &str,
        answer_ids: &[String],
    ) -> Result<SendResultDto, ApiError> {
        let request = self.http.post(format!(
            "{}/v1/accounts/{}/rooms/{}/polls/{}/votes",
            self.base_url,
            account_id,
            path_segment(room_id),
            path_segment(poll_id)
        ));
        let request =
            message_mutation(request).json(&serde_json::json!({ "answer_ids": answer_ids }));
        self.send(request).await
    }

    pub async fn end_poll(
        &self,
        account_id: Uuid,
        room_id: &str,
        poll_id: &str,
    ) -> Result<SendResultDto, ApiError> {
        let request = self.http.post(format!(
            "{}/v1/accounts/{}/rooms/{}/polls/{}/end",
            self.base_url,
            account_id,
            path_segment(room_id),
            path_segment(poll_id)
        ));
        self.send(message_mutation(request).json(&serde_json::json!({})))
            .await
    }

    /// A poll as it stands now, with who voted for what where the poll allows
    /// that. `404` when Axon has no such poll, or it was redacted.
    pub async fn get_poll(&self, account_id: Uuid, poll_id: &str) -> Result<PollDto, ApiError> {
        let request = self.http.get(format!(
            "{}/v1/accounts/{}/events/{}/poll",
            self.base_url,
            account_id,
            path_segment(poll_id)
        ));
        self.send(read_request(request)).await
    }

    /// What this account may do in a room, as far as the TUI reads it.
    pub async fn room_power_levels(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<PowerLevelsDto, ApiError> {
        let request = self.http.get(format!(
            "{}/v1/accounts/{}/rooms/{}/power_levels",
            self.base_url,
            account_id,
            path_segment(room_id)
        ));
        self.send(read_request(request)).await
    }

    /// Send a real Matrix read receipt to the homeserver (ADR 0067,
    /// `POST …/rooms/{room_id}/read`): sets both the public `m.read` receipt and
    /// the private `m.fully_read` marker to `event_id`. Best-effort — the caller
    /// fires this alongside the internal read-marker PUT and never surfaces its
    /// failure. Empty success body.
    pub async fn send_read_receipt(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
    ) -> Result<(), ApiError> {
        let request = self
            .http
            .post(format!(
                "{}/v1/accounts/{}/rooms/{}/read",
                self.base_url,
                account_id,
                path_segment(room_id)
            ))
            .json(&serde_json::json!({ "event_id": event_id }));
        self.send_no_body(message_mutation(request)).await
    }

    /// Send a typing notice to the homeserver (ADR 0068 M19a,
    /// `PUT …/rooms/{room_id}/typing`). `typing = false` clears it early.
    /// Best-effort fire-and-forget; empty success body.
    pub async fn send_typing_notice(
        &self,
        account_id: Uuid,
        room_id: &str,
        typing: bool,
    ) -> Result<(), ApiError> {
        let request = self
            .http
            .put(format!(
                "{}/v1/accounts/{}/rooms/{}/typing",
                self.base_url,
                account_id,
                path_segment(room_id)
            ))
            .json(&serde_json::json!({ "typing": typing }));
        self.send_no_body(message_mutation(request)).await
    }

    pub async fn leave_room(&self, account_id: Uuid, room_id: &str) -> Result<(), ApiError> {
        self.room_membership_no_body(account_id, room_id, "leave")
            .await
    }

    /// Join a room by id or alias (`POST …/rooms/join`, ADR 0068).
    ///
    /// Returns the room id Axon resolved. `server_names` are federation
    /// hints and are omitted when empty.
    pub async fn join_room(
        &self,
        account_id: Uuid,
        room_id_or_alias: &str,
        server_names: &[String],
    ) -> Result<String, ApiError> {
        let mut body = serde_json::json!({ "room_id_or_alias": room_id_or_alias });
        if !server_names.is_empty() {
            body["server_names"] = serde_json::json!(server_names);
        }
        let request = self
            .http
            .post(format!(
                "{}/v1/accounts/{account_id}/rooms/join",
                self.base_url
            ))
            .json(&body);
        let joined: RoomEntryResultDto = self.send(message_mutation(request)).await?;
        Ok(joined.room_id)
    }

    pub async fn forget_room(&self, account_id: Uuid, room_id: &str) -> Result<(), ApiError> {
        self.room_membership_no_body(account_id, room_id, "forget")
            .await
    }

    pub async fn invite_user(
        &self,
        account_id: Uuid,
        room_id: &str,
        user_id: &str,
    ) -> Result<(), ApiError> {
        let request = self
            .room_membership_request(account_id, room_id, "invite")
            .json(&serde_json::json!({ "user_id": user_id }));
        self.send_no_body(message_mutation(request)).await
    }

    pub async fn kick_user(
        &self,
        account_id: Uuid,
        room_id: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> Result<(), ApiError> {
        self.moderate_user(account_id, room_id, "kick", user_id, reason)
            .await
    }

    pub async fn ban_user(
        &self,
        account_id: Uuid,
        room_id: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> Result<(), ApiError> {
        self.moderate_user(account_id, room_id, "ban", user_id, reason)
            .await
    }

    pub async fn unban_user(
        &self,
        account_id: Uuid,
        room_id: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> Result<(), ApiError> {
        self.moderate_user(account_id, room_id, "unban", user_id, reason)
            .await
    }

    /// The account's notification settings (`GET …/notification-settings`).
    pub async fn notification_settings(
        &self,
        account_id: Uuid,
    ) -> Result<NotificationSettingsDto, ApiError> {
        let request = self.http.get(format!(
            "{}/v1/accounts/{}/notification-settings",
            self.base_url, account_id
        ));
        self.send(read_request(request)).await
    }

    /// Add or remove one keyword (`PUT …/notification-settings`) and return
    /// the settings after the write.
    pub async fn change_keyword(
        &self,
        account_id: Uuid,
        change: &KeywordChangeRequest,
    ) -> Result<NotificationSettingsDto, ApiError> {
        let request = self
            .http
            .put(format!(
                "{}/v1/accounts/{}/notification-settings",
                self.base_url, account_id
            ))
            .json(change);
        self.send(message_mutation(request)).await
    }

    /// The account's image packs (`GET …/image-packs`), read from Axon's store.
    pub async fn image_packs(&self, account_id: Uuid) -> Result<ImagePacksDto, ApiError> {
        let request = self.http.get(format!(
            "{}/v1/accounts/{account_id}/image-packs",
            self.base_url
        ));
        self.send_bounded(read_request(request), IMAGE_PACKS_LIMIT)
            .await
    }

    /// Offer a pack in every room, or stop (`PUT …/image-packs/enabled`).
    pub async fn set_image_pack_enabled(
        &self,
        account_id: Uuid,
        room_id: &str,
        state_key: &str,
        enabled: bool,
    ) -> Result<(), ApiError> {
        let request = self
            .http
            .put(format!(
                "{}/v1/accounts/{account_id}/image-packs/enabled",
                self.base_url
            ))
            .json(&serde_json::json!({
                "room_id": room_id,
                "state_key": state_key,
                "enabled": enabled,
            }));
        self.send_no_body(message_mutation(request)).await
    }

    /// Add or update a room tag (`PUT …/rooms/{room_id}/tags/{tag}`).
    pub async fn set_room_tag(
        &self,
        account_id: Uuid,
        room_id: &str,
        tag: &str,
        order: Option<f64>,
    ) -> Result<(), ApiError> {
        let request = self
            .http
            .put(format!(
                "{}/v1/accounts/{}/rooms/{}/tags/{}",
                self.base_url,
                account_id,
                path_segment(room_id),
                path_segment(tag)
            ))
            .json(&serde_json::json!({ "order": order }));
        self.send_no_body(message_mutation(request)).await
    }

    /// Remove a room tag (`DELETE …/rooms/{room_id}/tags/{tag}`).
    pub async fn remove_room_tag(
        &self,
        account_id: Uuid,
        room_id: &str,
        tag: &str,
    ) -> Result<(), ApiError> {
        let request = self.http.delete(format!(
            "{}/v1/accounts/{}/rooms/{}/tags/{}",
            self.base_url,
            account_id,
            path_segment(room_id),
            path_segment(tag)
        ));
        self.send_no_body(message_mutation(request)).await
    }

    async fn room_membership_no_body(
        &self,
        account_id: Uuid,
        room_id: &str,
        verb: &str,
    ) -> Result<(), ApiError> {
        let request = self.room_membership_request(account_id, room_id, verb);
        self.send_no_body(message_mutation(request)).await
    }

    fn room_membership_request(
        &self,
        account_id: Uuid,
        room_id: &str,
        verb: &str,
    ) -> reqwest::RequestBuilder {
        self.http.post(format!(
            "{}/v1/accounts/{}/rooms/{}/{}",
            self.base_url,
            account_id,
            path_segment(room_id),
            verb
        ))
    }

    async fn moderate_user(
        &self,
        account_id: Uuid,
        room_id: &str,
        verb: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> Result<(), ApiError> {
        let request = self.room_membership_request(account_id, room_id, verb);
        let mut payload = serde_json::json!({ "user_id": user_id });
        if let Some(reason) = reason.filter(|reason| !reason.trim().is_empty()) {
            payload["reason"] = serde_json::json!(reason);
        }
        self.send_no_body(message_mutation(request).json(&payload))
            .await
    }

    /// Stage raw upload bytes ahead of a `send_media` call (ADR 0059/0062,
    /// `POST …/media/uploads`). `kind` is `"image"` or `"file"`, or `"video"`
    /// or `"audio"` against a server whose capabilities list them (ADR 0142
    /// section 1); the server rejects a kind whose `content_type` does not
    /// match it. `filename` is normalized server-side to its basename.
    pub async fn stage_upload(
        &self,
        account_id: Uuid,
        kind: &str,
        filename: &str,
        content_type: Option<&str>,
        bytes: Vec<u8>,
    ) -> Result<StagedUploadDto, ApiError> {
        let mut request = self
            .http
            .post(format!(
                "{}/v1/accounts/{}/media/uploads",
                self.base_url, account_id
            ))
            .query(&[("kind", kind), ("filename", filename)])
            .timeout(UPLOAD_TIMEOUT)
            .body(bytes);
        if let Some(content_type) = content_type {
            request = request.header(reqwest::header::CONTENT_TYPE, content_type);
        }
        self.send(request).await
    }

    /// Send a previously staged upload into a room (ADR 0059/0062,
    /// `POST …/rooms/{room_id}/send-media`), claiming `upload_id`. `txn_id`
    /// names the send across its retries (ADR 0142 section 4): send it only
    /// to a server that advertises `send_media_thumbnails`.
    pub async fn send_media(
        &self,
        account_id: Uuid,
        room_id: &str,
        upload_id: Uuid,
        caption: Option<&str>,
        relation: SendRelation<'_>,
        txn_id: Option<&str>,
    ) -> Result<SendResultDto, ApiError> {
        let request =
            self.send_media_request(account_id, room_id, upload_id, caption, relation, txn_id);
        self.send(request).await
    }

    fn send_media_request(
        &self,
        account_id: Uuid,
        room_id: &str,
        upload_id: Uuid,
        caption: Option<&str>,
        relation: SendRelation<'_>,
        txn_id: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let request = self.http.post(format!(
            "{}/v1/accounts/{}/rooms/{}/send-media",
            self.base_url,
            account_id,
            path_segment(room_id)
        ));
        let mut payload = serde_json::json!({ "upload_id": upload_id });
        if let Some(caption) = caption {
            payload["caption"] = serde_json::json!(caption);
        }
        if let Some(reply_to) = relation.reply_to {
            payload["reply_to"] = serde_json::json!(reply_to);
        }
        if let Some(thread_root) = relation.thread_root {
            payload["thread_root"] = serde_json::json!(thread_root);
        }
        if let Some(txn_id) = txn_id {
            payload["txn_id"] = serde_json::json!(txn_id);
        }
        request.timeout(SEND_MEDIA_TIMEOUT).json(&payload)
    }

    /// Download media identified by an `mxc://` URI, routed through the Axon
    /// server's authenticated media proxy. The server name and media ID are
    /// extracted from the URI and placed in the path. Responses larger than
    /// 20 MiB are refused so one event cannot exhaust the TUI's memory.
    pub async fn get_media(&self, account_id: Uuid, mxc_url: &str) -> Result<Vec<u8>, ApiError> {
        let rest = mxc_url
            .strip_prefix("mxc://")
            .ok_or_else(|| ApiError::Url("not an mxc:// URI".to_owned()))?;
        let (server, media_id) = rest
            .split_once('/')
            .ok_or_else(|| ApiError::Url("malformed mxc:// URI".to_owned()))?;
        if server.is_empty() || media_id.is_empty() {
            return Err(ApiError::Url("malformed mxc:// URI".to_owned()));
        }
        let request = media_request(self.http.get(format!(
            "{}/v1/media/{}/{}/{}",
            self.base_url,
            account_id,
            path_segment(server),
            path_segment(media_id),
        )));
        let response = request.send().await?;
        let status = response.status();
        if status.is_success() {
            if response
                .content_length()
                .is_some_and(|length| length > MAX_MEDIA_BYTES as u64)
            {
                return Err(ApiError::Url(format!(
                    "media exceeds {} MiB limit",
                    MAX_MEDIA_BYTES / 1024 / 1024
                )));
            }
            let mut bytes = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                if bytes.len().saturating_add(chunk.len()) > MAX_MEDIA_BYTES {
                    return Err(ApiError::Url(format!(
                        "media exceeds {} MiB limit",
                        MAX_MEDIA_BYTES / 1024 / 1024
                    )));
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(bytes)
        } else {
            let text = response.text().await?;
            Err(ApiError::Status {
                status,
                message: text,
            })
        }
    }

    pub async fn get_event(&self, account_id: Uuid, event_id: &str) -> Result<EventDto, ApiError> {
        let request = self.http.get(format!(
            "{}/v1/accounts/{}/events/{}",
            self.base_url,
            account_id,
            path_segment(event_id)
        ));
        self.send(read_request(request)).await
    }

    /// List the room's thread roots, most-recently-active first (ADR 0032 M3).
    /// An unknown room or a room with no threads yields an empty list.
    pub async fn room_threads(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<Vec<ThreadSummaryDto>, ApiError> {
        let request = self.http.get(format!(
            "{}/v1/accounts/{}/rooms/{}/threads",
            self.base_url,
            account_id,
            path_segment(room_id)
        ));
        self.send(read_request(request)).await
    }

    /// A page of a single thread's members, newest first, reusing the room
    /// timeline's opaque cursor pagination (ADR 0032 M3).
    pub async fn thread_timeline(
        &self,
        account_id: Uuid,
        room_id: &str,
        root_id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<TimelinePage, ApiError> {
        let mut request = self.http.get(format!(
            "{}/v1/accounts/{}/rooms/{}/threads/{}/timeline",
            self.base_url,
            account_id,
            path_segment(room_id),
            path_segment(root_id)
        ));
        let limit = limit.to_string();
        request = request.query(&[("limit", limit.as_str())]);
        if let Some(cursor) = cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        self.send(read_request(request)).await
    }

    /// Start an outgoing SAS flow (ADR 0028 §1, ADR 0040). The target is either a
    /// `device_id` (self-verification of the account's own device) or a `user_id`
    /// (cross-user verification of another user). The returned `flow_id` is stable
    /// for the flow's lifetime.
    pub async fn start_verification(
        &self,
        account_id: Uuid,
        user_id: Option<&str>,
        device_id: Option<&str>,
    ) -> Result<StartVerifyResponse, ApiError> {
        let mut body = serde_json::Map::new();
        if let Some(user_id) = user_id {
            body.insert("user_id".to_owned(), user_id.into());
        }
        if let Some(device_id) = device_id {
            body.insert("device_id".to_owned(), device_id.into());
        }
        let request = self
            .http
            .post(format!("{}/v1/accounts/{account_id}/verify", self.base_url))
            .json(&serde_json::Value::Object(body));
        self.send(lifecycle(request)).await
    }

    /// List a user's Matrix devices (`GET …/accounts/{id}/devices`, M16).
    pub async fn list_devices(&self, account_id: Uuid) -> Result<DeviceListDto, ApiError> {
        let request = self.http.get(format!(
            "{}/v1/accounts/{account_id}/devices",
            self.base_url
        ));
        self.send(read_request(request)).await
    }

    /// List the account's active/recent verification flows. Used on reconnect to
    /// discover a request that arrived while disconnected (ADR 0028 §3).
    pub async fn list_flows(&self, account_id: Uuid) -> Result<Vec<FlowDto>, ApiError> {
        let request = self
            .http
            .get(format!("{}/v1/accounts/{account_id}/verify", self.base_url));
        self.send(read_request(request)).await
    }

    /// Re-read one flow's state. A 404 (see [`ApiError::is_not_found`]) means the
    /// server has no record of the flow — treated as an implicit cancellation by
    /// the caller (ADR 0028 §3).
    pub async fn get_flow(&self, account_id: Uuid, flow_id: &str) -> Result<FlowDto, ApiError> {
        let request = self.http.get(format!(
            "{}/v1/accounts/{}/verify/{}",
            self.base_url,
            account_id,
            path_segment(flow_id)
        ));
        self.send(read_request(request)).await
    }

    /// Confirm the SAS values match. Idempotent server-side.
    pub async fn confirm_verification(
        &self,
        account_id: Uuid,
        flow_id: &str,
    ) -> Result<(), ApiError> {
        let request = self.http.post(format!(
            "{}/v1/accounts/{}/verify/{}/confirm",
            self.base_url,
            account_id,
            path_segment(flow_id)
        ));
        self.send_no_body(lifecycle(request)).await
    }

    /// Accept a request that the peer made. Idempotent server-side.
    pub async fn accept_verification(
        &self,
        account_id: Uuid,
        flow_id: &str,
    ) -> Result<(), ApiError> {
        let request = self.http.post(format!(
            "{}/v1/accounts/{}/verify/{}/accept",
            self.base_url,
            account_id,
            path_segment(flow_id)
        ));
        self.send_no_body(lifecycle(request)).await
    }

    /// Cancel the flow. Idempotent server-side (safe on already-terminal flows).
    pub async fn cancel_verification(
        &self,
        account_id: Uuid,
        flow_id: &str,
    ) -> Result<(), ApiError> {
        let request = self.http.post(format!(
            "{}/v1/accounts/{}/verify/{}/cancel",
            self.base_url,
            account_id,
            path_segment(flow_id)
        ));
        self.send_no_body(lifecycle(request)).await
    }

    /// Fetch the per-event verification bundle (M7c / ADR 0031): the at-decrypt
    /// snapshot plus live cross-signing evidence. Returned raw for display.
    pub async fn get_verification_bundle(
        &self,
        account_id: Uuid,
        event_id: &str,
    ) -> Result<Value, ApiError> {
        let request = self.http.get(format!(
            "{}/v1/accounts/{}/events/{}/verification",
            self.base_url,
            account_id,
            path_segment(event_id)
        ));
        self.send(read_request(request)).await
    }

    /// Bound new list/preference reads before allocating from the response.
    async fn send_bounded<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        limit: usize,
    ) -> Result<T, ApiError> {
        match self.send_bounded_counted(request, limit).await {
            Ok((data, _)) => Ok(data),
            Err(BoundedBodyError::TooLarge) => {
                Err(ApiError::Request(RESPONSE_SIZE_LIMIT_ERROR.to_owned()))
            }
            Err(BoundedBodyError::Other(err)) => Err(err),
        }
    }

    async fn send_bounded_counted<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        limit: usize,
    ) -> Result<(T, usize), BoundedBodyError> {
        let response = request
            .send()
            .await
            .map_err(|err| BoundedBodyError::Other(err.into()))?;
        let status = response.status();
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|err| BoundedBodyError::Other(err.into()))?;
            if chunk.len() > limit.saturating_sub(bytes.len()) {
                return Err(BoundedBodyError::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        Self::decode_response(status, &bytes, || "invalid API error response".to_owned())
            .map(|data| (data, bytes.len()))
            .map_err(BoundedBodyError::Other)
    }

    fn decode_response<T: DeserializeOwned>(
        status: reqwest::StatusCode,
        bytes: &[u8],
        fallback: impl FnOnce() -> String,
    ) -> Result<T, ApiError> {
        if status.is_success() {
            let envelope: ApiResponse<T> = serde_json::from_slice(bytes)?;
            Ok(envelope.data)
        } else {
            let message = serde_json::from_slice::<ErrorResponse>(bytes)
                .map(|body| format!("{}: {}", body.error.code, body.error.message))
                .unwrap_or_else(|_| fallback());
            Err(ApiError::Status { status, message })
        }
    }

    async fn send<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T, ApiError> {
        let response = request.send().await?;
        let status = response.status();
        let text = response.text().await?;
        Self::decode_response(status, text.as_bytes(), || text.clone())
    }

    async fn send_no_body(&self, request: reqwest::RequestBuilder) -> Result<(), ApiError> {
        let response = request.send().await?;
        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            let text = response.text().await?;
            let message = serde_json::from_str::<ErrorResponse>(&text)
                .map(|body| format!("{}: {}", body.error.code, body.error.message))
                .unwrap_or_else(|_| text);
            Err(ApiError::Status { status, message })
        }
    }

    pub fn ws_url(&self) -> Result<String, ApiError> {
        let url =
            reqwest::Url::parse(&self.base_url).map_err(|err| ApiError::Url(err.to_string()))?;
        let scheme = match url.scheme() {
            "http" => "ws",
            "https" => "wss",
            other => return Err(ApiError::UnsupportedScheme(other.to_owned())),
        };
        let mut url = url;
        url.set_scheme(scheme)
            .map_err(|_| ApiError::UnsupportedScheme(scheme.to_owned()))?;
        url.set_path("/v1/ws");
        url.set_query(None);
        Ok(url.to_string())
    }
}

/// The part of an account's notification settings `/keyword` uses.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct NotificationSettingsDto {
    /// `None` from a server older than keywords.
    #[serde(default)]
    pub keywords: Option<Vec<String>>,
    /// Nothing notifies while this is on.
    #[serde(default)]
    pub all_disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeywordChangeRequest {
    AddKeyword(String),
    /// Spelled as the server lists it.
    RemoveKeyword(String),
}

fn read_request(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    request.timeout(HTTP_REQUEST_TIMEOUT)
}

fn lifecycle(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    request.timeout(LIFECYCLE_TIMEOUT)
}

fn message_mutation(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    request.timeout(MESSAGE_MUTATION_TIMEOUT)
}

fn media_request(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    request.timeout(MEDIA_TIMEOUT)
}

pub(crate) fn bearer_value_str(token: &str) -> String {
    format!("Bearer {token}")
}

pub async fn websocket_task(client: AxonClient, tx: mpsc::UnboundedSender<LiveFrame>) {
    let url = match client.ws_url() {
        Ok(url) => url,
        Err(err) => {
            let _ = tx.send(LiveFrame::Disconnected(err.to_string()));
            return;
        }
    };

    let mut backoff = LIVE_RECONNECT_INITIAL_BACKOFF;
    loop {
        let req_result: Result<_, String> = (|| {
            use tokio_tungstenite::tungstenite::client::IntoClientRequest;
            use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION as WS_AUTHORIZATION;
            use tokio_tungstenite::tungstenite::http::HeaderValue as WsHeaderValue;
            let mut req = url
                .as_str()
                .into_client_request()
                .map_err(|e| e.to_string())?;
            if let Some(t) = client.token.as_deref() {
                let value =
                    WsHeaderValue::from_str(&bearer_value_str(t)).map_err(|e| e.to_string())?;
                req.headers_mut().insert(WS_AUTHORIZATION, value);
            }
            Ok(req)
        })();
        let reason = match req_result {
            Err(e) => e,
            Ok(req) => match tokio_tungstenite::connect_async(req).await {
                Ok((mut socket, _)) => {
                    let _ = tx.send(LiveFrame::Connected);
                    backoff = LIVE_RECONNECT_INITIAL_BACKOFF;
                    read_websocket(&mut socket, &tx).await
                }
                Err(err) => err.to_string(),
            },
        };

        let _ = tx.send(LiveFrame::Reconnecting {
            reason,
            delay: backoff,
        });
        sleep(backoff).await;
        backoff = next_live_reconnect_backoff(backoff);
    }
}

async fn read_websocket<S>(
    socket: &mut tokio_tungstenite::WebSocketStream<S>,
    tx: &mpsc::UnboundedSender<LiveFrame>,
) -> String
where
    tokio_tungstenite::WebSocketStream<S>:
        futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    while let Some(frame) = socket.next().await {
        match frame {
            Ok(Message::Text(text)) => {
                if let Some(frame) = decode_ws_frame(&text) {
                    let _ = tx.send(frame);
                }
            }
            Ok(Message::Close(_)) => return "websocket closed".to_owned(),
            Ok(_) => {}
            Err(err) => return err.to_string(),
        }
    }
    "websocket closed".to_owned()
}

/// Decode a single `/v1/ws` text frame into the [`LiveFrame`] to forward, or
/// `None` for a frame kind the client does not consume (forward-compatibility:
/// an unknown `type` is ignored, never an error). Malformed JSON or a payload
/// that does not match its declared `type` becomes a [`LiveFrame::ProtocolError`]
/// so the failure is visible rather than silent.
fn decode_ws_frame(text: &str) -> Option<LiveFrame> {
    let envelope: WsEnvelope<Value> = match serde_json::from_str(text) {
        Ok(envelope) => envelope,
        Err(err) => return Some(LiveFrame::ProtocolError(err.to_string())),
    };
    let kind = match VerificationFrameKind::from_type(&envelope.kind) {
        Some(kind) => {
            let payload: VerificationFrameDto = match serde_json::from_value(envelope.payload) {
                Ok(payload) => payload,
                Err(err) => return Some(LiveFrame::ProtocolError(err.to_string())),
            };
            return Some(LiveFrame::Verification(VerificationFrame {
                account_id: envelope.account_id,
                kind,
                payload,
            }));
        }
        None => envelope.kind.as_str(),
    };
    match kind {
        "timeline.event" => {
            let event: EventDto = match serde_json::from_value(envelope.payload) {
                Ok(event) => event,
                Err(err) => return Some(LiveFrame::ProtocolError(err.to_string())),
            };
            if envelope.account_id != event.account_id {
                return Some(LiveFrame::ProtocolError(
                    "live frame account_id did not match payload".to_owned(),
                ));
            }
            Some(LiveFrame::Timeline(Box::new(event)))
        }
        "sender_trust.violation" => {
            let payload: SenderTrustViolationDto = match serde_json::from_value(envelope.payload) {
                Ok(payload) => payload,
                Err(err) => return Some(LiveFrame::ProtocolError(err.to_string())),
            };
            Some(LiveFrame::SenderTrustViolation {
                account_id: envelope.account_id,
                payload,
            })
        }
        "device_state.changed" => {
            let payload: DeviceStateChangedDto = match serde_json::from_value(envelope.payload) {
                Ok(payload) => payload,
                Err(err) => return Some(LiveFrame::ProtocolError(err.to_string())),
            };
            Some(LiveFrame::DeviceState {
                account_id: envelope.account_id,
                payload,
            })
        }
        "ephemeral.passthrough" => {
            let payload: EphemeralPassthroughDto = match serde_json::from_value(envelope.payload) {
                Ok(payload) => payload,
                Err(err) => return Some(LiveFrame::ProtocolError(err.to_string())),
            };
            Some(LiveFrame::Ephemeral {
                account_id: envelope.account_id,
                payload,
            })
        }
        "account_data.changed" => {
            let payload: AccountDataChangedDto = match serde_json::from_value(envelope.payload) {
                Ok(payload) => payload,
                Err(err) => return Some(LiveFrame::ProtocolError(err.to_string())),
            };
            Some(LiveFrame::AccountData {
                account_id: envelope.account_id,
                payload,
            })
        }
        "room_display_name.changed" => {
            let payload = match serde_json::from_value(envelope.payload) {
                Ok(payload) => payload,
                Err(err) => return Some(LiveFrame::ProtocolError(err.to_string())),
            };
            Some(LiveFrame::RoomDisplayName {
                account_id: envelope.account_id,
                payload,
            })
        }
        "account.own_identity_changed" => {
            let payload: OwnIdentityChangedDto = match serde_json::from_value(envelope.payload) {
                Ok(payload) => payload,
                Err(err) => return Some(LiveFrame::ProtocolError(err.to_string())),
            };
            Some(LiveFrame::OwnIdentityChanged {
                account_id: envelope.account_id,
                changed: payload.own_identity_changed,
            })
        }
        // The payload is not used: the account read has the same facts, and
        // also covers a frame this client missed.
        "account.state_changed" => Some(LiveFrame::AccountStateChanged),
        "room_details.changed" => {
            let payload = match serde_json::from_value(envelope.payload) {
                Ok(payload) => payload,
                Err(err) => return Some(LiveFrame::ProtocolError(err.to_string())),
            };
            Some(LiveFrame::RoomDetails {
                account_id: envelope.account_id,
                payload,
            })
        }
        "unread_counts.changed" => {
            let payload: UnreadCountsChangedDto = match serde_json::from_value(envelope.payload) {
                Ok(payload) => payload,
                Err(err) => return Some(LiveFrame::ProtocolError(err.to_string())),
            };
            Some(LiveFrame::UnreadCounts {
                account_id: envelope.account_id,
                payload,
            })
        }
        "poll.changed" => match serde_json::from_value(envelope.payload) {
            Ok(payload) => Some(LiveFrame::PollChanged {
                account_id: envelope.account_id,
                payload,
            }),
            Err(err) => Some(LiveFrame::ProtocolError(err.to_string())),
        },
        "preferences.changed" => match serde_json::from_value(envelope.payload) {
            Ok(payload) => Some(LiveFrame::Preferences(payload)),
            Err(err) => Some(LiveFrame::ProtocolError(err.to_string())),
        },
        "invite.added" => {
            let invite: InviteDto = match serde_json::from_value(envelope.payload) {
                Ok(invite) => invite,
                Err(err) => return Some(LiveFrame::ProtocolError(err.to_string())),
            };
            if envelope.account_id != invite.account_id {
                return Some(LiveFrame::ProtocolError(
                    "live frame account_id did not match payload".to_owned(),
                ));
            }
            Some(LiveFrame::InviteAdded(invite))
        }
        "invite.removed" => {
            // The account is the envelope's. The payload is only `room_id`;
            // an extra `account_id` field is ignored.
            let payload: InviteRemovedDto = match serde_json::from_value(envelope.payload) {
                Ok(payload) => payload,
                Err(err) => return Some(LiveFrame::ProtocolError(err.to_string())),
            };
            Some(LiveFrame::InviteRemoved {
                account_id: envelope.account_id,
                room_id: payload.room_id,
            })
        }
        _ => None,
    }
}

fn next_live_reconnect_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(LIVE_RECONNECT_MAX_BACKOFF)
}

#[derive(Debug)]
pub enum LiveFrame {
    /// An account was signed in, signed out or deleted, by any client or by its
    /// homeserver (ADR 0154).
    AccountStateChanged,
    OwnIdentityChanged {
        account_id: Uuid,
        changed: bool,
    },
    RoomDetails {
        account_id: Uuid,
        payload: RoomDetailsChangedDto,
    },
    RoomDisplayName {
        account_id: Uuid,
        payload: RoomDisplayNameChangedDto,
    },
    /// Instance-scoped, including when the envelope account is the nil UUID.
    Preferences(PreferencesChangedDto),
    Connected,
    Reconnecting {
        reason: String,
        delay: Duration,
    },
    Disconnected(String),
    ProtocolError(String),
    Timeline(Box<EventDto>),
    /// A `verification.*` SAS frame (ADR 0027/0028). The lossy broadcast bus may
    /// drop frames, so the client treats these as hints and re-reads
    /// `GET …/verify/{flow_id}` on reconnect (ADR 0028 §3).
    Verification(VerificationFrame),
    /// A `sender_trust.violation` overlay frame (ADR 0031 / M7c).
    SenderTrustViolation {
        account_id: Uuid,
        payload: SenderTrustViolationDto,
    },
    /// A `device_state.changed` frame (M12, ADR 0048): another device wrote
    /// drafts / read markers. Frames carrying this client's own `device_id`
    /// are its own PUTs echoed back and must be ignored (echo suppression).
    DeviceState {
        account_id: Uuid,
        payload: DeviceStateChangedDto,
    },
    /// An `ephemeral.passthrough` frame (M18, ADR 0056): an allowlisted raw
    /// ephemeral event (typing, receipts) forwarded from the homeserver. Lossy
    /// like the rest of the bus, so typing overlays are cleared on reconnect.
    Ephemeral {
        account_id: Uuid,
        payload: EphemeralPassthroughDto,
    },
    /// An `account_data.changed` frame (ADR 0103): persisted `m.tag` /
    /// `m.direct`. Clients patch `RoomDto.tags` / `is_direct`.
    AccountData {
        account_id: Uuid,
        payload: AccountDataChangedDto,
    },
    /// An `unread_counts.changed` frame (ADR 0070, ADR 0115): a room's
    /// server-derived unread counts.
    UnreadCounts {
        account_id: Uuid,
        payload: UnreadCountsChangedDto,
    },
    /// A `poll.changed` frame (ADR 0155 section 6): read the poll again.
    PollChanged {
        account_id: Uuid,
        payload: PollChangedDto,
    },
    /// An `invite.added` frame (ADR 0091). The payload carries its account.
    InviteAdded(InviteDto),
    /// An `invite.removed` frame. The payload is only `room_id`; `account_id`
    /// is the envelope's, so two accounts invited to one room stay distinct.
    InviteRemoved {
        account_id: Uuid,
        room_id: String,
    },
}

/// Only grouping fields are decoded; discovered summaries do not own membership.
#[derive(Debug, Deserialize)]
pub(crate) struct SpaceHierarchyPage {
    pub room_id: String,
    pub children: Vec<SpaceHierarchyChild>,
    // Missing is malformed, rather than an implicit last page.
    #[serde(deserialize_with = "Option::deserialize")]
    pub next_cursor: Option<String>,
    pub total_children: u64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SpaceHierarchyChild {
    pub parent_room_id: String,
    pub room_id: String,
    /// Empty/missing routing servers mean the relationship has been removed.
    #[serde(default)]
    pub via: Vec<String>,
}

/// A `/space` page. Unlike [`SpaceHierarchyPage`], it decodes the
/// discovered summaries and the crawl status the popup shows.
#[derive(Debug, Deserialize)]
pub(crate) struct SpaceChildrenPage {
    pub room_id: String,
    pub children: Vec<SpaceChildRow>,
    // Missing is malformed, rather than an implicit last page.
    #[serde(deserialize_with = "Option::deserialize")]
    pub next_cursor: Option<String>,
    pub total_children: u64,
    #[serde(default)]
    pub discovery: SpaceDiscoveryDto,
}

/// One child of a joined space. `name`, `avatar_url`, and `room_type` are
/// synced state; `discovered` is the separate space-directory answer and is
/// always `null` for a joined child (ADR 0128 decision 1).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct SpaceChildRow {
    pub parent_room_id: String,
    pub room_id: String,
    #[serde(default)]
    pub via: Vec<String>,
    #[serde(default)]
    pub suggested: bool,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub room_type: Option<String>,
    #[serde(default)]
    pub joined: bool,
    #[serde(default)]
    pub discovered: Option<DiscoveredRoomDto>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DiscoveryStatus {
    Available,
    NotReturned,
    Forbidden,
    NotFound,
    #[serde(other)]
    Unrecognized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DiscoverySource {
    Hierarchy,
    Summary,
    #[serde(other)]
    Unrecognized,
}

/// A summary of an unjoined room from the account's homeserver. Every field
/// is `None` when the latest answer omitted or withheld it, or when `status`
/// is not `available`. A missing `encryption` means unknown, never
/// unencrypted.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct DiscoveredRoomDto {
    pub status: DiscoveryStatus,
    pub source: DiscoverySource,
    /// Unix milliseconds from the server's clock.
    pub observed_at: i64,
    pub expires_at: i64,
    #[serde(default)]
    pub withheld: Vec<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default)]
    pub canonical_alias: Option<String>,
    #[serde(default)]
    pub num_joined_members: Option<i64>,
    #[serde(default)]
    pub join_rule: Option<String>,
    #[serde(default)]
    pub room_type: Option<String>,
    #[serde(default)]
    pub world_readable: Option<bool>,
    #[serde(default)]
    pub guest_can_join: Option<bool>,
    #[serde(default)]
    pub encryption: Option<String>,
    #[serde(default)]
    pub room_version: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CrawlOutcome {
    InProgress,
    Complete,
    Truncated,
    Failed,
    #[serde(other)]
    Unrecognized,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DiscoverySupport {
    #[default]
    Unknown,
    Supported,
    Unsupported,
    #[serde(other)]
    Unrecognized,
}

/// A space's discovery crawl (ADR 0128 decision 3). `state` is in memory on
/// the server, so it reads `idle` after a restart.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub(crate) struct SpaceDiscoveryDto {
    #[serde(default)]
    pub state: DetailRefreshState,
    #[serde(default)]
    pub outcome: Option<CrawlOutcome>,
    #[serde(default)]
    pub pages: i64,
    #[serde(default)]
    pub rooms_cached: i64,
    #[serde(default)]
    pub completed_at: Option<i64>,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub support: DiscoverySupport,
    /// Allowlisted category; never upstream text.
    #[serde(default)]
    pub failure: Option<String>,
    #[serde(default)]
    pub next_attempt_at: Option<i64>,
}

/// `GET …/discovery` for one selected unjoined room.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct RoomDiscoveryDto {
    pub room_id: String,
    /// Axon may ask the homeserver about this room.
    #[serde(default)]
    pub eligible: bool,
    #[serde(default)]
    pub discovered: Option<DiscoveredRoomDto>,
    #[serde(default)]
    pub support: DiscoverySupport,
    #[serde(default)]
    pub refresh: DetailRefreshDto,
}

#[derive(Debug, Deserialize)]
struct OwnIdentityChangedDto {
    own_identity_changed: bool,
}

#[derive(Debug, Deserialize)]
pub struct RoomDetailsChangedDto {
    pub room_id: String,
    pub sources: Vec<RoomDetailSource>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomDetailSource {
    Metadata,
    MemberCounts,
    Members,
    IdentityChanges,
    HomeserverDetails,
    /// A crawl of this space committed a changed page or ended.
    SpaceHierarchy,
    /// A room-summary job changed this unjoined room's discovery row.
    Discovery,
    /// A pack in one of the account's rooms changed (ADR 0156 section 4).
    ImagePacks,
    /// The account joined or left a room, or a space link changed.
    SpaceGraph,
    #[serde(other)]
    Unrecognized,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetailRefreshState {
    #[default]
    Idle,
    Queued,
    Running,
    #[serde(other)]
    Unrecognized,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct DetailRefreshDto {
    #[serde(default)]
    pub state: DetailRefreshState,
    #[serde(default)]
    pub failure: Option<String>,
    /// Unix milliseconds before which acquisition will not retry.
    #[serde(default)]
    pub next_attempt_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HomeserverDetailStatus {
    #[default]
    Unknown,
    Available,
    Partial,
    TooLarge,
    Forbidden,
    NotFound,
    Unsupported,
    #[serde(other)]
    Unrecognized,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct HomeserverDetailDto<T> {
    #[serde(default)]
    pub status: HomeserverDetailStatus,
    #[serde(flatten)]
    pub content: T,
    /// Unix milliseconds from the server's clock.
    #[serde(default)]
    pub fetched_at: Option<i64>,
    /// Unix milliseconds at which the last answer expires.
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub refresh: DetailRefreshDto,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct LocalAliasesContent {
    #[serde(default)]
    pub aliases: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectoryVisibility {
    Public,
    Private,
    #[serde(other)]
    Unrecognized,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct DirectoryVisibilityContent {
    #[serde(default)]
    pub visibility: Option<DirectoryVisibility>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RoomHomeserverDetailsDto {
    #[serde(default)]
    pub local_aliases: HomeserverDetailDto<LocalAliasesContent>,
    #[serde(default)]
    pub directory_visibility: HomeserverDetailDto<DirectoryVisibilityContent>,
}

#[derive(Debug, Deserialize)]
pub struct PreferenceDto {
    pub value: Value,
}

#[derive(Debug, Deserialize)]
pub struct PreferencesChangedDto {
    pub key: String,
    pub value: Value,
    pub device_id: Uuid,
}

/// Which `verification.*` frame this is. Mirrors the server's frame-kind tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationFrameKind {
    Requested,
    Sas,
    Done,
    Cancelled,
}

impl VerificationFrameKind {
    /// Map a `/v1/ws` envelope `type` tag to its kind, or `None` if the tag is
    /// not a verification frame.
    fn from_type(kind: &str) -> Option<Self> {
        match kind {
            "verification.requested" => Some(Self::Requested),
            "verification.sas" => Some(Self::Sas),
            "verification.done" => Some(Self::Done),
            "verification.cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// A decoded `verification.*` frame: its kind plus the wire payload.
#[derive(Debug, Clone)]
pub struct VerificationFrame {
    pub account_id: Uuid,
    pub kind: VerificationFrameKind,
    pub payload: VerificationFrameDto,
}

/// The wire payload shared by all `verification.*` frames. Fields that don't
/// apply to a given stage are omitted by the server: `emoji`/`decimals` only on
/// `verification.sas`, `reason` only on `verification.cancelled`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct VerificationFrameDto {
    pub flow_id: String,
    /// The user being verified — own user id (self-verification) or the peer's
    /// (cross-user, ADR 0040). Defaulted for forward-compatibility with servers
    /// that predate the field.
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub emoji: Option<Vec<EmojiDto>>,
    #[serde(default)]
    pub decimals: Option<[u16; 3]>,
    #[serde(default)]
    pub reason: Option<String>,
    /// Only on `verification.requested`: whether the request waits for the user
    /// to accept it. `None` is an older server, which accepts by itself.
    #[serde(default)]
    pub needs_accept: Option<bool>,
}

/// The wire payload for a `sender_trust.violation` frame.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SenderTrustViolationDto {
    pub user_id: String,
    #[serde(default)]
    pub verification_violation: bool,
}

/// The wire payload for a `device_state.changed` frame (M12): the originating
/// device, the namespace, and the written entries — a JSON `null` value means
/// the key was deleted on that device. The wire also carries `updated_at`,
/// which this client doesn't consume (server-clock LWW needs no client-side
/// timestamp comparison).
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceStateChangedDto {
    pub device_id: Uuid,
    pub namespace: String,
    #[serde(default)]
    pub entries: HashMap<String, Value>,
}

/// The wire payload for an `ephemeral.passthrough` frame (M18, ADR 0056): an
/// allowlisted raw Matrix ephemeral event (`m.typing`, `m.receipt`) forwarded
/// verbatim. `room_id` is absent for account-scoped signals (none today);
/// `content` is the untouched Matrix `content`, parsed by the ephemeral store.
#[derive(Debug, Clone, Deserialize)]
pub struct EphemeralPassthroughDto {
    #[serde(default)]
    pub room_id: Option<String>,
    pub event_type: String,
    #[serde(default)]
    pub content: Value,
}

/// One namespace of per-device state as returned by
/// `GET /v1/devices/{device_id}/state/{namespace}` (M12): the merged
/// last-write-wins view across all the account's devices. Only the fields
/// this client consumes are declared; the wire also carries `namespace` and
/// per-entry `device_id`/`updated_at`.
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceStateDto {
    #[serde(default)]
    pub entries: HashMap<String, DeviceStateEntryDto>,
}

/// One winning entry in a merged device-state read (M12).
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceStateEntryDto {
    pub value: Value,
}

#[derive(Debug, Deserialize)]
pub struct ApiResponse<T> {
    pub data: T,
}

#[derive(Debug, Deserialize)]
struct ErrorResponse {
    error: ErrorBody,
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    code: String,
    message: String,
}

#[derive(Debug, Deserialize)]
pub struct SendResultDto {
    pub event_id: String,
}

/// Optional relation a sent message carries (ADR 0032 M4). `reply_to` makes it a
/// plain reply (`m.in_reply_to`); `thread_root` makes it a thread member
/// (`rel_type: m.thread`). Default (both `None`) is an unrelated message; the
/// server builds the concrete `m.relates_to` from these fields.
#[derive(Debug, Clone, Copy, Default)]
pub struct SendRelation<'a> {
    pub reply_to: Option<&'a str>,
    pub thread_root: Option<&'a str>,
}

/// Response from `POST …/media/uploads` (ADR 0059/0062): the handle a later
/// `send_media` call claims. The server response carries additional metadata
/// (`kind`, `filename`, `content_type`, `size_bytes`, `expires_at`) that
/// axon-tui doesn't currently act on, so only `upload_id` is modeled —
/// `serde` ignores the rest rather than erroring on them.
#[derive(Debug, Clone, Deserialize)]
pub struct StagedUploadDto {
    pub upload_id: Uuid,
}

/// `GET /v1/capabilities` (ADR 0132 section 8), as far as the TUI reads it.
/// A server that predates a field omits it, which means it lacks that feature.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct CapabilitiesDto {
    /// The kinds `POST …/media/uploads` accepts (ADR 0142 section 1). Absent
    /// on a server that accepts only `image` and `file`.
    #[serde(default)]
    pub media_upload_kinds: Option<Vec<String>>,
    /// Whether `send-media` applies `info`, `thumbnail_upload_id` and
    /// `txn_id` (ADR 0142 section 4). An older server ignores them.
    #[serde(default)]
    pub send_media_thumbnails: bool,
    /// Whether the server has the poll endpoints (ADR 0155 section 7).
    #[serde(default)]
    pub polls: bool,
    /// Whether the server lists and enables image packs (ADR 0156 section 5).
    #[serde(default)]
    pub image_pack_management: bool,
}

/// `GET …/image-packs`: every pack an account can use, without the images.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ImagePacksDto {
    pub packs: Vec<ImagePackDto>,
    /// Enabled packs that are not in `packs`. They can still be disabled.
    #[serde(default)]
    pub unavailable: Vec<UnavailableImagePackDto>,
    /// There are more packs than are listed.
    #[serde(default)]
    pub partial: bool,
}

/// One listed pack, as far as the TUI reads it.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ImagePackDto {
    /// `None` for the account's legacy personal pack, which has no switch.
    #[serde(default)]
    pub room_id: Option<String>,
    /// `None` for the personal pack. An empty string is a valid key.
    #[serde(default)]
    pub state_key: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    /// `emoticon`, `sticker` or both.
    #[serde(default)]
    pub usage: Vec<String>,
    pub image_count: u64,
    /// In a pack room this account created.
    #[serde(default)]
    pub own: bool,
    /// Offered in every room.
    pub enabled: bool,
    /// Some of the content could not be read.
    #[serde(default)]
    pub partial: bool,
}

/// A pack the user enabled that cannot be offered now.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct UnavailableImagePackDto {
    pub room_id: String,
    pub state_key: String,
    /// The account is in the room, so the pack was deleted or has not synced.
    #[serde(default)]
    pub joined: bool,
}

/// `GET …/rooms/{room_id}/power_levels`, as far as the TUI reads it.
#[derive(Debug, Deserialize)]
pub(crate) struct PowerLevelsDto {
    own_level: MemberPower,
    redact: i64,
}

impl PowerLevelsDto {
    /// Whether this account may redact other people's messages, which is also
    /// what lets it end their polls (ADR 0155 section 2).
    pub(crate) fn can_redact_others(&self) -> bool {
        match self.own_level {
            MemberPower::Numeric(level) => level >= self.redact,
            MemberPower::Privileged(PrivilegedMemberPower::Infinite) => true,
        }
    }
}

/// `POST …/rooms/{room_id}/polls` without its `txn_id`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NewPollRequest {
    pub question: String,
    pub answers: Vec<String>,
    pub kind: PollKind,
    pub max_selections: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_root: Option<String>,
}

/// When a poll shows its results. Anything the TUI does not know is read as
/// hidden, as the server reads an unknown kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PollKind {
    Disclosed,
    #[serde(other)]
    Undisclosed,
}

/// A poll as the server counted it (ADR 0155 section 3). `Hash` because the
/// message layout is cached on what it draws.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
pub struct PollDto {
    /// The start event, which votes and ends name.
    pub event_id: String,
    pub question: String,
    pub answers: Vec<PollAnswerDto>,
    pub kind: PollKind,
    pub max_selections: u64,
    #[serde(default)]
    pub my_answers: Vec<String>,
    #[serde(default)]
    pub voter_count: u64,
    #[serde(default)]
    pub closed_at: Option<i64>,
    #[serde(default)]
    pub end_event_id: Option<String>,
    #[serde(default)]
    pub thread_root: Option<String>,
    /// Events that may be votes and could not be decrypted.
    #[serde(default)]
    pub undecryptable_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
pub struct PollAnswerDto {
    pub id: String,
    pub text: String,
    /// Absent while an undisclosed poll is open.
    #[serde(default)]
    pub count: Option<u64>,
    /// Only from [`AxonClient::get_poll`], and only for a disclosed poll.
    #[serde(default)]
    pub voters: Option<Vec<String>>,
}

/// Wire payload for `poll.changed`: the poll's start event, and no counts.
#[derive(Debug, Deserialize)]
pub struct PollChangedDto {
    pub room_id: String,
    pub event_id: String,
}

/// An account's effective media upload limit (`AccountDto.media_upload_limit`,
/// ADR 0143 section 6).
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub struct MediaUploadLimit {
    /// The largest upload Axon stages for the account: the lower of its own
    /// cap and the homeserver's `m.upload.size`. Staging answers `413` above
    /// it. It can change between reads.
    pub max_bytes: u64,
    /// The homeserver's limit, or `None` when it is unknown.
    #[serde(default)]
    pub homeserver_max_bytes: Option<u64>,
}

/// Response from `POST …/verify`: the transaction id for the new flow.
#[derive(Debug, Clone, Deserialize)]
pub struct StartVerifyResponse {
    pub flow_id: String,
}

/// A replayable SAS verification flow as returned by `GET …/verify` and
/// `GET …/verify/{flow_id}`. Mirrors the server's `FlowDto`
/// (`crates/axon-api/src/dto.rs`).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct FlowDto {
    pub flow_id: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub device_id: Option<String>,
    pub stage: FlowStage,
    #[serde(default)]
    pub emoji: Option<Vec<EmojiDto>>,
    #[serde(default)]
    pub decimals: Option<[u16; 3]>,
    #[serde(default)]
    pub cancel_reason: Option<String>,
    /// Whether the peer's request waits for the user to accept it. `None` is an
    /// older server, which accepts by itself.
    #[serde(default)]
    pub needs_accept: Option<bool>,
}

/// The lifecycle stage of a verification flow (server `FlowStageDto`).
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FlowStage {
    Requested,
    Ready,
    KeysExchanged,
    Confirmed,
    Done,
    Cancelled,
}

/// One SAS emoji: the symbol and its short English description.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct EmojiDto {
    pub symbol: String,
    pub description: String,
}

/// `GET /v1/accounts/{id}/devices` (M16): the resolved user plus their devices.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DeviceListDto {
    pub user_id: String,
    pub devices: Vec<DeviceListEntryDto>,
}

/// One Matrix device in [`DeviceListDto`]. Extra wire fields are ignored.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DeviceListEntryDto {
    pub device_id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    /// Locally or cross-signing trusted. Absent on an older Axon that predates
    /// the field; the picker then shows the device as not verified.
    #[serde(default)]
    pub is_verified: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct AccountDto {
    pub account_id: Uuid,
    pub user_id: String,
    pub state: AccountState,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub verified: Option<bool>,
    #[serde(default)]
    pub own_identity_changed: bool,
    /// When the homeserver ended the session and Axon signed the account out
    /// (ADR 0154). `None` after an ordinary logout, and on older servers.
    #[serde(default)]
    pub session_rejected_at: Option<String>,
    /// Live megolm-backup snapshot (ADR 0098). Orthogonal to `verified`.
    /// Absent on older Axon servers; defaults to the unknown snapshot.
    #[serde(default)]
    pub backup: BackupSnapshot,
    /// The account's effective upload limit (ADR 0143 section 6). Absent on
    /// a server that predates it, or one that advertises no limit.
    #[serde(default)]
    pub media_upload_limit: Option<MediaUploadLimit>,
}

impl AccountDto {
    /// When the homeserver ended this account's session, if that is why it is
    /// signed out (ADR 0154).
    pub fn session_ended_at(&self) -> Option<&str> {
        (self.state == AccountState::Deactivated)
            .then_some(self.session_rejected_at.as_deref())
            .flatten()
    }
}

/// Live megolm-backup observation from `AccountDto.backup`.
/// `recovery_state` is 4S completeness, not "history keys imported."
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
pub struct BackupSnapshot {
    #[serde(default)]
    pub exists_on_server: Option<bool>,
    #[serde(default)]
    pub this_device_uploading: bool,
    #[serde(default)]
    pub backup_state: BackupState,
    #[serde(default)]
    pub recovery_state: RecoveryState,
}

impl BackupSnapshot {
    /// Shared backup observations for `/status` and recovery results.
    /// 4S completeness is independent of history-key import.
    pub(crate) fn status_lines(&self) -> [String; 2] {
        let exists = match self.exists_on_server {
            Some(true) => "on homeserver",
            Some(false) => "none on homeserver",
            None => "existence unknown",
        };
        let uploading = if self.this_device_uploading {
            "this device uploading"
        } else {
            "this device not uploading"
        };
        [
            format!(
                "megolm backup: {exists}; {uploading}; state {}",
                self.backup_state.as_str()
            ),
            format!("4S secret storage: {}", self.recovery_state.as_str()),
        ]
    }
}

/// SDK backup machine state on the wire (ADR 0098).
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum BackupState {
    #[default]
    Unknown,
    Creating,
    Enabling,
    Resuming,
    Enabled,
    Downloading,
    Disabling,
}

impl BackupState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Creating => "creating",
            Self::Enabling => "enabling",
            Self::Resuming => "resuming",
            Self::Enabled => "enabled",
            Self::Downloading => "downloading",
            Self::Disabling => "disabling",
        }
    }
}

/// SDK `RecoveryState` on the wire (ADR 0098). Not "keys recovered."
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryState {
    #[default]
    Unknown,
    Enabled,
    Disabled,
    Incomplete,
}

impl RecoveryState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::Incomplete => "incomplete",
        }
    }
}

/// What `POST …/recover` or `POST …/backup/enable` did about megolm backup (ADR 0098).
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackupAction {
    Joined,
    Enabled,
    ExportPending,
    Failed,
    AlreadyUploading,
}

/// Flattened enable-backup 200 body: `AccountDto` plus `backup_action`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct EnableBackupResponse {
    #[serde(flatten)]
    pub account: AccountDto,
    pub backup_action: BackupAction,
}

/// Recover 200 means secret-storage import succeeded, not history recovery.
/// Older servers omit the sibling results; absence must not imply success.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RecoverResponse {
    #[serde(flatten)]
    pub account: AccountDto,
    #[serde(default, deserialize_with = "optional_recovery_result")]
    pub backup_action: Option<BackupAction>,
    #[serde(default, deserialize_with = "optional_recovery_result")]
    pub redecrypt: Option<RedecryptSummary>,
}

/// Optional observations cannot turn a successful import into a failure.
/// Discard an invalid observation as a whole rather than inventing zero counts.
fn optional_recovery_result<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// Stored-message re-decryption results, independent of device verification.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RedecryptSummary {
    pub selected: u64,
    pub attempted: u64,
    pub decrypted: u64,
    pub still_pending: u64,
    pub timed_out: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AccountState {
    Active,
    Deactivated,
    Deleting,
}

/// One room member from `GET …/rooms/{room_id}/members`.
#[derive(Debug, Clone, Deserialize)]
pub struct MemberDto {
    pub user_id: String,
    #[serde(default)]
    pub display_name: Option<String>,
}

/// The available portion of a room roster and its coverage (ADR 0137).
#[derive(Debug, Default, Deserialize)]
pub(crate) struct RoomMemberPage {
    pub members: Vec<RoomPageMember>,
    pub next_cursor: Option<String>,
    pub total: usize,
    pub complete: bool,
    pub snapshot: RoomMemberSnapshot,
    pub roles: MemberRoles,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RoomPageMember {
    pub user_id: String,
    pub membership: String,
    pub display_name: Option<String>,
    pub power_level: Option<MemberPower>,
    pub is_creator: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum MemberPower {
    Numeric(i64),
    Privileged(PrivilegedMemberPower),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PrivilegedMemberPower {
    Infinite,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MemberRoles {
    Resolved,
    #[default]
    Unavailable,
    #[serde(other)]
    Unrecognized,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RoomMemberSnapshot {
    pub status: HomeserverDetailStatus,
    pub fetched_at: Option<i64>,
    pub refresh: DetailRefreshDto,
}

/// Availability of one cached state snapshot from `GET …/metadata` (ADR 0111).
/// `Unknown` is not evidence that a setting is unset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotStatus {
    #[default]
    Unknown,
    Available,
    Partial,
    Unavailable,
    Invalid,
    TooLarge,
    /// A status this build does not know; shown as such rather than failing
    /// the whole read.
    #[serde(other)]
    Unrecognized,
}

/// One typed snapshot. `content` is present only for `Available`/`Partial`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct MetadataSnapshot<T> {
    #[serde(default)]
    pub status: SnapshotStatus,
    #[serde(default)]
    pub absence_confirmed_at: Option<i64>,
    #[serde(default)]
    pub absence_check: Option<DetailRefreshDto>,
    /// The state event's sender; the creator for versions whose create content
    /// omits `creator`.
    #[serde(default)]
    pub sender: Option<String>,
    /// Upstream event time, not a sync-freshness timestamp.
    #[serde(default)]
    pub origin_ts: Option<i64>,
    /// `Some(true)` is positive redaction evidence; the server never sends
    /// `false`, and `None` proves nothing.
    #[serde(default)]
    pub redacted: Option<bool>,
    /// Paths of malformed fields the server withheld, with `[]`/`.*` for list
    /// and map entries.
    #[serde(default)]
    pub invalid_fields: Vec<String>,
    #[serde(default = "Option::default")]
    pub content: Option<T>,
}

impl<T> Default for MetadataSnapshot<T> {
    fn default() -> Self {
        Self {
            status: SnapshotStatus::Unknown,
            absence_confirmed_at: None,
            absence_check: None,
            sender: None,
            origin_ts: None,
            redacted: None,
            invalid_fields: Vec::new(),
            content: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RoomAliasesContent {
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default)]
    pub alt_aliases: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RoomCreationContent {
    #[serde(default)]
    pub creator: Option<String>,
    #[serde(default)]
    pub additional_creators: Option<Vec<String>>,
    #[serde(default)]
    pub room_version: Option<String>,
    #[serde(default)]
    pub federate: Option<bool>,
    #[serde(default)]
    pub room_type: Option<String>,
    #[serde(default)]
    pub predecessor: Option<RoomPredecessorContent>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RoomPredecessorContent {
    pub room_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RoomJoinRulesContent {
    #[serde(default)]
    pub join_rule: Option<String>,
    #[serde(default)]
    pub allow: Option<Vec<RoomJoinCondition>>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RoomJoinCondition {
    #[serde(rename = "type")]
    pub condition_type: String,
    #[serde(default)]
    pub room_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RoomEncryptionContent {
    #[serde(default)]
    pub algorithm: Option<String>,
    #[serde(default)]
    pub rotation_period_ms: Option<u64>,
    #[serde(default)]
    pub rotation_period_msgs: Option<u64>,
}

/// Configured values as stored, not resolved permissions: omitted fields stay
/// omitted, and room-v12 creator privilege is not represented (#324).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RoomPowerLevelsContent {
    #[serde(default)]
    pub ban: Option<i64>,
    #[serde(default)]
    pub invite: Option<i64>,
    #[serde(default)]
    pub kick: Option<i64>,
    #[serde(default)]
    pub redact: Option<i64>,
    #[serde(default)]
    pub events_default: Option<i64>,
    #[serde(default)]
    pub state_default: Option<i64>,
    #[serde(default)]
    pub users_default: Option<i64>,
    #[serde(default)]
    pub users: Option<BTreeMap<String, i64>>,
    #[serde(default)]
    pub events: Option<BTreeMap<String, i64>>,
    #[serde(default)]
    pub notifications: Option<RoomNotificationLevels>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RoomNotificationLevels {
    #[serde(default)]
    pub room: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RoomServerAclContent {
    #[serde(default)]
    pub allow_ip_literals: Option<bool>,
    #[serde(default)]
    pub allow: Option<Vec<String>>,
    #[serde(default)]
    pub deny: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RoomHistoryVisibilityContent {
    #[serde(default)]
    pub history_visibility: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RoomGuestAccessContent {
    #[serde(default)]
    pub guest_access: Option<String>,
}

/// `GET …/rooms/{room_id}/metadata`. A snapshot a server omits reads as
/// `Unknown`, the same as one it has no cached tuple for.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RoomMetadataDto {
    #[serde(default)]
    pub aliases: MetadataSnapshot<RoomAliasesContent>,
    #[serde(default)]
    pub creation: MetadataSnapshot<RoomCreationContent>,
    #[serde(default)]
    pub join_rules: MetadataSnapshot<RoomJoinRulesContent>,
    #[serde(default)]
    pub encryption: MetadataSnapshot<RoomEncryptionContent>,
    #[serde(default)]
    pub power_levels: MetadataSnapshot<RoomPowerLevelsContent>,
    #[serde(default)]
    pub server_acl: MetadataSnapshot<RoomServerAclContent>,
    #[serde(default)]
    pub history_visibility: MetadataSnapshot<RoomHistoryVisibilityContent>,
    #[serde(default)]
    pub guest_access: MetadataSnapshot<RoomGuestAccessContent>,
}

/// The part of `GET …/rooms/{room_id}/info` the TUI reads.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RoomInfoDto {
    /// `None` when the server sent no such field (it predates member counts
    /// and never will observe one); `Some(None)` for `null`, not observed yet.
    #[serde(default, deserialize_with = "present")]
    pub member_counts: Option<Option<RoomMemberCountsDto>>,
    #[serde(default)]
    pub identity_changes: Option<Vec<RoomIdentityChange>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RoomIdentityChange {
    pub user_id: String,
    pub kind: IdentityChangeKind,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityChangeKind {
    PinViolation,
    VerificationViolation,
    #[serde(other)]
    Unrecognized,
}

impl IdentityChangeKind {
    fn action(self) -> Option<&'static str> {
        match self {
            Self::PinViolation => Some("accept"),
            Self::VerificationViolation => Some("withdraw_verification"),
            Self::Unrecognized => None,
        }
    }
}

/// Keeps a present-but-null field apart from an absent one.
fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RoomMemberCountsDto {
    pub joined: i64,
    pub invited: i64,
    /// When this pair last changed in Axon's cache (Unix ms). An unchanged
    /// confirmation keeps it, so it is not a freshness signal.
    pub observed_at: i64,
}

/// `GET …/rooms/{room_id}/upgrade`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RoomUpgradeDto {
    #[serde(default)]
    pub tombstoned_to: Option<String>,
    #[serde(default)]
    pub upgraded_from: Option<String>,
}

/// Matrix `m.favourite` — the durable meaning of a TUI pin (ADR 0103).
pub const FAVOURITE_TAG: &str = "m.favourite";

/// One tag on a room (`GET /v1/rooms`, ADR 0103). Empty `tags` is omitted on
/// the wire, so this defaults to `[]`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct RoomTag {
    pub name: String,
    #[serde(default)]
    pub order: Option<f64>,
}

/// Wire payload for `unread_counts.changed`; the account is on the envelope.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct UnreadCountsChangedDto {
    pub room_id: String,
    pub notification_count: u64,
    #[serde(default)]
    pub highlight_count: u64,
}

/// Wire payload for `account_data.changed`. `room_id` is omitted for global
/// account data (`m.direct`).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct AccountDataChangedDto {
    #[serde(default)]
    pub room_id: Option<String>,
    pub event_type: String,
    pub content: Value,
}

/// Request start travels with every room-list result, including search/lifecycle reads.
/// A live title received later must survive this snapshot.
#[derive(Debug)]
pub struct RoomListSnapshot {
    pub rooms: Vec<RoomDto>,
    pub started: Instant,
    /// The account the list was read for, or `None` for every account. A
    /// room missing from a read for another account says nothing about it.
    pub account_filter: Option<Uuid>,
}

/// One pending invite (`GET /v1/invites`, ADR 0091).
///
/// Identity is `(account_id, room_id)`. Optional fields default so an older
/// payload that omits them still decodes.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct InviteDto {
    pub account_id: Uuid,
    pub account_user_id: String,
    pub room_id: String,
    pub inviter_user_id: String,
    pub is_direct: bool,
    pub encrypted: bool,
    /// RFC 3339 timestamp. Axon stores it as a string, not a parsed instant.
    pub invited_at: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default)]
    pub canonical_alias: Option<String>,
    #[serde(default)]
    pub room_type: Option<String>,
    #[serde(default)]
    pub inviter_display_name: Option<String>,
}

impl InviteDto {
    /// Nonblank name, then canonical alias, then the room id.
    ///
    /// Invites have no SDK `display_name`. Room-title ADR 0118 does not apply
    /// that field here.
    pub fn title(&self) -> &str {
        [self.name.as_deref(), self.canonical_alias.as_deref()]
            .into_iter()
            .flatten()
            .find(|title| !title.trim().is_empty())
            .unwrap_or(&self.room_id)
    }
}

/// `GET /v1/invites` plus when the read started.
///
/// `not_found` is an older server (HTTP 404): an empty inbox, and not a
/// reconcile that clears suppression or settles a pending reject.
#[derive(Debug)]
pub struct InviteListSnapshot {
    pub invites: Vec<InviteDto>,
    pub started: Instant,
    pub not_found: bool,
}

/// `invite.removed` payload. The account is the WebSocket envelope's.
/// An extra `account_id` field is ignored.
#[derive(Debug, Deserialize)]
struct InviteRemovedDto {
    room_id: String,
}

#[cfg(test)]
impl From<Vec<RoomDto>> for RoomListSnapshot {
    fn from(rooms: Vec<RoomDto>) -> Self {
        Self {
            rooms,
            started: Instant::now(),
            account_filter: None,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct RoomDisplayNameChangedDto {
    pub room_id: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RoomDto {
    pub account_id: Uuid,
    #[serde(default)]
    pub account_user_id: Option<String>,
    pub room_id: String,
    pub name: Option<String>,
    pub topic: Option<String>,
    pub avatar_url: Option<String>,
    pub canonical_alias: Option<String>,
    /// SDK-calculated title; absent on older servers and null before reconciliation.
    #[serde(default)]
    pub display_name: Option<String>,
    /// `m.room.create` `type`, if any (for example `m.space`).
    #[serde(default)]
    pub room_type: Option<String>,
    pub last_activity_ts: i64,
    pub last_event_id: Option<String>,
    /// Server-derived unread notification count (ADR 0070, ADR 0115): the one
    /// source of a room's unread badge. Absent from an older server, where `0`
    /// reads as "nothing unread".
    #[serde(default)]
    pub notification_count: u64,
    /// Server-derived highlight (mention) count. Carried, not yet styled.
    #[serde(default)]
    pub highlight_count: u64,
    /// This account's `m.tag` entries. Omitted when empty on the wire.
    #[serde(default)]
    pub tags: Vec<RoomTag>,
    /// Whether this room appears in the account's global `m.direct` map.
    #[serde(default)]
    pub is_direct: bool,
}

impl RoomDto {
    pub fn title(&self) -> &str {
        [
            self.name.as_deref(),
            self.canonical_alias.as_deref(),
            self.display_name.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find(|title| !title.trim().is_empty())
        .unwrap_or(&self.room_id)
    }

    pub fn is_favourite(&self) -> bool {
        self.tags.iter().any(|tag| tag.name == FAVOURITE_TAG)
    }

    pub fn favourite_order(&self) -> Option<f64> {
        self.tags
            .iter()
            .find(|tag| tag.name == FAVOURITE_TAG)
            .and_then(|tag| tag.order)
    }
}

/// Parse `m.tag` account-data `content` into `Vec<RoomTag>`. Malformed or
/// missing content is untagged — a bad frame must not drop the room.
pub fn parse_room_tags(content: &Value) -> Vec<RoomTag> {
    let Some(tags) = content.get("tags").and_then(Value::as_object) else {
        return Vec::new();
    };
    tags.iter()
        .map(|(name, info)| RoomTag {
            name: name.clone(),
            order: info.get("order").and_then(Value::as_f64),
        })
        .collect()
}

/// Room ids listed in any array of an `m.direct` content object.
pub fn room_ids_in_direct_map(content: &Value) -> impl Iterator<Item = &str> {
    content
        .as_object()
        .into_iter()
        .flat_map(|map| map.values())
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_str)
}

#[derive(Debug, Clone, Deserialize)]
pub struct TimelinePage {
    pub events: Vec<EventDto>,
    pub next_cursor: Option<String>,
    pub portal_history: Option<PortalHistory>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct PortalHistory {
    pub created_ts: i64,
    pub bridge_ts: i64,
}

impl PortalHistory {
    pub(crate) fn position(self, event: &EventDto) -> (u8, i64, i64) {
        let segment = match event.origin_ts {
            timestamp if timestamp < self.created_ts => 1,
            timestamp if timestamp > self.bridge_ts => 2,
            _ => 0,
        };
        (segment, event.origin_ts, event.arrival_order)
    }
}

/// One thread root in the `GET …/rooms/{room_id}/threads` response (M8 / ADR
/// 0032 M3): the server-aggregated reply count and the id/timestamp of the most
/// recent member. The latest member's sender and body are not carried here, so
/// the TUI resolves them from the loaded slice when building a thread badge.
#[derive(Debug, Clone, Deserialize)]
pub struct ThreadSummaryDto {
    pub root_event_id: String,
    pub reply_count: i64,
    // `latest_reply_event_id` / `latest_reply_ts` are part of the wire shape but
    // the badge resolves the latest member's sender and body from the loaded
    // slice instead, so serde ignores the extra keys.
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchPage {
    pub results: Vec<SearchResultDto>,
    pub total: usize,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchResultDto {
    pub event: EventDto,
    pub score: f32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EventDto {
    pub account_id: Uuid,
    pub event_id: String,
    pub room_id: String,
    pub sender: String,
    #[serde(default)]
    pub state_key: Option<String>,
    /// Where this event falls in arrival order, the order in which the
    /// homeserver delivered the room's events, independent of `origin_ts`. An
    /// event the server backfilled sits before the newer ones it already held
    /// (#1612), so several can share a position.
    ///
    /// Every read surface sorts by `origin_ts` (display order), and the two
    /// disagree whenever a homeserver delivers an event stamped earlier than
    /// events already held — routinely, for a bridge backfilling a conversation
    /// into a freshly created portal. A Matrix read receipt is interpreted in
    /// arrival order, so marking a room read names the greatest `arrival_order`
    /// among the events actually displayed, not the display-last one
    /// (ADR 0089); see `app::read_markers`.
    ///
    /// Comparable only within one room of one account, and only for ordering —
    /// the values are not contiguous and carry no other meaning.
    ///
    /// Deliberately **not** `#[serde(default)]`, unlike the optional fields
    /// around it: the server always emits this, and a defaulted `0` is not
    /// inert. It would win the first receipt-target comparison in a session and
    /// refuse every later one, freezing the target on the first event forever —
    /// a quieter version of the bug ADR 0089 fixes. Failing to deserialize
    /// against an axon too old to send it is the correct, loud outcome.
    pub arrival_order: i64,
    pub origin_ts: i64,
    #[serde(rename = "type")]
    pub event_type: String,
    pub content: Option<Value>,
    pub body: Option<String>,
    pub relates_to: Option<Value>,
    pub redacted: bool,
    pub redaction_event_id: Option<String>,
    /// The `arrival_order` of [`redaction_event_id`](Self::redaction_event_id).
    ///
    /// The collapsed timeline strips bare redactions, so this is the only place
    /// a timeline read says where one arrived. A displayed event's redaction
    /// is a receipt candidate on the same terms as the event (#1273, ADR 0089):
    /// a room rule set to notify on every event counts redactions, and a
    /// trailing one is otherwise never acknowledged. `#[serde(default)]`,
    /// unlike `arrival_order`: an absent value only means "no candidate", which
    /// is how every server before this field behaved.
    #[serde(default)]
    pub redaction_arrival_order: Option<i64>,
    /// Server-aggregated per-emoji reaction tally (M8), keyed by reaction key.
    /// The collapsed timeline strips raw `m.reaction` rows, so reaction badges and
    /// the ids needed to withdraw a reaction come from here rather than from
    /// scanning events. `None` on the live `/v1/ws` stream and for events with no
    /// reactions.
    #[serde(default)]
    pub reactions: Option<HashMap<String, ReactionTally>>,
    /// Sender-device trust snapshot at decrypt time (M7c / ADR 0031): one of
    /// `verified`, `unverified`, `unknown`, `verification_violation`. `None` for
    /// unencrypted events or rows with no recorded verdict.
    #[serde(default)]
    pub sender_trust: Option<String>,
    #[serde(default)]
    pub utd_reason: Option<UtdReason>,
    /// The poll a start or end row belongs to (ADR 0155 section 3). Timeline
    /// reads carry it and live frames never do, so `app::polls` fills it in.
    #[serde(default)]
    pub poll: Option<Box<PollDto>>,
}

/// Poll event types, unstable form first, as `axon-core`'s `poll.rs` has them.
const POLL_START_TYPES: [&str; 2] = ["org.matrix.msc3381.poll.start", "m.poll.start"];
const POLL_RESPONSE_TYPES: [&str; 2] = ["org.matrix.msc3381.poll.response", "m.poll.response"];
const POLL_END_TYPES: [&str; 2] = ["org.matrix.msc3381.poll.end", "m.poll.end"];

#[derive(Debug, Clone, Deserialize)]
pub struct UtdReason {
    kind: UtdReasonKind,
    withheld_code: Option<String>,
    verification_level: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum UtdReasonKind {
    MissingKey,
    Withheld,
    SenderNotTrusted,
    #[serde(other)]
    Other,
}

impl UtdReason {
    fn description(&self) -> String {
        match self.kind {
            UtdReasonKind::MissingKey => "missing key".to_owned(),
            UtdReasonKind::Withheld => self.withheld_code.as_deref().map_or_else(
                || "key withheld".to_owned(),
                |code| format!("key withheld ({})", clean_reason_detail(code)),
            ),
            UtdReasonKind::SenderNotTrusted => self.verification_level.as_deref().map_or_else(
                || "sender not trusted".to_owned(),
                |level| format!("sender not trusted ({})", clean_reason_detail(level)),
            ),
            UtdReasonKind::Other => "other decryption failure".to_owned(),
        }
    }
}

fn clean_reason_detail(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_graphic())
        .take(64)
        .collect()
}

/// One emoji's aggregated tally on an [`EventDto`], mirroring the API's
/// `ReactionDto`. `my_event_ids` are the account user's own reaction events for
/// the key — the ids redacted to withdraw the reaction.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ReactionTally {
    pub count: i64,
    pub me: bool,
    /// The distinct Matrix user ids that reacted with this key.
    ///
    /// Deserialized so a live `m.reaction` frame can tell a sender already in
    /// the tally from a new one and patch it idempotently, rather than waiting
    /// for the next timeline reload to re-derive the aggregate. `count` is this
    /// list's cardinality server-side, but is incremented alongside rather than
    /// recomputed from it: the store caps a pathological event at its oldest
    /// 1000 distinct `(sender, key)` pairs, and a truncated `senders` must not
    /// silently rewrite an authoritative `count`.
    #[serde(default)]
    pub senders: Vec<String>,
    #[serde(default)]
    pub my_event_ids: Vec<String>,
    /// Reaction event ids observed live, per sender.
    ///
    /// The server tally names senders but not their event ids. A later live
    /// redaction of one of several events from the same sender must not drop
    /// that sender while another of their ids is still known. Empty for a
    /// tally that arrived on a timeline read; an id that was never recorded
    /// then still withdraws the sender once.
    #[serde(default)]
    pub sender_event_ids: HashMap<String, Vec<String>>,
}

#[derive(Clone, Copy)]
enum MediaKind {
    Image,
    File,
    Audio,
    Video,
    Sticker,
}

struct ParsedMedia<'a> {
    kind: MediaKind,
    url: Option<&'a str>,
    filename: &'a str,
    caption: Option<&'a str>,
    encrypted: bool,
}

impl EventDto {
    pub(crate) fn key_withheld_for_unverified_device(&self) -> bool {
        !self.redacted
            && self.content.is_none()
            && self.utd_reason.as_ref().is_some_and(|reason| {
                reason.kind == UtdReasonKind::Withheld
                    && reason.withheld_code.as_deref() == Some("m.unverified")
            })
    }

    pub fn is_poll_start(&self) -> bool {
        POLL_START_TYPES.contains(&self.event_type.as_str())
    }

    /// A vote, which never has a row of its own.
    pub fn is_poll_response(&self) -> bool {
        POLL_RESPONSE_TYPES.contains(&self.event_type.as_str())
    }

    pub fn is_poll_end(&self) -> bool {
        POLL_END_TYPES.contains(&self.event_type.as_str())
    }

    /// Any of the three. Their own HTML and media are never shown.
    pub fn is_poll_event(&self) -> bool {
        self.is_poll_start() || self.is_poll_response() || self.is_poll_end()
    }

    /// The start event of the poll this event starts or says it ends.
    pub fn poll_id(&self) -> Option<&str> {
        if self.is_poll_start() {
            return Some(&self.event_id);
        }
        if !self.is_poll_end() {
            return None;
        }
        self.related_event("m.reference")
    }

    /// The poll this event started. Not limited to the poll event types: a
    /// start that was decrypted after it arrived is still an
    /// `m.room.encrypted` row here.
    pub fn started_poll(&self) -> Option<&PollDto> {
        self.poll
            .as_deref()
            .filter(|poll| !self.redacted && poll.event_id == self.event_id)
    }

    /// The poll this event closed, or `None` for an end that closed nothing.
    ///
    /// Anyone in the room can send an end that says anything, so only the
    /// server's answer decides whether the row is shown (ADR 0155 section 3).
    pub fn closed_poll(&self) -> Option<&PollDto> {
        self.poll.as_deref().filter(|poll| {
            !self.redacted
                && self.is_poll_end()
                && poll.end_event_id.as_deref() == Some(self.event_id.as_str())
        })
    }

    /// One line for a poll event, or `None` for any other. An end is worded
    /// from its poll and never from the event itself.
    fn poll_text(&self) -> Option<String> {
        if let Some(poll) = self.started_poll() {
            return Some(format!("Poll: {}", poll.question));
        }
        if self.is_poll_end() {
            return Some(self.closed_poll().map_or_else(
                || "Poll end (not confirmed)".to_owned(),
                |poll| format!("Poll ended: {}", poll.question),
            ));
        }
        (self.is_poll_start() && self.body.as_deref().is_none_or(|b| b.trim().is_empty()))
            .then(|| "Poll".to_owned())
    }

    pub fn display_body(&self) -> String {
        if self.redacted {
            return "[redacted]".to_owned();
        }
        if let Some(text) = self.poll_text() {
            return text;
        }
        if let Some(membership) = self.membership_change() {
            return match membership.as_str() {
                "join" => format!("{} joined the room", self.sender),
                "leave" => format!("{} left the room", self.sender),
                "ban" => format!("{} was banned from the room", self.sender),
                "invite" => format!("{} was invited to the room", self.sender),
                _ => format!("{} membership changed: {membership}", self.sender),
            };
        }
        // Describe media messages by type + filename instead of falling through
        // to the raw event-type label.
        if let Some(label) = self.media_label() {
            return label;
        }
        if let Some(body) = &self.body {
            return body.clone();
        }
        if self.content.is_none() {
            return self.utd_reason.as_ref().map_or_else(
                || "[unable to decrypt]".to_owned(),
                |reason| format!("[unable to decrypt: {}]", reason.description()),
            );
        }
        format!("[{}]", self.event_type)
    }

    /// A human-readable label for media message types (`m.image`, `m.file`,
    /// `m.audio`, `m.video`, `m.sticker`), with the caption on the line after
    /// it. Returns `None` for text messages and non-message events.
    fn media_label(&self) -> Option<String> {
        let label = self.media_kind_label()?;
        let suffix = self
            .media_caption()
            .map(|caption| format!("\n{caption}"))
            .unwrap_or_default();
        Some(format!("{label}{suffix}"))
    }

    /// The `[kind: filename]` label alone, without the caption. Returns `None`
    /// for anything that is not a media message.
    pub fn media_kind_label(&self) -> Option<String> {
        let media = self.parsed_media()?;
        let kind = match media.kind {
            MediaKind::Image => "image",
            MediaKind::File => "file",
            MediaKind::Audio => "audio",
            MediaKind::Video => "video",
            MediaKind::Sticker => "sticker",
        };
        Some(format!("[{kind}: {}]", media.filename))
    }

    /// The user-authored caption of any media message (MSC2530): `body`, but
    /// only when an explicit `filename` is set and differs from it.
    pub fn media_caption(&self) -> Option<&str> {
        self.parsed_media()?.caption
    }

    /// A media message's caption as HTML. The spec uses `format` /
    /// `formatted_body` on media *only* for a caption, so an uncaptioned media
    /// event has none even if the fields are present.
    pub fn media_formatted_caption(&self) -> Option<&str> {
        self.media_caption()?;
        self.formatted_body()
    }

    /// Returns `true` when this image/sticker event uses encrypted media
    /// (`content.file.url`) rather than a plain `content.url`. The Axon media
    /// proxy attempts server-side decryption, but may not have the key for
    /// older messages — in that case it returns raw ciphertext.
    pub fn image_is_encrypted(&self) -> bool {
        self.image_media().is_some_and(|media| media.encrypted)
    }

    /// Extract the `mxc://` URI and account from an image or sticker event.
    /// Returns `(account_id, mxc_url)` when the event carries a downloadable
    /// image, `None` otherwise.
    pub fn image_mxc(&self) -> Option<(Uuid, String)> {
        let media = self.image_media()?;
        Some((self.account_id, media.url?.to_owned()))
    }

    /// Returns the filename for an image/sticker event (the `filename` field if
    /// present, otherwise `body`). Returns `None` for non-image events.
    pub fn image_filename(&self) -> Option<String> {
        Some(self.image_media()?.filename.to_owned())
    }

    /// Returns the user-authored caption for an image/sticker event — present
    /// only when `filename` and `body` are both set and differ. Returns `None`
    /// for non-image events or images without a caption.
    pub fn image_caption(&self) -> Option<String> {
        self.image_media()?.caption.map(str::to_owned)
    }

    fn parsed_media(&self) -> Option<ParsedMedia<'_>> {
        if self.redacted || self.is_poll_event() {
            return None;
        }
        let content = self.content.as_ref()?;
        let kind = match content.get("msgtype").and_then(|value| value.as_str()) {
            Some("m.image") => MediaKind::Image,
            Some("m.file") => MediaKind::File,
            Some("m.audio") => MediaKind::Audio,
            Some("m.video") => MediaKind::Video,
            _ if self.event_type == "m.sticker" => MediaKind::Sticker,
            _ => return None,
        };
        let explicit_filename = content.get("filename").and_then(|value| value.as_str());
        let body = content.get("body").and_then(|value| value.as_str());
        let filename = explicit_filename.or(body).unwrap_or("media");
        let caption = explicit_filename.and_then(|_| body.filter(|body| *body != filename));
        let plain_url = content.get("url").and_then(|value| value.as_str());
        let encrypted_url = content
            .get("file")
            .and_then(|file| file.get("url"))
            .and_then(|value| value.as_str());
        let url = plain_url.or(encrypted_url);
        Some(ParsedMedia {
            kind,
            url,
            filename,
            caption,
            encrypted: plain_url.is_none() && encrypted_url.is_some(),
        })
    }

    fn image_media(&self) -> Option<ParsedMedia<'_>> {
        let media = self.parsed_media()?;
        if !matches!(media.kind, MediaKind::Image | MediaKind::Sticker) {
            return None;
        }
        if !media.url.is_some_and(|url| url.starts_with("mxc://")) {
            return None;
        }
        Some(media)
    }

    pub fn formatted_body(&self) -> Option<&str> {
        if self.redacted || self.is_poll_event() {
            return None;
        }
        let content = self.content.as_ref()?;
        (content.get("format")?.as_str()? == "org.matrix.custom.html")
            .then(|| content.get("formatted_body")?.as_str())
            .flatten()
    }

    /// The event id an `m.room.redaction` targets, from `content.redacts`.
    ///
    /// Room v11 puts the target there. Older rooms often put it only in the
    /// top-level `redacts` field, which the live frame does not carry, so
    /// those frames return `None`.
    pub fn redaction_target(&self) -> Option<&str> {
        if self.event_type != "m.room.redaction" {
            return None;
        }
        self.content.as_ref()?.get("redacts")?.as_str()
    }

    /// Match a timeline read of a redacted event.
    ///
    /// The row stays. Body, decrypted content, and the reaction tally are
    /// cleared, which is what drops formatted text and media derived from
    /// `content`. `relates_to` stays: a read keeps it, so a redacted reply or
    /// thread member is still that relation. This DTO has no edit or
    /// `thread_id` fields for a read to clear.
    ///
    /// The first redaction id is kept. A live redaction's receipt position is
    /// recorded by `App::note_live_redaction_position` (`app/timeline.rs`),
    /// which replaces the id with the latest-arriving one, matching the
    /// server's timeline read (#1273). Change neither to match the other.
    pub(crate) fn mask_as_redacted(&mut self, redaction_event_id: &str) {
        self.redacted = true;
        if self.redaction_event_id.is_none() && !redaction_event_id.is_empty() {
            self.redaction_event_id = Some(redaction_event_id.to_owned());
        }
        self.body = None;
        self.content = None;
        self.reactions = None;
        self.poll = None;
    }

    /// Fold `incoming` into `existing` when both are the same event.
    ///
    /// A local mask wins over a stale unredacted copy. An incoming redacted
    /// copy masks the row we already hold. Callers must not copy `body` or
    /// `content` across after this returns. A poll that came with the incoming
    /// copy replaces the one held, since a live row has none.
    pub(crate) fn merge_copy(existing: &mut Self, incoming: &Self) {
        if incoming.redacted && !existing.redacted {
            let id = incoming.redaction_event_id.as_deref().unwrap_or("");
            existing.mask_as_redacted(id);
        }
        if !existing.redacted && incoming.poll.is_some() {
            existing.poll.clone_from(&incoming.poll);
        }
    }

    pub fn is_message_event(&self) -> bool {
        matches!(
            self.event_type.as_str(),
            "m.room.message" | "m.room.encrypted" | "m.sticker"
        ) || self.is_poll_start()
    }

    /// Whether an edit's text belongs on this event. A poll changes only with
    /// the server's `poll` object, and an edit of an end is ignored, since it
    /// could say anything (ADR 0155 section 3).
    pub fn takes_text_edits(&self) -> bool {
        !self.is_poll_event() && self.poll.is_none()
    }

    /// The event this one replaces (`rel_type: m.replace`), whether or not it
    /// carries text to replace it with. An edited poll does not.
    pub fn replaced_event(&self) -> Option<&str> {
        self.related_event("m.replace")
    }

    fn related_event(&self, rel_type: &str) -> Option<&str> {
        let relates_to = self.relates_to.as_ref()?;
        if relates_to.get("rel_type")?.as_str()? != rel_type {
            return None;
        }
        relates_to.get("event_id")?.as_str()
    }

    /// Whether this event should raise a room or thread unread indicator.
    ///
    /// Mirrors the web client's `isRoomUnreadEvent`: only a real, non-empty
    /// `m.room.message` or a new poll counts. Votes, poll ends, reactions, membership and other state events,
    /// edits, redactions, stickers and undecryptable events never do. This is
    /// deliberately separate from `should_show_event`, which decides what
    /// *renders*.
    pub fn counts_as_unread(&self) -> bool {
        (self.event_type == "m.room.message" || self.is_poll_start())
            && self.state_key.is_none()
            && !self.redacted
            && self
                .relates_to
                .as_ref()
                .and_then(|relates| relates.get("rel_type"))
                .is_none_or(|rel| rel.as_str() != Some("m.replace"))
            && self.body.as_deref().is_some_and(|b| !b.trim().is_empty())
    }

    pub fn is_membership_event(&self) -> bool {
        self.event_type == "m.room.member"
    }

    pub fn membership_change(&self) -> Option<String> {
        (self.event_type == "m.room.member")
            .then(|| {
                self.content
                    .as_ref()
                    .and_then(|content| content.get("membership"))
                    .and_then(|membership| membership.as_str())
                    .map(str::to_owned)
            })
            .flatten()
    }

    pub fn edit_relation(&self) -> Option<(&str, &str, &Value)> {
        let target = self.replaced_event()?;
        let new_content = self.content.as_ref()?.get("m.new_content")?;
        let new_body = new_content.get("body")?.as_str()?;
        Some((target, new_body, new_content))
    }

    /// The `(target event id, key)` an `m.reaction` annotates
    /// (`m.relates_to` with `rel_type: m.annotation`).
    pub fn reaction_relation(&self) -> Option<(&str, &str)> {
        // Matrix permits any event type to carry `m.annotation`, and ADR 0033
        // restricts aggregation to `m.reaction` deliberately: a non-reaction
        // annotation (a `com.example.approval`, say) is tracked separately
        // (#112) and renders as its own row. Matching on `rel_type` alone would
        // fold one into the badge for a key the server's own aggregation never
        // includes, while it still rendered as a row — a double representation
        // that only a reload would clear.
        if self.event_type != "m.reaction" {
            return None;
        }
        let relates_to = self.relates_to.as_ref()?;
        if relates_to.get("rel_type")?.as_str()? != "m.annotation" {
            return None;
        }
        let target = relates_to.get("event_id")?.as_str()?;
        let key = relates_to.get("key")?.as_str()?;
        Some((target, key))
    }

    /// The `event_id` this event is a reply to (`m.relates_to.m.in_reply_to`),
    /// when present and the event is *not* a thread member. A threaded message
    /// may carry a fallback `m.in_reply_to` for older clients (Matrix 1.3); we
    /// surface that through [`thread_relation`](Self::thread_relation) instead so
    /// a threaded reply is not double-processed as a plain reply (ADR 0032 M1).
    pub fn reply_relation(&self) -> Option<&str> {
        let relates_to = self.relates_to.as_ref()?;
        if relates_to.get("rel_type").and_then(Value::as_str) == Some("m.thread") {
            return None;
        }
        relates_to.get("m.in_reply_to")?.get("event_id")?.as_str()
    }

    /// The thread root `event_id` this event belongs to, when it carries
    /// `m.relates_to` with `rel_type: m.thread` (ADR 0032 M2).
    ///
    /// A poll's end refers only to its poll, so the poll says which thread the
    /// closing row belongs in (ADR 0155 section 3).
    pub fn thread_relation(&self) -> Option<&str> {
        if self.is_poll_end() {
            return self.poll.as_ref()?.thread_root.as_deref();
        }
        self.related_event("m.thread")
    }

    /// Whether this event is a reply in the thread `root`. A closing row is in
    /// the thread without being a reply, so it is not counted as one or shown
    /// as the latest.
    pub fn is_thread_reply_to(&self, root: &str) -> bool {
        !self.redacted && !self.is_poll_end() && self.thread_relation() == Some(root)
    }

    pub fn state_key(&self) -> Option<&str> {
        self.state_key.as_deref()
    }

    pub fn membership_display_name(&self) -> Option<&str> {
        (self.event_type == "m.room.member")
            .then(|| {
                self.content
                    .as_ref()
                    .and_then(|content| content.get("displayname"))
                    .and_then(|display_name| display_name.as_str())
            })
            .flatten()
    }
}

#[derive(Debug, Deserialize)]
struct RoomEntryResultDto {
    room_id: String,
}

#[derive(Debug, Deserialize)]
pub struct WsEnvelope<T> {
    #[serde(rename = "type")]
    pub kind: String,
    pub account_id: Uuid,
    pub payload: T,
}

#[derive(Debug, Error)]
pub enum ApiError {
    #[error("{0}")]
    Request(String),
    #[error("invalid API JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid base URL: {0}")]
    Url(String),
    #[error("unsupported base URL scheme: {0}")]
    UnsupportedScheme(String),
    #[error("HTTP {status}: {message}")]
    Status { status: StatusCode, message: String },
}

impl ApiError {
    /// `true` when this is an HTTP 404. Used to detect a verification flow the
    /// server no longer has a record of (ADR 0028 §3).
    pub fn is_not_found(&self) -> bool {
        matches!(self, ApiError::Status { status, .. } if *status == StatusCode::NOT_FOUND)
    }

    /// `true` for an HTTP 409: the server knows the target, but its state does not
    /// allow the call.
    pub fn is_conflict(&self) -> bool {
        matches!(self, ApiError::Status { status, .. } if *status == StatusCode::CONFLICT)
    }

    /// `true` when the server has no such route: its `/v1` catch-all answers
    /// `404`, and a `405` or `501` from a proxy means the same.
    pub fn is_missing_route(&self) -> bool {
        matches!(self, ApiError::Status { status, .. } if matches!(
            *status,
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
        ))
    }

    /// `true` when the server refused the call with this error code.
    pub fn has_code(&self, code: &str) -> bool {
        matches!(self, ApiError::Status { message, .. }
            if message.split_once(':').is_some_and(|(sent, _)| sent == code))
    }

    pub fn is_service_unavailable(&self) -> bool {
        matches!(self, ApiError::Status { status, .. } if *status == StatusCode::SERVICE_UNAVAILABLE)
    }

    /// `true` for an HTTP 504: axon, or a proxy in front of it, stopped waiting
    /// for the homeserver, which may still finish the call (ADR 0121
    /// decision 5).
    pub fn is_gateway_timeout(&self) -> bool {
        matches!(self, ApiError::Status { status, .. } if *status == StatusCode::GATEWAY_TIMEOUT)
    }

    /// `true` when the same request might succeed if sent again: no answer at
    /// all (a timeout or connection failure), a 5xx, or a 429.
    pub fn is_transient(&self) -> bool {
        match self {
            ApiError::Request(_) => true,
            ApiError::Status { status, .. } => {
                status.is_server_error() || *status == StatusCode::TOO_MANY_REQUESTS
            }
            _ => false,
        }
    }
}

impl From<reqwest::Error> for ApiError {
    fn from(err: reqwest::Error) -> Self {
        ApiError::Request(if err.is_timeout() {
            "request timed out".to_owned()
        } else {
            format!("request failed: {err}")
        })
    }
}

fn path_segment(value: &str) -> Escaped<'_> {
    Escaped(value)
}

struct Escaped<'a>(&'a str);

impl fmt::Display for Escaped<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    write!(f, "{}", byte as char)?;
                }
                _ => write!(f, "%{byte:02X}")?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_identity_alert_decodes_replacement_and_clearance_by_account() {
        let account = Uuid::new_v4();
        for changed in [true, false] {
            let frame = serde_json::json!({
                "type": "account.own_identity_changed",
                "account_id": account,
                "payload": {"own_identity_changed": changed, "identity_replaced": changed}
            });
            assert!(matches!(
                decode_ws_frame(&frame.to_string()),
                Some(LiveFrame::OwnIdentityChanged { account_id, changed: alert })
                    if account_id == account && alert == changed
            ));
        }
    }

    #[test]
    fn account_state_frames_decode() {
        let frame = serde_json::json!({
            "type": "account.state_changed",
            "account_id": Uuid::new_v4(),
            "payload": {
                "state": "deactivated",
                "session_rejected_at": "2026-12-26T18:00:00+00:00"
            }
        });
        assert!(matches!(
            decode_ws_frame(&frame.to_string()),
            Some(LiveFrame::AccountStateChanged)
        ));
    }

    #[test]
    fn room_detail_frames_use_the_envelope_account_and_accept_future_sources() {
        let account_id = Uuid::new_v4();
        let frame = serde_json::json!({
            "type": "room_details.changed", "account_id": account_id,
            "payload": {
                "room_id": "!room:example.com", "account_id": Uuid::new_v4(),
                "sources": ["metadata", "member_counts", "homeserver_details", "identity_changes", "space_hierarchy", "discovery", "members", "future_source"]
            }
        });
        let Some(LiveFrame::RoomDetails {
            account_id: decoded_account,
            payload,
        }) = decode_ws_frame(&frame.to_string())
        else {
            panic!("expected detail frame")
        };
        assert_eq!(decoded_account, account_id);
        assert_eq!(payload.room_id, "!room:example.com");
        assert_eq!(
            payload.sources,
            [
                RoomDetailSource::Metadata,
                RoomDetailSource::MemberCounts,
                RoomDetailSource::HomeserverDetails,
                RoomDetailSource::IdentityChanges,
                RoomDetailSource::SpaceHierarchy,
                RoomDetailSource::Discovery,
                RoomDetailSource::Members,
                RoomDetailSource::Unrecognized
            ]
        );
        for payload in [
            serde_json::json!({"sources": ["metadata"]}),
            serde_json::json!({"room_id": "!room:example.com", "sources": [123]}),
        ] {
            let malformed = serde_json::json!({
                "type": "room_details.changed", "account_id": account_id, "payload": payload
            });
            assert!(matches!(
                decode_ws_frame(&malformed.to_string()),
                Some(LiveFrame::ProtocolError(_))
            ));
        }
    }

    #[test]
    fn metadata_absence_and_future_refresh_values_decode_without_losing_other_snapshots() {
        let metadata: RoomMetadataDto = serde_json::from_value(serde_json::json!({
            "encryption": {"status": "unknown", "absence_confirmed_at": 12,
                "absence_check": {"state": "future_state", "failure": "future_failure"}},
            "aliases": {"status": "available", "content": {"alias": "#a:example.com"}}
        }))
        .unwrap();
        assert_eq!(metadata.encryption.absence_confirmed_at, Some(12));
        assert_eq!(
            metadata.encryption.absence_check.unwrap().state,
            DetailRefreshState::Unrecognized
        );
        assert_eq!(
            metadata.aliases.content.unwrap().alias.as_deref(),
            Some("#a:example.com")
        );
    }

    #[tokio::test]
    async fn room_snapshot_is_stamped_before_the_http_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = AxonClient::new(format!("http://{}", listener.local_addr().unwrap()), None);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 4096];
            let mut request = Vec::new();
            loop {
                let read = socket.read(&mut buffer).await.unwrap();
                assert!(read > 0, "request ended before the headers");
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let received = Instant::now();
            tx.send(received).unwrap();
            let body = r#"{"data":[]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len(),
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let snapshot = client.list_rooms(None).await.unwrap();
        assert!(snapshot.started < rx.await.unwrap());
        assert!(snapshot.rooms.is_empty());
        server.await.unwrap();
    }

    #[test]
    fn calculated_title_precedence_and_older_server_compatibility() {
        let mut room: RoomDto = serde_json::from_value(serde_json::json!({
            "account_id": Uuid::nil(), "room_id": "!room:x", "last_activity_ts": 0,
        }))
        .unwrap();
        assert_eq!(room.title(), "!room:x");
        room.display_name = Some("Empty Room".to_owned());
        assert_eq!(room.title(), "Empty Room");
        room.canonical_alias = Some("#alias:x".to_owned());
        assert_eq!(room.title(), "#alias:x");
        room.name = Some("Named".to_owned());
        assert_eq!(room.title(), "Named");
        room.name = Some("  ".to_owned());
        assert_eq!(room.title(), "#alias:x");
        room.canonical_alias = Some("".to_owned());
        assert_eq!(room.title(), "Empty Room");
        room.display_name = Some(" ".to_owned());
        assert_eq!(room.title(), "!room:x");
    }

    #[test]
    fn calculated_title_frame_is_demultiplexed_and_validated() {
        let account_id = Uuid::from_u128(42);
        let mut frame = serde_json::json!({
            "type": "room_display_name.changed", "account_id": account_id,
            "payload": {"room_id": "!room:x", "display_name": "Alice, Bob"},
        });
        match decode_ws_frame(&frame.to_string()) {
            Some(LiveFrame::RoomDisplayName {
                account_id: actual,
                payload,
            }) => {
                assert_eq!(actual, account_id);
                assert_eq!(payload.room_id, "!room:x");
                assert_eq!(payload.display_name, "Alice, Bob");
            }
            other => panic!("unexpected frame: {other:?}"),
        }
        for value in [Value::Null, serde_json::json!(4), serde_json::json!({})] {
            frame["payload"]["display_name"] = value;
            assert!(matches!(
                decode_ws_frame(&frame.to_string()),
                Some(LiveFrame::ProtocolError(_))
            ));
        }
        frame["payload"] = serde_json::json!({"display_name": "Alice"});
        assert!(matches!(
            decode_ws_frame(&frame.to_string()),
            Some(LiveFrame::ProtocolError(_))
        ));
    }

    #[test]
    fn preference_frame_with_nil_account_is_instance_scoped() {
        let frame = serde_json::json!({
            "type": "preferences.changed", "account_id": Uuid::nil(),
            "payload": { "key": "space_order", "device_id": Uuid::new_v4(), "value": { "spaces": [] } }
        });
        assert!(matches!(
            decode_ws_frame(&frame.to_string()),
            Some(LiveFrame::Preferences(_))
        ));
    }

    #[test]
    fn deserializes_room_response() {
        let body = r##"{
            "data": [{
                "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                "account_user_id": "@alice:localhost",
                "room_id": "!room:localhost",
                "name": "Ops",
                "topic": null,
                "avatar_url": "mxc://localhost/avatar",
                "canonical_alias": "#ops:localhost",
                "last_activity_ts": 1234,
                "last_event_id": "$event:localhost"
            }]
        }"##;
        let response: ApiResponse<Vec<RoomDto>> = serde_json::from_str(body).unwrap();
        assert_eq!(response.data[0].title(), "Ops");
        assert_eq!(
            response.data[0].canonical_alias.as_deref(),
            Some("#ops:localhost")
        );
        assert_eq!(
            response.data[0].account_user_id.as_deref(),
            Some("@alice:localhost")
        );
        assert!(response.data[0].tags.is_empty());
        assert!(!response.data[0].is_direct);
        assert_eq!(response.data[0].room_type, None);
    }

    #[test]
    fn deserializes_room_response_without_account_user_id() {
        let body = r##"{
            "data": [{
                "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                "room_id": "!room:localhost",
                "name": "Ops",
                "topic": null,
                "avatar_url": "mxc://localhost/avatar",
                "canonical_alias": "#ops:localhost",
                "last_activity_ts": 1234,
                "last_event_id": "$event:localhost"
            }]
        }"##;
        let response: ApiResponse<Vec<RoomDto>> = serde_json::from_str(body).unwrap();
        assert_eq!(response.data[0].title(), "Ops");
        assert_eq!(response.data[0].account_user_id, None);
        assert!(response.data[0].tags.is_empty());
        assert!(!response.data[0].is_direct);
        assert_eq!(response.data[0].room_type, None);
    }

    #[test]
    fn deserializes_room_tags_is_direct_and_room_type() {
        let body = r##"{
            "data": [{
                "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                "account_user_id": "@alice:localhost",
                "room_id": "!room:localhost",
                "name": "Ops",
                "topic": null,
                "avatar_url": null,
                "canonical_alias": null,
                "room_type": "m.space",
                "last_activity_ts": 1234,
                "last_event_id": "$event:localhost",
                "tags": [
                    { "name": "m.favourite", "order": 0.25 },
                    { "name": "u.work" }
                ],
                "is_direct": true
            }]
        }"##;
        let response: ApiResponse<Vec<RoomDto>> = serde_json::from_str(body).unwrap();
        let room = &response.data[0];
        assert_eq!(room.room_type.as_deref(), Some("m.space"));
        assert!(room.is_direct);
        assert!(room.is_favourite());
        assert_eq!(room.favourite_order(), Some(0.25));
        assert_eq!(room.tags[1].name, "u.work");
        assert_eq!(room.tags[1].order, None);
    }

    #[test]
    fn deserializes_timeline_response() {
        let body = r#"{
            "data": {
                "events": [{
                    "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                    "event_id": "$event:localhost",
                    "room_id": "!room:localhost",
                    "sender": "@alice:localhost",
                    "state_key": null,
                    "origin_ts": 1234,
                    "arrival_order": 1234,
                    "type": "m.room.message",
                    "content": { "msgtype": "m.text", "body": "hello" },
                    "body": "hello",
                    "relates_to": null,
                    "redacted": false,
                    "redaction_event_id": null
                }],
                "next_cursor": "MTAuMQ"
            }
        }"#;
        let response: ApiResponse<TimelinePage> = serde_json::from_str(body).unwrap();
        assert_eq!(response.data.events[0].display_body(), "hello");
        assert_eq!(response.data.events[0].arrival_order, 1234);
        assert_eq!(response.data.next_cursor.as_deref(), Some("MTAuMQ"));
    }

    /// `arrival_order` deliberately carries no `#[serde(default)]`, unlike the
    /// optional fields around it. A defaulted `0` is not inert: it would win the
    /// first receipt-target comparison of a session and refuse every later one,
    /// freezing the receipt on the first event forever and silently (ADR 0089).
    /// Failing loudly against an axon too old to send the field is the correct
    /// outcome — that server cannot support this client.
    #[test]
    fn event_without_arrival_order_is_rejected() {
        let body = r#"{
            "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "event_id": "$event:localhost",
            "room_id": "!room:localhost",
            "sender": "@alice:localhost",
            "state_key": null,
            "origin_ts": 1234,
            "type": "m.room.message",
            "content": { "msgtype": "m.text", "body": "hello" },
            "body": "hello",
            "relates_to": null,
            "redacted": false,
            "redaction_event_id": null
        }"#;
        let err = serde_json::from_str::<EventDto>(body).unwrap_err();
        assert!(
            err.to_string().contains("arrival_order"),
            "expected a missing-field error naming arrival_order, got: {err}"
        );
    }

    #[test]
    fn formatted_body_requires_matrix_html_format() {
        let body = r#"{
            "data": {
                "events": [{
                    "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                    "event_id": "$event:localhost",
                    "room_id": "!room:localhost",
                    "sender": "@alice:localhost",
                    "origin_ts": 1234,
                    "arrival_order": 1234,
                    "type": "m.room.message",
                    "content": {
                        "msgtype": "m.text",
                        "body": "hello",
                        "format": "org.matrix.custom.html",
                        "formatted_body": "<strong>hello</strong>"
                    },
                    "body": "hello",
                    "relates_to": null,
                    "redacted": false,
                    "redaction_event_id": null
                }],
                "next_cursor": null
            }
        }"#;
        let response: ApiResponse<TimelinePage> = serde_json::from_str(body).unwrap();
        assert_eq!(
            response.data.events[0].formatted_body(),
            Some("<strong>hello</strong>")
        );
    }

    #[test]
    fn edit_relation_preserves_formatted_new_content() {
        let event: EventDto = serde_json::from_value(serde_json::json!({
            "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "event_id": "$edit:localhost",
            "room_id": "!room:localhost",
            "sender": "@alice:localhost",
            "origin_ts": 1234,
            "arrival_order": 1234,
            "type": "m.room.message",
            "content": {
                "msgtype": "m.text",
                "body": "* hello",
                "m.new_content": {
                    "msgtype": "m.text",
                    "body": "hello",
                    "format": "org.matrix.custom.html",
                    "formatted_body": "<strong>hello</strong>"
                }
            },
            "body": "* hello",
            "relates_to": {
                "rel_type": "m.replace",
                "event_id": "$original:localhost"
            },
            "redacted": false,
            "redaction_event_id": null
        }))
        .expect("valid event");

        let (target, body, new_content) = event.edit_relation().expect("edit relation");
        assert_eq!(target, "$original:localhost");
        assert_eq!(body, "hello");
        assert_eq!(
            new_content.get("formatted_body").and_then(Value::as_str),
            Some("<strong>hello</strong>")
        );
    }

    fn event_with_relation(relates_to: Value) -> EventDto {
        serde_json::from_value(serde_json::json!({
            "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "event_id": "$reply:localhost",
            "room_id": "!room:localhost",
            "sender": "@alice:localhost",
            "origin_ts": 1234,
            "arrival_order": 1234,
            "type": "m.room.message",
            "content": { "msgtype": "m.text", "body": "hi" },
            "body": "hi",
            "relates_to": relates_to,
            "redacted": false,
            "redaction_event_id": null
        }))
        .expect("valid event")
    }

    #[test]
    fn reply_relation_reads_in_reply_to_target() {
        let event = event_with_relation(serde_json::json!({
            "m.in_reply_to": { "event_id": "$original:localhost" }
        }));
        assert_eq!(event.reply_relation(), Some("$original:localhost"));
        assert_eq!(event.thread_relation(), None);
    }

    #[test]
    fn thread_member_is_not_reported_as_a_plain_reply() {
        // A threaded message may carry a fallback m.in_reply_to for older
        // clients; it must surface as a thread relation, not a reply (ADR 0032).
        let event = event_with_relation(serde_json::json!({
            "rel_type": "m.thread",
            "event_id": "$root:localhost",
            "m.in_reply_to": { "event_id": "$latest:localhost" }
        }));
        assert_eq!(event.reply_relation(), None);
        assert_eq!(event.thread_relation(), Some("$root:localhost"));
    }

    #[test]
    fn plain_message_has_no_reply_or_thread_relation() {
        let event = event_with_relation(Value::Null);
        assert_eq!(event.reply_relation(), None);
        assert_eq!(event.thread_relation(), None);
    }

    #[test]
    fn image_accessors_share_encrypted_media_metadata() {
        let event: EventDto = serde_json::from_value(serde_json::json!({
            "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "event_id": "$event:localhost",
            "room_id": "!room:localhost",
            "sender": "@alice:localhost",
            "origin_ts": 1234,
            "arrival_order": 1234,
            "type": "m.room.message",
            "content": {
                "msgtype": "m.image",
                "body": "A caption",
                "filename": "photo.jpg",
                "file": { "url": "mxc://localhost/photo" }
            },
            "body": "A caption",
            "relates_to": null,
            "redacted": false,
            "redaction_event_id": null
        }))
        .unwrap();

        assert_eq!(
            event.image_mxc(),
            Some((
                Uuid::parse_str("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa").unwrap(),
                "mxc://localhost/photo".to_owned()
            ))
        );
        assert!(event.image_is_encrypted());
        assert_eq!(event.image_filename().as_deref(), Some("photo.jpg"));
        assert_eq!(event.image_caption().as_deref(), Some("A caption"));
        assert_eq!(event.display_body(), "[image: photo.jpg]\nA caption");
    }

    #[test]
    fn deserializes_websocket_frame() {
        let body = r#"{
            "type": "timeline.event",
            "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "payload": {
                "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                "event_id": "$event:localhost",
                "room_id": "!room:localhost",
                "sender": "@alice:localhost",
                "state_key": "@alice:localhost",
                "origin_ts": 1234,
                "arrival_order": 1234,
                "type": "m.room.message",
                "content": { "msgtype": "m.text", "body": "hello" },
                "body": "hello",
                "relates_to": null,
                "redacted": false,
                "redaction_event_id": null
            }
        }"#;
        let frame: WsEnvelope<EventDto> = serde_json::from_str(body).unwrap();
        assert_eq!(frame.kind, "timeline.event");
        assert_eq!(frame.payload.room_id, "!room:localhost");
        assert_eq!(frame.payload.state_key(), Some("@alice:localhost"));
    }

    #[test]
    fn demux_routes_timeline_frame() {
        let body = r#"{
            "type": "timeline.event",
            "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "payload": {
                "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                "event_id": "$e:localhost", "room_id": "!r:localhost",
                "sender": "@a:localhost", "origin_ts": 1, "arrival_order": 1,
                "type": "m.room.message",
                "content": null, "body": "hi", "relates_to": null,
                "redacted": false, "redaction_event_id": null
            }
        }"#;
        assert!(matches!(
            decode_ws_frame(body),
            Some(LiveFrame::Timeline(_))
        ));
    }

    #[test]
    fn demux_timeline_account_mismatch_is_protocol_error() {
        let body = r#"{
            "type": "timeline.event",
            "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "payload": {
                "account_id": "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
                "event_id": "$e:localhost", "room_id": "!r:localhost",
                "sender": "@a:localhost", "origin_ts": 1, "arrival_order": 1,
                "type": "m.room.message",
                "content": null, "body": "hi", "relates_to": null,
                "redacted": false, "redaction_event_id": null
            }
        }"#;
        assert!(matches!(
            decode_ws_frame(body),
            Some(LiveFrame::ProtocolError(_))
        ));
    }

    #[test]
    fn demux_routes_verification_sas_frame() {
        let body = r#"{
            "type": "verification.sas",
            "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "payload": {
                "flow_id": "txn1", "device_id": "DEV",
                "emoji": [{"symbol": "🐶", "description": "Dog"}],
                "decimals": [1, 2, 3]
            }
        }"#;
        match decode_ws_frame(body) {
            Some(LiveFrame::Verification(frame)) => {
                assert_eq!(frame.kind, VerificationFrameKind::Sas);
                assert_eq!(frame.payload.flow_id, "txn1");
                assert_eq!(frame.payload.decimals, Some([1, 2, 3]));
                assert_eq!(frame.payload.emoji.unwrap()[0].symbol, "🐶");
            }
            other => panic!("expected verification frame, got {other:?}"),
        }
    }

    #[test]
    fn demux_routes_verification_cancelled_frame() {
        let body = r#"{
            "type": "verification.cancelled",
            "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "payload": { "flow_id": "txn1", "device_id": "DEV", "reason": "user" }
        }"#;
        match decode_ws_frame(body) {
            Some(LiveFrame::Verification(frame)) => {
                assert_eq!(frame.kind, VerificationFrameKind::Cancelled);
                assert_eq!(frame.payload.reason.as_deref(), Some("user"));
            }
            other => panic!("expected cancelled frame, got {other:?}"),
        }
    }

    #[test]
    fn demux_routes_sender_trust_violation_frame() {
        let body = r#"{
            "type": "sender_trust.violation",
            "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "payload": { "user_id": "@mallory:localhost", "verification_violation": true }
        }"#;
        match decode_ws_frame(body) {
            Some(LiveFrame::SenderTrustViolation { payload, .. }) => {
                assert_eq!(payload.user_id, "@mallory:localhost");
                assert!(payload.verification_violation);
            }
            other => panic!("expected trust violation frame, got {other:?}"),
        }
    }

    #[test]
    fn demux_routes_ephemeral_passthrough_frame() {
        let body = r#"{
            "type": "ephemeral.passthrough",
            "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "payload": {
                "room_id": "!r:localhost",
                "event_type": "m.typing",
                "content": { "user_ids": ["@bob:localhost"] }
            }
        }"#;
        match decode_ws_frame(body) {
            Some(LiveFrame::Ephemeral { payload, .. }) => {
                assert_eq!(payload.room_id.as_deref(), Some("!r:localhost"));
                assert_eq!(payload.event_type, "m.typing");
                assert_eq!(
                    payload.content,
                    serde_json::json!({ "user_ids": ["@bob:localhost"] })
                );
            }
            other => panic!("expected ephemeral frame, got {other:?}"),
        }
    }

    #[test]
    fn demux_routes_unread_counts_changed_frame() {
        let body = r#"{
            "type": "unread_counts.changed",
            "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "payload": {
                "room_id": "!r:x",
                "notification_count": 5,
                "highlight_count": 1
            }
        }"#;
        match decode_ws_frame(body) {
            Some(LiveFrame::UnreadCounts { payload, .. }) => {
                assert_eq!(payload.room_id, "!r:x");
                assert_eq!(payload.notification_count, 5);
                assert_eq!(payload.highlight_count, 1);
            }
            other => panic!("expected an unread-counts frame, got {other:?}"),
        }
    }

    #[test]
    fn demux_routes_account_data_changed_frame() {
        let body = r#"{
            "type": "account_data.changed",
            "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "payload": {
                "room_id": "!r:localhost",
                "event_type": "m.tag",
                "content": { "tags": { "m.favourite": { "order": 0.25 } } }
            }
        }"#;
        match decode_ws_frame(body) {
            Some(LiveFrame::AccountData { payload, .. }) => {
                assert_eq!(payload.room_id.as_deref(), Some("!r:localhost"));
                assert_eq!(payload.event_type, "m.tag");
                assert_eq!(
                    parse_room_tags(&payload.content)
                        .iter()
                        .map(|tag| tag.name.as_str())
                        .collect::<Vec<_>>(),
                    vec!["m.favourite"]
                );
            }
            other => panic!("expected account_data frame, got {other:?}"),
        }
    }

    #[test]
    fn demux_ignores_unknown_frame_kind() {
        let body = r#"{
            "type": "future.frame",
            "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "payload": {}
        }"#;
        assert!(decode_ws_frame(body).is_none());
    }

    #[test]
    fn deserializes_flow_dto_with_snake_case_stage() {
        let body = r#"{
            "data": {
                "flow_id": "txn1", "device_id": "DEV",
                "stage": "keys_exchanged",
                "emoji": [{"symbol": "🐱", "description": "Cat"}],
                "decimals": [4, 5, 6], "cancel_reason": null
            }
        }"#;
        let response: ApiResponse<FlowDto> = serde_json::from_str(body).unwrap();
        assert_eq!(response.data.stage, FlowStage::KeysExchanged);
        assert_eq!(response.data.decimals, Some([4, 5, 6]));
    }

    #[test]
    fn not_found_is_detected() {
        let err = ApiError::Status {
            status: StatusCode::NOT_FOUND,
            message: "gone".to_owned(),
        };
        assert!(err.is_not_found());
        let other = ApiError::Status {
            status: StatusCode::CONFLICT,
            message: "x".to_owned(),
        };
        assert!(!other.is_not_found());
    }

    #[test]
    fn transient_errors_are_detected() {
        let status = |status| ApiError::Status {
            status,
            message: "x".to_owned(),
        };
        assert!(ApiError::Request("request timed out".to_owned()).is_transient());
        assert!(status(StatusCode::BAD_GATEWAY).is_transient());
        assert!(status(StatusCode::TOO_MANY_REQUESTS).is_transient());
        assert!(!status(StatusCode::NOT_FOUND).is_transient());
        assert!(!status(StatusCode::FORBIDDEN).is_transient());
        assert!(!ApiError::Url("x".to_owned()).is_transient());
    }

    #[test]
    fn only_a_504_is_a_gateway_timeout() {
        let status = |status| ApiError::Status {
            status,
            message: "x".to_owned(),
        };
        assert!(status(StatusCode::GATEWAY_TIMEOUT).is_gateway_timeout());
        assert!(!status(StatusCode::BAD_GATEWAY).is_gateway_timeout());
        // The client's own timeout is no answer at all, not axon's 504.
        assert!(!ApiError::Request("request timed out".to_owned()).is_gateway_timeout());
    }

    #[test]
    fn live_reconnect_backoff_doubles_until_cap() {
        assert_eq!(
            next_live_reconnect_backoff(Duration::from_secs(1)),
            Duration::from_secs(2)
        );
        assert_eq!(
            next_live_reconnect_backoff(Duration::from_secs(16)),
            Duration::from_secs(30)
        );
        assert_eq!(
            next_live_reconnect_backoff(Duration::from_secs(30)),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn timeout_buckets_are_correct() {
        let client = AxonClient::new("http://127.0.0.1:8080".to_owned(), None);
        let read = read_request(client.http.get("http://127.0.0.1:8080/v1/accounts"))
            .build()
            .unwrap();
        let mutation = message_mutation(
            client
                .http
                .post("http://127.0.0.1:8080/v1/accounts/id/rooms/room/send"),
        )
        .build()
        .unwrap();
        let lc = lifecycle(client.http.post("http://127.0.0.1:8080/v1/accounts/login"))
            .build()
            .unwrap();
        let media = media_request(
            client
                .http
                .get("http://127.0.0.1:8080/v1/media/id/server/media"),
        )
        .build()
        .unwrap();

        assert_eq!(read.timeout(), Some(&HTTP_REQUEST_TIMEOUT));
        assert_eq!(mutation.timeout(), Some(&MESSAGE_MUTATION_TIMEOUT));
        assert_eq!(
            lc.timeout(),
            Some(&LIFECYCLE_TIMEOUT),
            "lifecycle ops need a generous timeout to survive megolm key import"
        );
        assert_eq!(
            media.timeout(),
            Some(&MEDIA_TIMEOUT),
            "stalled media responses must release the bounded worker pool"
        );
    }

    #[test]
    fn send_media_waits_past_the_servers_ceiling_and_carries_its_txn_id() {
        // 60 s upload + 10 s thumbnail + 30 s event + 5 s client thumbnail
        // + 5 s past the server (ADR 0142 section 8, #1212).
        assert_eq!(SEND_MEDIA_TIMEOUT, Duration::from_secs(110));
        let client = AxonClient::new("http://127.0.0.1:8080".to_owned(), None);
        let body = |txn_id| {
            let request = client
                .send_media_request(
                    Uuid::nil(),
                    "!r:x",
                    Uuid::nil(),
                    None,
                    SendRelation::default(),
                    txn_id,
                )
                .build()
                .unwrap();
            assert_eq!(request.timeout(), Some(&SEND_MEDIA_TIMEOUT));
            serde_json::from_slice::<Value>(request.body().unwrap().as_bytes().unwrap()).unwrap()
        };
        assert_eq!(body(Some("abc"))["txn_id"], "abc");
        assert!(body(None).get("txn_id").is_none());
    }

    #[test]
    fn escapes_path_segments() {
        assert_eq!(
            path_segment("$event:local/host").to_string(),
            "%24event%3Alocal%2Fhost"
        );
    }

    #[tokio::test]
    async fn rejects_empty_mxc_server_or_media_id() {
        let client = AxonClient::new("http://127.0.0.1:8080".to_owned(), None);

        assert!(matches!(
            client.get_media(Uuid::nil(), "mxc:///media").await,
            Err(ApiError::Url(_))
        ));
        assert!(matches!(
            client.get_media(Uuid::nil(), "mxc://server/").await,
            Err(ApiError::Url(_))
        ));
    }

    #[test]
    fn deserializes_account_response() {
        let body = r#"{
            "data": {
                "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                "user_id": "@alice:example.com",
                "homeserver_url": "https://example.com",
                "device_id": "DEVICE",
                "state": "active",
                "verified": null,
                "created_at": "2026-06-10T00:00:00Z",
                "updated_at": "2026-06-10T00:00:00Z"
            }
        }"#;
        let response: ApiResponse<AccountDto> = serde_json::from_str(body).unwrap();
        assert_eq!(response.data.user_id, "@alice:example.com");
        assert_eq!(response.data.state, AccountState::Active);
        assert_eq!(response.data.device_id.as_deref(), Some("DEVICE"));
        assert_eq!(response.data.backup, BackupSnapshot::default());
    }

    #[test]
    fn deserializes_device_list_response() {
        let body = r#"{
            "data": {
                "user_id": "@alice:example.com",
                "devices": [
                    {
                        "device_id": "AXONDEV",
                        "display_name": "axon",
                        "is_verified": true,
                        "is_cross_signed_by_owner": true,
                        "local_trust_state": "verified",
                        "algorithms": []
                    }
                ]
            }
        }"#;
        let response: ApiResponse<DeviceListDto> = serde_json::from_str(body).unwrap();
        assert_eq!(response.data.user_id, "@alice:example.com");
        assert_eq!(response.data.devices[0].device_id, "AXONDEV");
        assert_eq!(
            response.data.devices[0].display_name.as_deref(),
            Some("axon")
        );
        assert!(response.data.devices[0].is_verified);
    }

    #[test]
    fn device_list_entry_defaults_is_verified_when_absent() {
        let body = r#"{
            "data": {
                "user_id": "@alice:example.com",
                "devices": [{ "device_id": "OLD" }]
            }
        }"#;
        let response: ApiResponse<DeviceListDto> = serde_json::from_str(body).unwrap();
        assert!(!response.data.devices[0].is_verified);
        assert_eq!(response.data.devices[0].display_name, None);
    }

    #[test]
    fn deserializes_enable_backup_response_flatten() {
        let body = r#"{
            "data": {
                "account_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                "user_id": "@alice:example.com",
                "homeserver_url": "https://example.com",
                "device_id": "DEVICE",
                "state": "active",
                "verified": true,
                "backup": {
                    "exists_on_server": true,
                    "this_device_uploading": true,
                    "backup_state": "enabled",
                    "recovery_state": "enabled"
                },
                "backup_action": "enabled",
                "created_at": "2026-06-10T00:00:00Z",
                "updated_at": "2026-06-10T00:00:00Z"
            }
        }"#;
        let response: ApiResponse<EnableBackupResponse> = serde_json::from_str(body).unwrap();
        assert_eq!(response.data.account.user_id, "@alice:example.com");
        assert_eq!(response.data.backup_action, BackupAction::Enabled);
        assert_eq!(response.data.account.backup.exists_on_server, Some(true));
        assert!(response.data.account.backup.this_device_uploading);
        assert_eq!(
            response.data.account.backup.backup_state,
            BackupState::Enabled
        );
        assert_eq!(
            response.data.account.backup.recovery_state,
            RecoveryState::Enabled
        );
    }

    #[test]
    fn recover_response_preserves_results_independently_of_verification() {
        let response: ApiResponse<RecoverResponse> = serde_json::from_value(serde_json::json!({
            "data": {
                "account_id": Uuid::nil(), "user_id": "@alice:example.com",
                "state": "active", "verified": true,
                "backup": {"exists_on_server": false},
                "backup_action": "failed",
                "redecrypt": {
                    "selected": 11, "attempted": 7, "decrypted": 3,
                    "still_pending": 8, "timed_out": true
                }
            }
        }))
        .unwrap();
        assert_eq!(response.data.account.verified, Some(true));
        assert_eq!(response.data.account.backup.exists_on_server, Some(false));
        assert_eq!(response.data.backup_action, Some(BackupAction::Failed));
        assert_eq!(
            response.data.redecrypt,
            Some(RedecryptSummary {
                selected: 11,
                attempted: 7,
                decrypted: 3,
                still_pending: 8,
                timed_out: true,
            })
        );
    }

    #[test]
    fn recover_response_from_an_older_server_does_not_invent_results() {
        let response: ApiResponse<RecoverResponse> = serde_json::from_value(serde_json::json!({
            "data": {
                "account_id": Uuid::nil(), "user_id": "@alice:example.com",
                "state": "active", "verified": true
            }
        }))
        .unwrap();
        assert_eq!(response.data.account.verified, Some(true));
        assert_eq!(response.data.account.backup, BackupSnapshot::default());
        assert_eq!(response.data.backup_action, None);
        assert_eq!(response.data.redecrypt, None);
    }

    #[test]
    fn malformed_optional_recovery_results_do_not_turn_import_success_into_failure() {
        for result in [
            serde_json::json!({"selected": 10}),
            serde_json::json!({"selected": "bad", "attempted": 2, "decrypted": 0,
                "still_pending": 10, "timed_out": true}),
            serde_json::json!({"selected": 10, "attempted": 2, "decrypted": 0,
                "still_pending": 10, "timed_out": "bad"}),
            serde_json::json!("bad"),
            serde_json::Value::Null,
        ] {
            let response: ApiResponse<RecoverResponse> =
                serde_json::from_value(serde_json::json!({
                    "data": {
                        "account_id": Uuid::nil(), "user_id": "@alice:example.com",
                        "state": "active", "verified": true,
                        "backup_action": "export_pending", "redecrypt": result
                    }
                }))
                .unwrap();
            assert_eq!(response.data.account.verified, Some(true));
            assert_eq!(
                response.data.backup_action,
                Some(BackupAction::ExportPending)
            );
            assert_eq!(response.data.redecrypt, None);
        }
    }

    #[test]
    fn unrecognized_backup_action_keeps_the_import_and_decryption_results() {
        let response: RecoverResponse = serde_json::from_value(serde_json::json!({
            "account_id": Uuid::nil(), "user_id": "@alice:example.com", "state": "active",
            "backup_action": "future_action",
            "redecrypt": {"selected": 10, "attempted": 2, "decrypted": 0,
                "still_pending": 10, "timed_out": true}
        }))
        .unwrap();
        assert_eq!(response.backup_action, None);
        assert_eq!(response.redecrypt.unwrap().selected, 10);
        // Only the optional observations may degrade; malformed account data
        // still fails validation rather than inventing a successful identity.
        assert!(
            serde_json::from_value::<RecoverResponse>(serde_json::json!({
                "account_id": "invalid", "user_id": "@alice:example.com", "state": "active"
            }))
            .is_err()
        );
    }

    #[tokio::test]
    async fn recover_waits_beyond_the_read_and_message_timeouts() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = AxonClient::new(format!("http://{}", listener.local_addr().unwrap()), None);
        let (received_tx, received_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut buffer).await.unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            assert!(request
                .starts_with(b"POST /v1/accounts/00000000-0000-0000-0000-000000000000/recover "));
            received_tx.send(()).unwrap();
            release_rx.await.unwrap();
            let body = r#"{"data":{"account_id":"00000000-0000-0000-0000-000000000000","user_id":"@alice:example.com","state":"active"}}"#;
            let reply = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
            socket.write_all(reply.as_bytes()).await.unwrap();
        });
        let request =
            tokio::spawn(async move { client.recover(Uuid::nil(), "test-only-key").await });
        received_rx.await.unwrap();
        // Pause only after real socket I/O, then resume before waiting on it
        // again. No wall-clock sleep or paused-clock auto-advance races.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::task::yield_now().await;
        let still_waiting = !request.is_finished();
        tokio::time::resume();
        assert!(
            still_waiting,
            "recover must use the 300-second lifecycle timeout"
        );
        release_tx.send(()).unwrap();
        let response = request.await.unwrap().unwrap();
        assert_eq!(response.account.user_id, "@alice:example.com");
        server.await.unwrap();
    }

    #[test]
    fn deserializes_staged_upload_response_ignoring_extra_fields() {
        // The real server response also carries kind/filename/content_type/
        // size_bytes/expires_at; StagedUploadDto only models upload_id, so
        // this proves the unmodeled fields are tolerated, not rejected.
        let body = r#"{
            "data": {
                "upload_id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                "kind": "image",
                "filename": "photo.png",
                "content_type": "image/png",
                "size_bytes": 1234,
                "expires_at": "2026-07-11T01:00:00Z"
            }
        }"#;
        let response: ApiResponse<StagedUploadDto> = serde_json::from_str(body).unwrap();
        assert_eq!(
            response.data.upload_id,
            Uuid::parse_str("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa").unwrap()
        );
    }

    fn sample_invite(account_id: Uuid) -> serde_json::Value {
        serde_json::json!({
            "account_id": account_id,
            "account_user_id": "@alice:example.com",
            "room_id": "!room:example.com",
            "inviter_user_id": "@bob:example.com",
            "is_direct": false,
            "encrypted": true,
            "invited_at": "2026-01-02T03:04:05Z",
            "name": "Ops",
        })
    }

    #[test]
    fn invite_title_uses_name_then_alias_then_room_id() {
        let mut invite: InviteDto = serde_json::from_value(sample_invite(Uuid::nil())).unwrap();
        assert_eq!(invite.title(), "Ops");
        invite.name = Some("  ".to_owned());
        invite.canonical_alias = Some("#ops:example.com".to_owned());
        assert_eq!(invite.title(), "#ops:example.com");
        invite.canonical_alias = Some("".to_owned());
        assert_eq!(invite.title(), "!room:example.com");
    }

    #[test]
    fn invite_added_uses_the_envelope_account_and_rejects_a_mismatch() {
        let account_id = Uuid::from_u128(7);
        let body = serde_json::json!({
            "type": "invite.added",
            "account_id": account_id,
            "payload": sample_invite(account_id),
        });
        match decode_ws_frame(&body.to_string()) {
            Some(LiveFrame::InviteAdded(invite)) => {
                assert_eq!(invite.account_id, account_id);
                assert_eq!(invite.room_id, "!room:example.com");
                assert_eq!(invite.title(), "Ops");
            }
            other => panic!("expected invite.added, got {other:?}"),
        }

        let mut mismatched = body;
        mismatched["payload"]["account_id"] = serde_json::json!(Uuid::from_u128(8));
        match decode_ws_frame(&mismatched.to_string()) {
            Some(LiveFrame::ProtocolError(message)) => {
                assert_eq!(message, "live frame account_id did not match payload");
            }
            other => panic!("expected a protocol error, got {other:?}"),
        }
    }

    #[test]
    fn invite_removed_takes_the_account_from_the_envelope() {
        let account_id = Uuid::from_u128(9);
        let body = serde_json::json!({
            "type": "invite.removed",
            "account_id": account_id,
            "payload": {
                "room_id": "!room:example.com",
                "account_id": Uuid::from_u128(3),
            },
        });
        match decode_ws_frame(&body.to_string()) {
            Some(LiveFrame::InviteRemoved {
                account_id: actual,
                room_id,
            }) => {
                assert_eq!(actual, account_id);
                assert_eq!(room_id, "!room:example.com");
            }
            other => panic!("expected invite.removed, got {other:?}"),
        }
    }

    #[test]
    fn malformed_invite_frame_is_a_protocol_error_and_unknown_stays_none() {
        let added = serde_json::json!({
            "type": "invite.added",
            "account_id": Uuid::nil(),
            "payload": {},
        });
        assert!(matches!(
            decode_ws_frame(&added.to_string()),
            Some(LiveFrame::ProtocolError(_))
        ));
        let removed = serde_json::json!({
            "type": "invite.removed",
            "account_id": Uuid::nil(),
            "payload": {},
        });
        assert!(matches!(
            decode_ws_frame(&removed.to_string()),
            Some(LiveFrame::ProtocolError(_))
        ));
        assert!(decode_ws_frame(
            r#"{"type":"future.invite","account_id":"00000000-0000-0000-0000-000000000000","payload":{}}"#
        )
        .is_none());
    }

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut request = Vec::new();
        let mut buffer = [0_u8; 2048];
        loop {
            let read = socket.read(&mut buffer).await.unwrap();
            assert!(read > 0, "request ended before the headers");
            request.extend_from_slice(&buffer[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&request).into_owned()
    }

    fn http_response(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn list_invites_omits_account_id_and_treats_404_as_an_empty_inbox() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = AxonClient::new(format!("http://{}", listener.local_addr().unwrap()), None);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            tx.send(request).unwrap();
            let response = http_response("404 Not Found", "");
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let snapshot = client.list_invites().await.unwrap();
        assert!(snapshot.not_found);
        assert!(snapshot.invites.is_empty());
        let request = rx.await.unwrap();
        assert!(request.starts_with("GET /v1/invites HTTP/1.1"), "{request}");
        assert!(!request.contains("account_id"), "{request}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn list_invites_returns_rows_and_surfaces_a_server_error() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            let body = r#"{"data":[]}"#;
            socket
                .write_all(http_response("200 OK", body).as_bytes())
                .await
                .unwrap();
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            socket
                .write_all(http_response("500 Internal Server Error", "").as_bytes())
                .await
                .unwrap();
        });
        let client = AxonClient::new(format!("http://{address}"), None);
        let snapshot = client.list_invites().await.unwrap();
        assert!(!snapshot.not_found);
        assert!(snapshot.invites.is_empty());
        let err = client.list_invites().await.unwrap_err();
        assert!(matches!(
            err,
            ApiError::Status {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                ..
            }
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn list_invites_rejects_a_body_over_one_mebibyte() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = AxonClient::new(format!("http://{}", listener.local_addr().unwrap()), None);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            let len = 1024 * 1024 + 1;
            let header =
                format!("HTTP/1.1 200 OK\r\ncontent-length: {len}\r\nconnection: close\r\n\r\n");
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(&vec![b'x'; len]).await;
        });
        let err = client.list_invites().await.unwrap_err();
        assert!(
            err.to_string().contains("API response exceeds size limit"),
            "{err}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn leave_room_empty_body_504_is_a_gateway_timeout() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = AxonClient::new(format!("http://{}", listener.local_addr().unwrap()), None);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            let response =
                "HTTP/1.1 504 Gateway Timeout\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let err = client
            .leave_room(Uuid::nil(), "!room:example.com")
            .await
            .unwrap_err();
        assert!(err.is_gateway_timeout(), "{err}");
        server.await.unwrap();
    }
}
