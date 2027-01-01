//! axum HTTP and WebSocket handlers; OpenAPI spec via utoipa.
//!
//! `axon-api` owns the axum [`Router`] and all HTTP/WebSocket handlers. It
//! consumes a [`Store`](axon_store::Store) handle via [`AppState`] router state
//! rather than opening its own database connections.
//!
//! Versioned application routes live under `/v1/`. Account-scoped resources nest
//! under `/v1/accounts/{account_id}/…`; `/v1/rooms` is the cross-account
//! aggregate list. Live events stream over the `/v1/ws` WebSocket. `/healthz` is
//! an unversioned operational liveness probe. The response envelope (`{data}` /
//! `{error}`) lives in [`response`]; the OpenAPI document is [`ApiDoc`].

mod account_slots;
pub use account_slots::AccountSlots;
mod auth;
mod backfill;
mod backup_state;
mod build_info;
mod cursor;
mod devices;
mod dto;
mod extract;
mod homeserver_status;
mod lifecycle;
mod linked_events;
mod matrix_oauth_acquire;
mod matrix_oauth_browser;
mod matrix_oauth_grant;
mod media;
mod media_sends;
mod member_profiles;
mod oauth;
mod openapi;
mod preview_generation;
mod response;
mod room_details;
mod room_identity;
mod room_metadata;
mod routes;
mod search;
mod sender;
mod space_discovery;
mod state;
mod stream_tickets;
mod sync_state;
mod sync_status;
mod trust;
mod upload_limit;
mod uploads;
mod verification;
mod web;
mod ws;

pub use auth::{AuthedToken, StoreTokenVerifier, TokenVerifier, RECENT_SIGN_IN_WINDOW};
pub use axon_core::{Formatted, MediaAttachment, MediaSendKind, MediaThumbnail, Relation};
pub use backfill::{BackfillStatusProvider, BackfillStatusSnapshot};
pub use backup_state::BackupStateProvider;
pub use build_info::BuildInfo;
pub use devices::{DeviceInfo, DeviceList, DeviceListError, DeviceListService};
pub use dto::{
    BackupSnapshotDto, BackupStateDto, GeneratePreviewRequest, GeneratedPreviewDto,
    LinkPreviewRequest, MediaUploadKindDto, PreviewGenerationStatus, PreviewThumbnailBytes,
    PreviewThumbnailStatus, RecoveryStateDto,
};
pub use homeserver_status::{
    HomeserverBreakerSnapshot, HomeserverGateSnapshot, HomeserverStatusProvider,
};
pub use lifecycle::{
    AccountLifecycle, BackupAction, DeleteError, InsecureDevicesError, LoginError, LogoutError,
    RecoverError, RecoverResult, RedecryptUtdsError, RedecryptUtdsStats,
};
pub use linked_events::{FetchedEvent, KeptMedia, LinkedEventError, LinkedEventSource};
pub use matrix_oauth_acquire::{
    MatrixOAuthQrAcquireService, MatrixOAuthQrError, MatrixOAuthQrFlowDto,
    MatrixOAuthQrPresentation, MatrixOAuthQrStage,
};
pub use matrix_oauth_browser::{
    MatrixOAuthBrowserError, MatrixOAuthBrowserFlowDto, MatrixOAuthBrowserService,
    MatrixOAuthBrowserStage,
};
pub use matrix_oauth_grant::{
    MatrixOAuthQrGrantError, MatrixOAuthQrGrantFlowDto, MatrixOAuthQrGrantService,
};
pub use media::{GrowingResource, GrowingSource, MediaBody, MediaError, MediaProxy, MediaResource};
pub use media_sends::{
    recover_media_sends, MediaSendPorts, MediaSends, RecoveredMediaSends, MAX_ACTIVE_SENDS,
    QUEUE_WINDOW, RETRY_RETENTION,
};
pub use member_profiles::{
    MemberProfile, MemberProfileError, MemberProfileService, NoopMemberProfileService,
};
pub use oauth::bind as oauth_bind;
pub use oauth::{
    authentication_time as oauth_authentication_time, callback_url as oauth_callback_url,
    http_client as oauth_http_client, rate_limit::spawn_sweeper as spawn_oauth_rate_limit_sweeper,
    AppleNativeVerifier, AppleProvider, GenericOidcProvider, NativeIdentityVerifier, OAuthRuntime,
    OidcError, OidcProvider, UpstreamTokens, VerifiedIdentity,
    HANDSHAKE_TTL as OAUTH_HANDSHAKE_TTL,
};
pub use openapi::ApiDoc;
pub use preview_generation::PreviewGenerator;
pub use response::{ApiError, ApiResponse, ErrorBody, ErrorResponse};
pub use room_details::RoomDetailAcquirer;
pub use room_identity::{
    IdentityChangeKindDto, ResolveIdentityChange, RoomIdentityChangeDto, RoomIdentityService,
};
pub use search::{
    SearchHit, SearchHits, SearchQuery, SearchQueryError, SearchQueryParams, SearchSort,
};
pub use sender::{
    AccountActionsSender, EphemeralSender, ImagePackSender, LeaveOutcome, MembershipSender,
    MessageSender, NotificationSettingsSender, PowerLevelsSender, RoomEntrySender,
    RoomSettingsSender, SendError,
};
pub use state::{AppState, BasePathSetupError, BootstrapConfig, ManagementConfig, WebClientConfig};
pub use sync_state::SyncStateProvider;
pub use sync_status::{AccountSyncSnapshot, SyncStatusProvider};
pub use trust::{CurrentTrust, SenderTrustService, TrustBundle, TrustError, TrustSnapshot};
pub use upload_limit::{UploadLimit, UploadLimitProvider};
pub use uploads::{
    ClaimedBody, ClaimedFile, ClaimedUpload, SendThumbnail, SendThumbnailer, StageUploadError,
    StageUploadRequest, StagedUpload, StagedUploadService, UploadStream, MAX_PACK_IMAGE_BYTES,
};
pub use verification::{FlowStage, FlowSummary, VerificationService, VerifyError};
pub use web::web_client_embedded;
#[doc(hidden)]
pub use web::Bundle as WebBundle;
pub use web::RelocateError;

use std::collections::BTreeSet;

use axon_core::BasePath;
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, Method, Uri},
    middleware::from_fn_with_state,
    response::{Html, IntoResponse, Response},
    routing::{any, get, post, put},
    Json, Router,
};
use serde_json::{json, Value};
use tower_http::compression::{
    predicate::{DefaultPredicate, NotForContentType, Predicate},
    CompressionLayer,
};
use tower_http::trace::{DefaultOnResponse, TraceLayer};
use tracing::Level;

/// Build the top-level application router over the shared [`AppState`].
///
/// Handlers pull just the state they need (e.g. `State<Store>`) via `FromRef`,
/// so new shared dependencies can be added to `AppState` without touching
/// existing routes.
///
/// Under a base path (ADR 0144) the routes are wrapped so that the prefix is
/// removed before routing; see [`serve_under`].
pub fn router(state: AppState) -> Router {
    let base_path = state.base_path.clone();
    serve_under(routes(state), base_path)
}

/// A root route the OpenAPI document does not describe.
struct UndocumentedRoot {
    /// Its first path segment, which a base path must not use.
    segment: &'static str,
    /// Registers every route under that segment.
    routes: fn(&AppState) -> Router<AppState>,
}

/// Every root route outside `/v1`. The router registers these by iterating
/// this list, so one cannot be added without also being reserved: a base path
/// whose first segment equals one would swallow it (ADR 0144 section 1). A
/// test checks the list against the router in both directions.
const UNDOCUMENTED_ROOTS: &[UndocumentedRoot] = &[
    UndocumentedRoot {
        segment: "healthz",
        routes: healthz_routes,
    },
    UndocumentedRoot {
        segment: "bootstrap",
        routes: bootstrap_routes,
    },
];

/// First segments a base path may not use, because this server answers them
/// at the root and accepts unprefixed requests (ADR 0144 section 1): the root
/// of every OpenAPI path, [`UNDOCUMENTED_ROOTS`], and, when there is one, the
/// web bundle's top-level names. Client route roots (`rooms`, `settings`) are
/// deliberately not here: the client only ever produces prefixed URLs.
pub(crate) fn reserved_root_segments(bundle: Option<&web::Bundle>) -> BTreeSet<String> {
    use utoipa::OpenApi;

    let mut reserved: BTreeSet<String> = ApiDoc::openapi()
        .paths
        .paths
        .keys()
        .filter_map(|path| root_segment(path))
        .map(str::to_owned)
        .collect();
    reserved.extend(
        UNDOCUMENTED_ROOTS
            .iter()
            .map(|root| root.segment.to_owned()),
    );
    if let Some(bundle) = bundle {
        reserved.extend(bundle.top_level_names().map(str::to_owned));
    }
    reserved
}

/// The first segments of [`UNDOCUMENTED_ROOTS`], for the router test that
/// checks each one reaches a handler.
#[doc(hidden)]
pub fn undocumented_root_segments() -> impl Iterator<Item = &'static str> {
    UNDOCUMENTED_ROOTS.iter().map(|root| root.segment)
}

/// `v1` of `/v1/rooms/{room_id}`.
fn root_segment(path: &str) -> Option<&str> {
    let segment = path.strip_prefix('/')?.split('/').next()?;
    (!segment.is_empty()).then_some(segment)
}

/// Accept requests with and without the base path (ADR 0144 section 2).
///
/// The prefix is removed by a layer over an outer router whose only route is
/// the fallback, so it runs before the real router chooses a handler. A
/// `Router::layer` on the real router would run after routing, and
/// `Router::nest` would show the request log `/axon/v1/media-stream/<ticket>`,
/// which `redacted_request_path` does not recognise. Here every handler, route
/// template and the redaction see the paths they see at the root.
///
/// Never a redirect: under a proxy that strips the prefix, a redirect to the
/// prefixed form would come back unprefixed and loop.
fn serve_under(app: Router, base_path: BasePath) -> Router {
    if base_path.is_root() {
        return app;
    }
    Router::new()
        .fallback_service(app)
        .layer(axum::middleware::map_request_with_state(
            base_path,
            strip_base_path,
        ))
}

async fn strip_base_path(State(base_path): State<BasePath>, mut request: Request) -> Request {
    let uri = request.uri();
    let Some(path) = base_path.strip(uri.path()) else {
        return request;
    };
    match with_path(uri, path) {
        Some(uri) => *request.uri_mut() = uri,
        // Not expected: the path is a suffix of one already parsed, and the
        // base is unreserved characters only. If it happens the request goes
        // on unstripped and 404s, so say why. Not the path itself, which may
        // carry a media ticket.
        None => {
            debug_assert!(false, "a stripped request URI did not rebuild");
            tracing::warn!(
                base_path = base_path.as_str(),
                "could not rebuild a request URI without the base path; serving it as received"
            );
        }
    }
    request
}

/// `uri` with its path replaced and its query kept.
fn with_path(uri: &Uri, path: &str) -> Option<Uri> {
    let path_and_query = match uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_owned(),
    };
    let mut parts = uri.clone().into_parts();
    parts.path_and_query = Some(path_and_query.parse().ok()?);
    Uri::from_parts(parts).ok()
}

fn healthz_routes(_: &AppState) -> Router<AppState> {
    // Unversioned operational liveness probe — no auth (a monitor must reach
    // it without a token).
    Router::new().route("/healthz", get(healthz))
}

fn bootstrap_routes(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/bootstrap", any(routes::bootstrap::wrong_url))
        .route("/bootstrap/token", any(routes::bootstrap::wrong_url))
        .route(
            "/bootstrap/oauth/{provider}",
            any(routes::bootstrap::wrong_url),
        )
        .route("/bootstrap/{code}", get(routes::bootstrap::page))
        .route(
            "/bootstrap/{code}/token",
            post(routes::bootstrap::issue_bearer),
        )
        .route(
            "/bootstrap/{code}/oauth/{provider}",
            get(routes::bootstrap::start_oauth),
        )
        .route_layer(from_fn_with_state(
            state.bootstrap.clone(),
            routes::bootstrap::require_allowed_peer,
        ))
}

/// Every route, at the root.
fn routes(state: AppState) -> Router {
    // Every `/v1/…` HTTP route requires a valid bearer token (M7b). The guard is
    // a single layer over this sub-router rather than a per-route attachment, so
    // there is no route that can be added without it — including the lifecycle
    // verbs that were loopback-restricted before auth existed. `/healthz` and the
    // WebSocket are assembled outside it (below).
    let verifier = state.verifier.clone();
    // The scan body carries bounded base64 QR data. Cap the JSON body before
    // allocation/parsing rather than relying only on the post-parse field check.
    let matrix_oauth_qr = Router::new()
        .route(
            "/v1/accounts/login/qr",
            post(routes::matrix_oauth_acquire::create),
        )
        .route(
            "/v1/accounts/login/qr/{flow_id}",
            get(routes::matrix_oauth_acquire::get).delete(routes::matrix_oauth_acquire::cancel),
        )
        .route(
            "/v1/accounts/login/qr/{flow_id}/scan",
            post(routes::matrix_oauth_acquire::submit_scan),
        )
        .route(
            "/v1/accounts/login/qr/{flow_id}/check-code",
            post(routes::matrix_oauth_acquire::submit_check_code),
        )
        .route(
            "/v1/accounts/login/browser",
            post(routes::matrix_oauth_browser::create),
        )
        .route(
            "/v1/accounts/login/browser/{flow_id}",
            get(routes::matrix_oauth_browser::get).delete(routes::matrix_oauth_browser::cancel),
        )
        .route(
            "/v1/accounts/{account_id}/login-grants/qr",
            post(routes::matrix_oauth_grant::create),
        )
        .route(
            "/v1/accounts/{account_id}/login-grants/qr/{flow_id}",
            get(routes::matrix_oauth_grant::get).delete(routes::matrix_oauth_grant::cancel),
        )
        .route(
            "/v1/accounts/{account_id}/login-grants/qr/{flow_id}/scan",
            post(routes::matrix_oauth_grant::submit_scan),
        )
        .route(
            "/v1/accounts/{account_id}/login-grants/qr/{flow_id}/check-code",
            post(routes::matrix_oauth_grant::submit_check_code),
        )
        .layer(DefaultBodyLimit::max(10 * 1024));
    // The management API (ADR 0109). Its own sub-router so the operator's
    // switch is one layer over all of it, for the same reason the bearer gate
    // is: no management route can be added without it. Merged into `authed`
    // below, so the bearer gate runs first and the switch answers only an
    // authenticated caller.
    let management = Router::new()
        .route(
            "/v1/management/oauth/identities",
            get(routes::management::list_identities),
        )
        .route(
            "/v1/management/oauth/identities/{identity_id}",
            axum::routing::delete(routes::management::unbind_identity),
        )
        .route(
            "/v1/management/tokens",
            get(routes::management::list_tokens).post(routes::management::mint_token),
        )
        .route(
            "/v1/management/tokens/{token_id}",
            axum::routing::delete(routes::management::revoke_token),
        )
        .route(
            "/v1/management/accounts/{account_id}/history-verify",
            post(routes::management::requeue_history_verify),
        )
        .route(
            "/v1/management/oauth/binds",
            post(routes::management::start_bind),
        )
        .route(
            "/v1/management/oauth/binds/{bind_id}",
            get(routes::management::bind_status),
        )
        // The largest body here is a token label; cap it before parsing.
        .layer(DefaultBodyLimit::max(routes::management::MAX_BODY_BYTES))
        .route_layer(from_fn_with_state(
            state.management,
            routes::management::require_enabled,
        ));
    let authed = Router::new()
        .merge(matrix_oauth_qr)
        .merge(management)
        // Account read API: the cross-account list and a single account.
        .route("/v1/accounts", get(routes::accounts::list_accounts))
        // Runtime login / logout / recover — the secret-bearing lifecycle verbs.
        .route("/v1/accounts/login", post(routes::accounts::login))
        .route("/v1/accounts/import", post(routes::accounts::import_token))
        .route(
            "/v1/accounts/{account_id}/logout",
            post(routes::accounts::logout),
        )
        .route(
            "/v1/accounts/{account_id}/recover",
            post(routes::accounts::recover),
        )
        .route(
            "/v1/accounts/{account_id}/encryption/recovery",
            post(routes::encryption_recovery::change_encryption_recovery)
                .layer(DefaultBodyLimit::max(10 * 1024)),
        )
        .route(
            "/v1/accounts/{account_id}/backup/enable",
            post(routes::accounts::enable_backup),
        )
        .route(
            "/v1/accounts/{account_id}/backup/coverage",
            get(routes::backup_coverage::coverage),
        )
        .route(
            "/v1/accounts/{account_id}/backup/import",
            post(routes::backup_coverage::import),
        )
        .route(
            "/v1/accounts/{account_id}/utds/redecrypt",
            post(routes::accounts::redecrypt_utds),
        )
        // Read one account and delete one account (same path, two methods).
        .route(
            "/v1/accounts/{account_id}",
            get(routes::accounts::get_account).delete(routes::accounts::delete_account),
        )
        .route(
            "/v1/accounts/{account_id}/exclude_insecure_devices",
            put(routes::insecure_devices::set),
        )
        .route(
            "/v1/accounts/{account_id}/exclude_insecure_devices/impact",
            get(routes::insecure_devices::impact),
        )
        // Interactive SAS verification: start/list on one path, per-flow read +
        // accept/confirm/cancel below.
        .route(
            "/v1/accounts/{account_id}/verify",
            get(routes::verify::list_flows).post(routes::verify::start_verification),
        )
        .route(
            "/v1/accounts/{account_id}/verify/{flow_id}",
            get(routes::verify::get_flow),
        )
        .route(
            "/v1/accounts/{account_id}/verify/{flow_id}/accept",
            post(routes::verify::accept),
        )
        .route(
            "/v1/accounts/{account_id}/verify/{flow_id}/confirm",
            post(routes::verify::confirm),
        )
        .route(
            "/v1/accounts/{account_id}/verify/{flow_id}/cancel",
            post(routes::verify::cancel),
        )
        // Device-list / discovery (M16, ADR 0060): the picker a client reads
        // before starting SAS verification above. Defaults to the account's
        // own devices; `?user_id=` lists another user's (cross-user, ADR 0040).
        .route(
            "/v1/accounts/{account_id}/devices",
            get(routes::devices::list_devices),
        )
        // Full-text search across the index (M9b). Cross-account by default;
        // narrowed by the query filters. Returns hydrated events + BM25 score.
        .route("/v1/search", get(routes::search::search))
        // Server status (M10): the backfill engine's disk-space health, so a
        // client can tell when backfill has paused.
        .route("/v1/status", get(routes::status::get_status))
        // Optional features this server supports (ADR 0132 section 8); an
        // older server's 404 means none.
        .route(
            "/v1/capabilities",
            get(routes::capabilities::get_capabilities),
        )
        // Device push tokens (ADR 0113). The body cap is inside the auth
        // layer, so a missing bearer is still 401 before the body is read.
        .route(
            "/v1/push/registrations",
            put(routes::push::put_registration)
                .layer(DefaultBodyLimit::max(routes::push::MAX_BODY_BYTES)),
        )
        .route(
            "/v1/push/registrations/{id}",
            axum::routing::delete(routes::push::delete_registration),
        )
        .route("/v1/rooms", get(routes::rooms::list_rooms))
        // Room-list previews (#278): one read for every visible row's latest
        // message, instead of a timeline and member-list read per row.
        .route(
            "/v1/rooms/previews",
            post(routes::rooms::room_previews).layer(DefaultBodyLimit::max(
                routes::rooms::PREVIEWS_MAX_BODY_BYTES,
            )),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/emoji-packs",
            get(routes::image_packs::room_emoji_packs),
        )
        // Managing packs (ADR 0156). A state key may be empty, so it travels in
        // the query or the body and never in the path.
        .route(
            "/v1/accounts/{account_id}/image-packs",
            get(routes::image_pack_management::list_image_packs)
                .post(routes::image_pack_management::create_image_pack),
        )
        .route(
            "/v1/accounts/{account_id}/image-packs/images",
            post(routes::image_pack_management::upload_pack_image),
        )
        .route(
            "/v1/accounts/{account_id}/image-packs/enabled",
            put(routes::image_pack_management::set_image_pack_enabled),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/image-packs",
            get(routes::image_pack_management::room_image_packs)
                .patch(routes::image_pack_management::edit_image_pack)
                .delete(routes::image_pack_management::delete_image_pack),
        )
        // Pending invites (ADR 0091). Cross-account like `/v1/rooms`; accept
        // and reject reuse the existing join / leave verbs.
        .route("/v1/invites", get(routes::invites::list_invites))
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/members",
            get(routes::rooms::room_members),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/members/page",
            get(routes::member_page::member_page),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/timeline",
            get(routes::rooms::room_timeline),
        )
        // Relation aggregation reads (M8b): the room's threads and a thread-scoped
        // timeline, reusing the room timeline's cursor pagination.
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/threads",
            get(routes::rooms::room_threads),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/threads/{root_id}/timeline",
            get(routes::rooms::thread_timeline),
        )
        // Room-state read gaps (issue #404, ADR 0084): spaces hierarchy,
        // pinned messages, room info, and the upgrade chain.
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/space/children",
            get(routes::rooms::space_children),
        )
        .route(
            "/v1/accounts/{account_id}/spaces/graph",
            get(routes::space_graph::space_graph),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/space/browse",
            get(routes::space_browse::space_browse)
                .post(routes::space_browse::request_space_browse),
        )
        .route(
            "/v1/accounts/{account_id}/spaces/discovered",
            get(routes::space_browse::discovered_space_memberships),
        )
        // Paged replacement for space/children (ADR 0128).
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/space/hierarchy",
            get(routes::rooms::space_hierarchy),
        )
        // One selected unjoined room's summary (ADR 0128 decision 5).
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/discovery",
            get(routes::rooms::room_discovery),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/space/parents",
            get(routes::rooms::space_parents),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/pinned",
            get(routes::rooms::room_pinned),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/bridge",
            get(routes::room_bridge::room_bridge)
                .put(routes::room_bridge::set_room_bridge)
                .delete(routes::room_bridge::clear_room_bridge)
                .layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/info",
            get(routes::rooms::room_info),
        )
        .route(
            "/v1/accounts/{account_id}/users/{user_id}/identity/accept",
            post(routes::room_identity::accept),
        )
        .route(
            "/v1/accounts/{account_id}/users/{user_id}/identity/withdraw_verification",
            post(routes::room_identity::withdraw_verification),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/metadata",
            get(routes::room_metadata::room_metadata),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/homeserver_details",
            get(routes::room_metadata::room_homeserver_details),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/upgrade",
            get(routes::rooms::room_upgrade),
        )
        .route(
            "/v1/accounts/{account_id}/events/{event_id}",
            get(routes::events::get_event),
        )
        // Per-event relation aggregations (M8b): reaction tallies, direct replies,
        // and the forensic edit trail — resolved regardless of pagination.
        .route(
            "/v1/accounts/{account_id}/events/{event_id}/reactions",
            get(routes::events::get_reactions),
        )
        .route(
            "/v1/accounts/{account_id}/events/{event_id}/poll",
            get(routes::events::get_poll),
        )
        .route(
            "/v1/accounts/{account_id}/events/{event_id}/replies",
            get(routes::events::get_replies),
        )
        .route(
            "/v1/accounts/{account_id}/events/{event_id}/edits",
            get(routes::events::get_edits),
        )
        // Per-event verification bundle (M7c): at-decrypt snapshot + live evidence.
        .route(
            "/v1/accounts/{account_id}/events/{event_id}/verification",
            get(routes::events::get_verification_bundle),
        )
        // Mutations (M6). account_id is nested in the path; the response is the
        // created event id. Edit (PUT) and redact (DELETE) share one path.
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/send",
            post(routes::messages::send_message),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/send-sticker",
            post(routes::messages::send_sticker),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/polls",
            post(routes::polls::create_poll),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/polls/{event_id}/votes",
            post(routes::polls::vote_in_poll),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/polls/{event_id}/end",
            post(routes::polls::end_poll),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/send-status/{txn_id}",
            get(routes::message_send_receipts::get_message_send_receipt)
                .post(routes::message_send_receipts::post_receipted_message),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/send-media",
            post(routes::messages::send_media),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/send-media/status/{txn_id}",
            get(routes::message_send_receipts::get_media_send_event),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/send-media/async",
            post(routes::media_send_async::send_media_async),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/send-media/async/{send_id}",
            get(routes::media_send_async::get_media_send),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}",
            get(routes::events::get_linked_event)
                .put(routes::messages::edit_message)
                .delete(routes::messages::redact_event),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}/reactions",
            post(routes::messages::react),
        )
        // Ephemeral outbound signals: real Matrix read receipts (ADR 0067) and
        // typing notices (ADR 0068, M19a). Best-effort from the caller's
        // perspective; server-side these behave like any other mutation.
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/read",
            post(routes::ephemeral::send_read_receipt),
        )
        // The same receipts for many rooms the user cleared unopened (ADR 0153).
        .route(
            "/v1/rooms/read",
            post(routes::ephemeral::mark_rooms_read).layer(DefaultBodyLimit::max(
                routes::ephemeral::MARK_READ_MAX_BODY_BYTES,
            )),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/typing",
            put(routes::ephemeral::send_typing_notice),
        )
        // Existing-room membership (ADR 0068, M19b): leave/forget this
        // account's own membership, and invite/kick/ban/unban other users.
        // All resolve through `SdkGateway::room()` exactly like the M6
        // mutations above; none return an event id (see `MembershipSender`).
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/leave",
            post(routes::membership::leave_room),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/forget",
            post(routes::membership::forget_room),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/invite",
            post(routes::membership::invite_user),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/kick",
            post(routes::membership::kick_user),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/ban",
            post(routes::membership::ban_user),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/unban",
            post(routes::membership::unban_user),
        )
        // Room entry (ADR 0068, M19c): join, knock, create, create-DM. Unlike
        // the M19b membership block above, none of these resolve via
        // `SdkGateway::room()` — there is no `Room` handle until one of these
        // calls produces it — so they go through `RoomEntrySender` straight
        // to `ClientManager::get_or_connect`. Every response carries the
        // resulting room's id (`RoomEntryResultDto`).
        .route(
            "/v1/accounts/{account_id}/rooms/join",
            post(routes::room_entry::join_room),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/knock",
            post(routes::room_entry::knock_room),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/dm",
            post(routes::room_entry::create_dm),
        )
        .route(
            "/v1/accounts/{account_id}/rooms",
            post(routes::room_entry::create_room),
        )
        // Room settings (ADR 0068, M19d): name/topic/avatar/tags. name/topic/
        // avatar resolve through `SdkGateway::room()` exactly like the M19b
        // membership block; tags write room account data, not a state event
        // (see `RoomSettingsSender`'s doc comment). PUT/DELETE rather than
        // POST since these are idempotent field-set/clear operations, unlike
        // M19a/b/c's fire-once actions.
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/name",
            put(routes::room_settings::set_room_name),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/topic",
            put(routes::room_settings::set_room_topic),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/avatar",
            put(routes::room_settings::set_room_avatar)
                .delete(routes::room_settings::remove_room_avatar),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/tags/{tag}",
            put(routes::room_settings::set_room_tag).delete(routes::room_settings::remove_room_tag),
        )
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/direct",
            put(routes::room_settings::set_room_direct)
                .delete(routes::room_settings::clear_room_direct),
        )
        // Power levels (ADR 0068, M19e): role thresholds and per-user levels,
        // merged into one `m.room.power_levels` write, split from the M19d
        // block above because a bad write here can permanently strand the
        // caller — see `PowerLevelsSender`'s doc comment. GET returns the
        // fully resolved levels; no generic Tier-2 state read exists yet
        // (ADR 0055) to cover this otherwise.
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/power_levels",
            put(routes::power_levels::set_power_levels).get(routes::power_levels::get_power_levels),
        )
        // Notification settings (ADR 0145 § 1): each room's mode and the
        // account's defaults, all Matrix push rules written through
        // matrix-sdk's `NotificationSettings`. Writes answer with the
        // settings after the write, so the PUTs return data, not `{}`.
        .route(
            "/v1/accounts/{account_id}/rooms/{room_id}/notification-mode",
            get(routes::notification_settings::get_room_notification_mode)
                .put(routes::notification_settings::set_room_notification_mode),
        )
        .route(
            "/v1/accounts/{account_id}/notification-settings",
            get(routes::notification_settings::get_notification_settings)
                .put(routes::notification_settings::set_notification_settings),
        )
        // Account actions (ADR 0068, M19f): this account's own display name
        // and avatar, reading any user's profile, this account's ignore
        // list, and public-room directory search. None of these resolve
        // through a `Room` handle — same `ClientManager::get_or_connect`
        // resolution path as room-entry above. `get_user_profile` and
        // `search_public_rooms` are reads (their envelope carries real data,
        // not an empty object) mixed into the same port as the mutations,
        // the same shape `PowerLevelsSender` already has.
        .route(
            "/v1/accounts/{account_id}/profile/display_name",
            put(routes::account_actions::set_display_name),
        )
        .route(
            "/v1/accounts/{account_id}/profile/avatar",
            put(routes::account_actions::set_account_avatar)
                .delete(routes::account_actions::remove_account_avatar),
        )
        .route(
            "/v1/accounts/{account_id}/users/{user_id}/profile",
            get(routes::account_actions::get_user_profile),
        )
        .route(
            "/v1/accounts/{account_id}/users/{user_id}/ignore",
            put(routes::account_actions::ignore_user)
                .delete(routes::account_actions::unignore_user),
        )
        .route(
            "/v1/accounts/{account_id}/directory/public_rooms",
            get(routes::account_actions::search_public_rooms),
        )
        .route(
            "/v1/accounts/{account_id}/link-previews/generate",
            post(routes::preview_generation::generate).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route(
            "/v1/accounts/{account_id}/media/uploads/{upload_id}/preview",
            get(routes::preview_generation::thumbnail),
        )
        // Staged media uploads (M15a): client bytes are accepted and stored
        // before the later room-aware send-media mutation consumes them.
        .route(
            "/v1/accounts/{account_id}/media/uploads",
            post(routes::uploads::stage_upload),
        )
        .route(
            "/v1/accounts/{account_id}/media/uploads/{upload_id}",
            axum::routing::delete(routes::uploads::delete_upload),
        )
        // Per-device client state (M12): drafts / read markers, GET the merged
        // cross-device view and PUT a merge-upsert that fans out over /v1/ws.
        .route(
            "/v1/devices/{device_id}/state/{namespace}",
            get(routes::device_state::get_device_state).put(routes::device_state::put_device_state),
        )
        // Instance-wide preferences (ADR 0103): space-rail order, not nested
        // under an account. Allowlisted keys only; unknown keys 400.
        .route(
            "/v1/preferences/{key}",
            get(routes::preferences::get_preference).put(routes::preferences::put_preference),
        )
        // Media proxy. Authenticated download of an `mxc://` resource through
        // the account's live homeserver connection. Returns raw bytes, not the
        // JSON envelope, so it is not expressible cleanly in the same response
        // schema as the rest of the read API.
        .route(
            "/v1/media/{account_id}/{server_name}/{media_id}",
            get(routes::media::get_media),
        )
        // Homeserver-generated thumbnail variant of the same object (M17,
        // ADR 0063): proxies the Matrix C-S thumbnail endpoint via
        // `matrix_sdk::media::MediaFormat::Thumbnail`, instead of the full
        // original. Plain media only — encrypted media 400s before this
        // handler ever calls the proxy.
        .route(
            "/v1/media/{account_id}/{server_name}/{media_id}/thumbnail",
            get(routes::media::get_media_thumbnail),
        )
        // A URL standing in for this bearer token, for one video or audio
        // object, so a `<video>` element can load it (ADR 0139 section 5).
        .route(
            "/v1/media/{account_id}/{server_name}/{media_id}/stream-ticket",
            post(routes::media::create_stream_ticket),
        )
        // Keep unmatched `/v1/...` paths inside the authenticated API boundary:
        // they must not fall through to the browser-facing HTML fallback below.
        .route("/v1", get(v1_not_found))
        .route("/v1/{*path}", get(v1_not_found))
        .route_layer(from_fn_with_state(verifier, auth::require_bearer));

    // The third un-gated sibling (M14, ADR 0054): how a client obtains a
    // bearer token in the first place, so it cannot itself sit behind
    // `require_bearer`. Its own `oauth.enabled`/per-provider checks (and this
    // layer's rate limiter) are the boundary instead — see `routes::oauth`.
    let oauth_state = state.oauth.clone();
    let callback_router = Router::new()
        .route(
            "/v1/oauth/{provider}/callback",
            get(routes::oauth::callback_get)
                .post(routes::oauth::callback)
                .layer(DefaultBodyLimit::max(oauth::MAX_CALLBACK_BYTES)),
        )
        .route_layer(from_fn_with_state(
            oauth_state.clone(),
            oauth::rate_limit::rate_limit,
        ))
        .layer(axum::Extension(oauth::rate_limit::CallbackRateLimit))
        // Outermost: also harden responses returned early by the limiter.
        .layer(axum::middleware::map_response(
            routes::oauth::callback_response,
        ));
    let native_router = Router::new()
        .route(
            "/v1/oauth/apple/native/challenge",
            post(routes::oauth_native::challenge),
        )
        .route(
            "/v1/oauth/apple/native/token",
            post(routes::oauth_native::token),
        )
        .route_layer(from_fn_with_state(
            oauth_state.clone(),
            oauth::rate_limit::rate_limit,
        ))
        .layer(axum::Extension(oauth::rate_limit::NativeRateLimit));
    let oauth_router = Router::new()
        .route("/v1/oauth/providers", get(routes::oauth::providers))
        .route("/v1/oauth/authorize", get(routes::oauth::authorize))
        .route("/v1/oauth/token", post(routes::oauth::token))
        .route("/v1/oauth/bind", get(routes::oauth::bind))
        .route_layer(from_fn_with_state(
            oauth_state,
            oauth::rate_limit::rate_limit,
        ))
        .merge(callback_router)
        .merge(native_router)
        .layer(axum::middleware::map_response(
            routes::oauth_native::no_store,
        ));

    // Media by stream ticket (ADR 0139 section 5). Outside `require_bearer`:
    // the ticket in the path stands in for the token that issued it, which
    // the handler re-checks on every request. The request log never records
    // the ticket; see `redacted_request_path`.
    //
    // A wildcard, so a deeper path also reaches the handler, which answers
    // it with the route's own 404 and headers (no ticket contains `/`), not
    // the bearer-gated `/v1` catch-all's 401. A `{*rest}` route beside a
    // `{ticket}` one would conflict, and a nested router's fallback loses to
    // that catch-all.
    let media_stream_router = Router::new()
        .route(
            "/v1/media-stream/{*ticket}",
            get(routes::media::get_media_stream),
        )
        .layer(axum::middleware::map_response(
            routes::media::stream_ticket_headers,
        ));

    let mut app = Router::new();
    for root in UNDOCUMENTED_ROOTS {
        app = app.merge((root.routes)(&state));
    }
    app.merge(authed)
        // Live event fan-out. Not in the OpenAPI document — a WebSocket upgrade
        // isn't expressible in OpenAPI 3.1; the frame protocol is documented in
        // the `ws` module and ADR 0020. A browser can't set an `Authorization`
        // header on a socket, so the handler authenticates the token itself at
        // upgrade time rather than riding the `require_bearer` layer.
        .route("/v1/ws", get(ws::ws_handler))
        .merge(oauth_router)
        .merge(media_stream_router)
        // Everything that is not the API: the embedded web client when this
        // build carries one and `[server] web_client` is on (ADR 0116), else a
        // page saying there is none. This is intentionally outside the `/v1`
        // subtree so unknown API routes keep auth + JSON semantics above.
        .fallback(browser_fallback)
        // Compress JSON/HTML when the client sends `Accept-Encoding` (issue
        // #86). Inner of the two layers so the access log sees the encoded
        // response. Clients that do not advertise an encoding (the TUI's
        // reqwest, curl without `--compressed`) get the identity body. A
        // reverse proxy that already set Content-Encoding, or that fetches
        // identity from this process and encodes itself, will not double
        // compress — we skip a body that is already encoded.
        .layer(response_compression_layer())
        // Baseline per-request access log (method/path/status/latency) at INFO
        // so it's visible under the default log level, not just RUST_LOG=debug.
        // Without this, a request that stalls inside a handler (e.g. blocked on
        // a semaphore permit or slow disk I/O) leaves no server-side trace that
        // it was ever received at all.
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(|request: &axum::http::Request<Body>| {
                    tracing::info_span!(
                        "request",
                        method = %request.method(),
                        path = %redacted_request_path(request.uri().path()),
                        version = ?request.version(),
                    )
                })
                .on_response(DefaultOnResponse::new().level(Level::INFO)),
        )
        .with_state(state)
}

/// What the request log records as a request's path: the path, except that
/// anything under the stream-ticket prefix becomes the route template, so a
/// ticket never reaches the log (ADR 0139 section 5).
///
/// Matched by prefix rather than by the matched route, so a path under it that
/// matches no route, and falls to the `/v1/{*path}` catch-all, is redacted
/// too. The span is the only place the request pipeline records the path: the
/// layer's response and failure events log inside it and add no URI of their
/// own.
fn redacted_request_path(path: &str) -> &str {
    if path.starts_with(routes::media::MEDIA_STREAM_PREFIX) {
        "/v1/media-stream/{ticket}"
    } else {
        path
    }
}

/// gzip / brotli / zstd, negotiated from `Accept-Encoding`.
///
/// `DefaultPredicate` already skips gRPC, SSE, bodies under 32 bytes, and
/// `image/*` (SVG excepted). We additionally skip `audio/*`, `video/*`, and
/// `application/octet-stream` — the media proxy's inline-safe types and the
/// fallback it uses for everything else. Those bodies are already compressed
/// (or opaque binary) and the routes advertise `Accept-Ranges`; compressing
/// them would strip that header and fight `Range` requests. tower-http also
/// refuses to compress a response that already carries `Content-Range`.
fn response_compression_layer() -> CompressionLayer<impl Predicate> {
    CompressionLayer::new().compress_when(response_compression_predicate())
}

fn response_compression_predicate() -> impl Predicate {
    DefaultPredicate::new()
        .and(NotForContentType::const_new("audio/"))
        .and(NotForContentType::const_new("video/"))
        .and(NotForContentType::const_new("application/octet-stream"))
}

/// Liveness probe. Always returns `200 OK` with `{"status":"ok"}` — it does not
/// touch the database, so a transient DB outage does not cause restarts.
async fn healthz() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

/// JSON `404` for unknown `/v1/...` paths. These stay in the authenticated API
/// boundary instead of falling through to the browser-facing fallback page.
async fn v1_not_found() -> ApiError {
    ApiError::not_found("route not found")
}

/// Unmatched non-API paths: the web client, or [`no_web_client`].
async fn browser_fallback(
    State(web): State<WebClientConfig>,
    State(base_path): State<BasePath>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    match web.bundle() {
        Some(bundle) => bundle.respond(&method, uri.path(), &headers),
        None => no_web_client(&base_path).into_response(),
    }
}

/// Browser-facing informational page for a server that serves no web client.
/// Its hints name the paths under the base, which is how a visitor reached it.
fn no_web_client(base_path: &BasePath) -> Html<String> {
    // A base path holds only URL-unreserved characters, none of which HTML
    // gives a meaning to.
    let healthz = base_path.join("/healthz");
    let api = base_path.join("/v1/");
    Html(format!(
        r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <title>Axon</title>
  </head>
  <body>
    <h1>Axon</h1>
    <p>Axon is a self-hosted Matrix agent and API server.</p>
    <p>No web interface is served at this address. Use a compatible client such as <code>axon-tui</code>.</p>
    <p>Operational checks live at <code>{healthz}</code>. The API is served under <code>{api}</code>.</p>
  </body>
</html>
"#,
    ))
}

#[cfg(test)]
mod base_path_tests {
    use super::*;

    /// The reserved set covers the API and every undocumented root route, and
    /// a bundle adds its own top-level names.
    #[test]
    fn reserved_segments_cover_the_api_the_undocumented_roots_and_the_bundle() {
        use utoipa::OpenApi;

        let reserved = reserved_root_segments(None);
        for path in ApiDoc::openapi().paths.paths.keys() {
            let root = root_segment(path).expect("a documented path has a root segment");
            assert!(reserved.contains(root), "{path}");
        }
        for root in UNDOCUMENTED_ROOTS {
            assert!(reserved.contains(root.segment), "{}", root.segment);
        }
        assert!(
            !reserved.contains("rooms"),
            "client routes are not reserved"
        );

        let bundle = web::Bundle::new(&[
            ("/index.html", b"".as_slice()),
            ("/assets/app.js", b"".as_slice()),
            ("/version.json", b"".as_slice()),
        ])
        .unwrap();
        let with_bundle = reserved_root_segments(Some(&bundle));
        for name in ["assets", "index.html", "version.json"] {
            assert!(with_bundle.contains(name), "{name}");
        }
    }

    /// The other direction of the check (ADR 0144 section 1): the router
    /// registers no root route outside the reserved set. Every route of the
    /// served router is registered in this file, so its source is the
    /// inventory; a new `.route("/metrics", ...)` fails here until `metrics`
    /// joins [`UNDOCUMENTED_ROOTS`].
    #[test]
    fn every_route_registered_here_has_a_reserved_root() {
        let source = include_str!("lib.rs");
        let source = &source[..source.find("#[cfg(test)]").expect("tests follow the code")];
        let reserved = reserved_root_segments(None);
        let mut seen = 0;
        for call in [".route(", ".nest(", ".route_service(", ".nest_service("] {
            for (at, _) in source.match_indices(call) {
                let argument = source[at + call.len()..].trim_start();
                let Some(literal) = argument.strip_prefix('"') else {
                    panic!("{call} at byte {at} does not take a string literal path");
                };
                let path = &literal[..literal.find('"').expect("closing quote")];
                let root = root_segment(path).unwrap_or_else(|| panic!("{path:?}"));
                let root = root.split('{').next().unwrap_or(root);
                assert!(
                    reserved.contains(root),
                    "{path} is registered at the root but {root:?} is not reserved; \
                     register it through UNDOCUMENTED_ROOTS"
                );
                seen += 1;
            }
        }
        assert!(seen > 50, "the scan found the routes ({seen})");
    }

    #[test]
    fn with_path_keeps_the_query_and_the_authority() {
        let uri: Uri = "/axon/v1/rooms?limit=1&x=%2F".parse().unwrap();
        assert_eq!(
            with_path(&uri, "/v1/rooms").unwrap(),
            "/v1/rooms?limit=1&x=%2F"
        );
        let absolute: Uri = "http://example.com/axon?x".parse().unwrap();
        assert_eq!(with_path(&absolute, "/").unwrap(), "http://example.com/?x");
    }
}

#[cfg(test)]
mod redacted_request_path_tests {
    use super::redacted_request_path;

    #[test]
    fn only_paths_under_the_stream_ticket_prefix_are_redacted() {
        for path in [
            "/v1/media-stream/c2VjcmV0",
            "/v1/media-stream/c2VjcmV0/and/more",
            "/v1/media-stream/",
        ] {
            assert_eq!(redacted_request_path(path), "/v1/media-stream/{ticket}");
        }
        for path in [
            "/v1/media/00000000-0000-0000-0000-000000000000/example.org/abc",
            "/v1/media-stream",
            "/v1/rooms",
        ] {
            assert_eq!(redacted_request_path(path), path);
        }
    }
}

#[cfg(test)]
mod compression_predicate_tests {
    use axum::body::Body;
    use axum::http::{header, Response};
    use tower_http::compression::predicate::Predicate;

    use super::response_compression_predicate;

    fn should_compress(content_type: &str, body_len: usize) -> bool {
        let response = Response::builder()
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from("n".repeat(body_len)))
            .expect("response");
        response_compression_predicate().should_compress(&response)
    }

    /// Large enough to clear `DefaultPredicate`'s 32-byte floor.
    const LARGE: usize = 64;

    #[test]
    fn compresses_json_and_html() {
        assert!(should_compress("application/json", LARGE));
        assert!(should_compress("application/json; charset=utf-8", LARGE));
        assert!(should_compress("text/html; charset=utf-8", LARGE));
    }

    #[test]
    fn skips_bodies_under_the_size_floor() {
        assert!(!should_compress("application/json", 16));
    }

    #[test]
    fn skips_already_compressed_or_ranged_media() {
        assert!(!should_compress("image/png", LARGE));
        assert!(!should_compress("image/jpeg", LARGE));
        assert!(!should_compress("audio/mpeg", LARGE));
        assert!(!should_compress("video/mp4", LARGE));
        assert!(!should_compress("application/octet-stream", LARGE));
    }
}
