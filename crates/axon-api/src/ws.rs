//! The `/v1/ws` live-event WebSocket.
//!
//! A client opens one socket and receives every event the sync engine persists,
//! across all of this Axon's accounts, as it arrives, plus interactive
//! device-verification flow frames and allowlisted raw ephemeral events (ADR
//! 0056) forwarded without persistence. Each frame is a JSON envelope
//! `{ "type", "account_id", "payload" }` ([`WsEnvelope`]) — the same
//! `type`/`account_id`/`payload` shape used elsewhere on the wire. The `type`
//! tag discriminates the kind: `timeline.event` carries the read API's
//! [`EventDto`]; `timeline.event_decrypted` names a stored event to reread
//! after its content was decrypted. `verification.{requested,sas,done,cancelled}` carry a
//! [`VerificationFramePayload`] (SAS emoji/decimals, optional target device,
//! outcome); `ephemeral.passthrough` carries an allowlisted raw ephemeral
//! event (`m.typing`, `m.receipt`, …) verbatim (ADR 0056);
//! `unread_counts.changed` carries a room's SDK-derived unread counts
//! (issue #313, ADR 0070) — *not* built on the ADR 0056 ephemeral path, since
//! notification counts are per-room counters, not an ephemeral event.
//! `room_display_name.changed` carries a room's newly stored SDK-calculated
//! display name (ADR 0118).
//! `room_details.changed` names which per-room reads to repeat when their
//! values or availability change (ADR 0126).
//! `account.state_changed` reports that an account signed in, signed out, or
//! started being deleted, and when its homeserver ended the session if that is
//! why (ADR 0154); clients re-read `GET /v1/accounts`.
//! `account.own_identity_changed` reports the account's master-key replacement
//! and whether its device still needs to be cross-signed (ADR 0136).
//! `invite.added` / `invite.removed` carry the pending-invite inbox (ADR 0091).
//! `media_send.updated` carries an asynchronous media send's committed
//! status (ADR 0143 section 3).
//! `account_data.changed` carries persisted Matrix account data (`m.tag`,
//! `m.direct`, …; ADR 0103), including the image-pack types on which clients
//! drop cached packs (ADR 0156). `preferences.changed` carries instance-wide
//! preference writes (`space_order`, `message_gestures`).
//! `notification_settings.changed` names an account whose push rules changed,
//! from any client, or whose rooms' modes in the room list did, so open
//! clients re-read its notification settings and the room list (ADR 0145).
//! `poll.changed` names a poll, by its start event, whose votes, end, text or
//! undecryptable count may have changed; a client showing it reads it again
//! (ADR 0155).
//!
//! Delivery is **best-effort live tail**, not a replay: a client sees events
//! that arrive after it connects, and uses the HTTP read API for history. The
//! fan-out rides a [`tokio::sync::broadcast`] channel. When a subscriber lags,
//! the server logs the skipped frames and keeps the socket open (#1048).
//! Writing a frame to the socket itself is bounded too (see
//! `WRITE_TIMEOUT`): a peer that stops draining its TCP receive buffer gets
//! disconnected rather than parking the connection's task forever (#290).
//!
//! Like every `/v1/` route the socket requires a valid bearer token (M7b), but
//! it can't ride the HTTP `require_bearer` layer: a browser can't set an
//! `Authorization` header on a WebSocket. So the handler reads the token itself
//! at upgrade time — from the `Authorization` header (non-browser clients like
//! the TUI) or a `bearer.<token>` entry in `Sec-WebSocket-Protocol` (browsers) —
//! and rejects with `401` before upgrading if it is missing or invalid. The
//! token-bearing subprotocol is **never echoed** in the 101 response, so the
//! secret doesn't land in response headers/logs; the server instead echoes the
//! benign [`WS_SUBPROTOCOL`] name when the client offered it, keeping the
//! handshake RFC 6455-compliant for browsers (see #238).
//!
//! A long-lived socket also re-checks its token on an interval (revocation
//! happens out-of-process, via the CLI, so there is no push signal) and closes
//! when the token is revoked — otherwise a revoked client would keep receiving
//! frames forever.
//!
//! Finally, the socket emits a [`HEARTBEAT`] frame on an interval so that a
//! client can tell an idle account from a connection that has silently stopped
//! carrying bytes — the WiFi→cell handover case, where the socket stays `OPEN`
//! on both sides with no route between them. It is an ordinary frame rather
//! than a WebSocket ping because a browser answers pings inside its networking
//! stack and surfaces nothing to the page; see `DEFAULT_WS_HEARTBEAT_INTERVAL`
//! in `state.rs`. No client in this repository consumes it yet — the web
//! client's watchdog is PR #421, the TUI's is #418.

use std::sync::Arc;
use std::time::Duration;

use axon_core::{
    AccountDataFrame, AccountStateFrame, DeviceStateFrame, EphemeralFrame, InviteAddedFrame,
    InviteRemovedFrame, LiveFrame, PreferencesFrame, RoomDetailSource, RoomDetailsFrame,
    RoomDisplayNameFrame, SenderTrustFrame, SyncStateFrame, UnreadCountsFrame, VerificationFrame,
    VerificationFrameKind,
};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::auth::{self, TokenVerifier};
use crate::dto::EventDto;
use crate::state::{WsHeartbeatInterval, WsRevalidationInterval};

/// The `type` tag for a live timeline event frame. Namespaced so other frame
/// kinds (e.g. the `verification.*` frames below) extend the protocol without
/// colliding.
const TIMELINE_EVENT: &str = "timeline.event";

/// The `type` tag for the identifier-only re-decryption update (ADR 0020).
const TIMELINE_EVENT_DECRYPTED: &str = "timeline.event_decrypted";

/// The stored event to reread through `GET /v1/accounts/{account_id}/events/{event_id}`.
#[derive(Debug, Serialize)]
struct EventDecryptedPayload {
    room_id: String,
    event_id: String,
    arrival_order: i64,
}

/// The `type` tag for a poll whose result may have changed (ADR 0155).
const POLL_CHANGED: &str = "poll.changed";

/// Names the poll to read again. It carries no counts.
#[derive(Debug, Serialize)]
struct PollChangedPayload {
    room_id: String,
    /// The poll's start event.
    event_id: String,
}

/// The `type` tag for the periodic liveness beat. Carries no information: a
/// client uses only the fact that it arrived, to distinguish a quiet socket
/// from a dead one. The `account_id` is the nil UUID, because the beat belongs
/// to the connection rather than to any account — every consumer self-filters
/// on `account_id` (ADR 0020), so it reaches none of them.
const HEARTBEAT: &str = "heartbeat";

/// The benign WebSocket subprotocol the server negotiates when a browser client
/// offers it. It carries no credential: browsers offer `axon, bearer.<token>`
/// and the server echoes only `axon`, never the token-bearing entry. Echoing
/// *some* offered subprotocol is required so the 101 handshake is RFC 6455 §4.1
/// compliant (Chrome fails the connection otherwise); see #238 and ADR 0029.
const WS_SUBPROTOCOL: &str = "axon";

/// How long `pump` will wait for a frame write to drain before giving up on
/// the client. A live-tail reader that can't accept one frame in this long is
/// already indistinguishable from a dead peer; without this bound `send` can
/// park inside its `select!` branch indefinitely (a suspended laptop, a
/// NAT half-open connection, a deliberately slow reader), which also stalls
/// the periodic token-revalidation branch and lets a revoked token keep
/// receiving frames (issue #290).
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// The wire envelope for every `/v1/ws` frame: a `type` discriminant, the
/// `account_id` the frame pertains to, and a type-specific `payload`.
#[derive(Debug, Serialize)]
struct WsEnvelope<T> {
    #[serde(rename = "type")]
    kind: &'static str,
    account_id: Uuid,
    payload: T,
}

/// The wire payload for a `verification.*` frame: the live state of one SAS
/// verification flow. Fields that don't apply to a given stage are omitted
/// (e.g. `emoji`/`decimals` only on a `verification.sas` frame, `reason` only on
/// `verification.cancelled`).
#[derive(Debug, Serialize)]
struct VerificationFramePayload {
    flow_id: String,
    user_id: String,
    device_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    emoji: Option<Vec<EmojiPair>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decimals: Option<[u16; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// Only on `verification.requested`: the peer made the request and it waits
    /// for `POST …/verify/{flow_id}/accept`.
    #[serde(skip_serializing_if = "Option::is_none")]
    needs_accept: Option<bool>,
}

/// The `type` tag for an account master-key replacement or warning clearance (ADR 0136).
const ACCOUNT_OWN_IDENTITY_CHANGED: &str = "account.own_identity_changed";

#[derive(Serialize)]
struct OwnIdentityFramePayload {
    own_identity_changed: bool,
    identity_replaced: bool,
}

/// The wire payload of a [`HEARTBEAT`] frame: empty, on purpose. The envelope's
/// arrival is the whole signal, and an empty object leaves room to add fields
/// later without changing the frame's shape.
#[derive(Debug, Serialize)]
struct HeartbeatPayload {}

/// One SAS emoji: the symbol and its short English description.
#[derive(Debug, Serialize)]
struct EmojiPair {
    symbol: String,
    description: String,
}

/// The `type` tag for a sender-trust overlay frame (M7c).
const SENDER_TRUST_VIOLATION: &str = "sender_trust.violation";

/// The wire payload for a `sender_trust.violation` frame: the sender whose
/// current trust changed and the new violation state. Clients re-read the
/// timeline / verification bundle for that sender rather than diffing per-event.
#[derive(Debug, Serialize)]
struct SenderTrustFramePayload {
    user_id: String,
    verification_violation: bool,
}

impl From<SenderTrustFrame> for SenderTrustFramePayload {
    fn from(frame: SenderTrustFrame) -> Self {
        Self {
            user_id: frame.user_id,
            verification_violation: frame.verification_violation,
        }
    }
}

/// The `type` tag for a per-device state change frame (M12).
const DEVICE_STATE_CHANGED: &str = "device_state.changed";

/// The wire payload for a `device_state.changed` frame: the originating device,
/// the namespace, and the written entries (`null` = the key was deleted).
/// Receivers whose own device id matches `device_id` drop the frame (echo
/// suppression); on reconnect clients re-read the merged view over HTTP rather
/// than assuming the frames they missed.
#[derive(Debug, Serialize)]
struct DeviceStateFramePayload {
    device_id: Uuid,
    namespace: String,
    entries: serde_json::Map<String, serde_json::Value>,
    /// RFC 3339, matching the read API's timestamp shape.
    updated_at: String,
}

impl From<DeviceStateFrame> for DeviceStateFramePayload {
    fn from(frame: DeviceStateFrame) -> Self {
        Self {
            device_id: frame.device_id,
            namespace: frame.namespace,
            entries: frame
                .entries
                .into_iter()
                .map(|(key, value)| (key, value.unwrap_or(serde_json::Value::Null)))
                .collect(),
            updated_at: frame.updated_at.to_rfc3339(),
        }
    }
}

/// The `type` tag for a generic ephemeral passthrough frame (ADR 0056).
const EPHEMERAL_PASSTHROUGH: &str = "ephemeral.passthrough";

/// The wire payload for an `ephemeral.passthrough` frame: an allowlisted raw
/// ephemeral event forwarded verbatim. `room_id` is absent for account-scoped
/// signals (e.g. a future presence frame).
#[derive(Debug, Serialize)]
struct EphemeralFramePayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    room_id: Option<String>,
    event_type: String,
    content: serde_json::Value,
}

impl From<EphemeralFrame> for EphemeralFramePayload {
    fn from(frame: EphemeralFrame) -> Self {
        Self {
            room_id: frame.room_id,
            event_type: frame.event_type,
            content: frame.content,
        }
    }
}

/// The `type` tag for an SDK-derived unread-counts frame (issue #313, ADR
/// 0070).
const UNREAD_COUNTS_CHANGED: &str = "unread_counts.changed";

/// The wire payload for an `unread_counts.changed` frame: a room's
/// SDK-derived notification/highlight/unread-message counts, sourced from
/// matrix-sdk's read-receipt-based unread counters. See [`UnreadCountsFrame`].
#[derive(Debug, Serialize)]
struct UnreadCountsFramePayload {
    room_id: String,
    notification_count: u64,
    highlight_count: u64,
    unread_message_count: u64,
}

impl From<UnreadCountsFrame> for UnreadCountsFramePayload {
    fn from(frame: UnreadCountsFrame) -> Self {
        Self {
            room_id: frame.room_id,
            notification_count: frame.notification_count,
            highlight_count: frame.highlight_count,
            unread_message_count: frame.unread_message_count,
        }
    }
}

/// The `type` tag for a room display-name change frame (ADR 0118).
const ROOM_DISPLAY_NAME_CHANGED: &str = "room_display_name.changed";

/// The wire payload for a `room_display_name.changed` frame: the room's newly
/// stored SDK-calculated display name, the same value `RoomDto.display_name`
/// returns. See [`RoomDisplayNameFrame`].
#[derive(Debug, Serialize)]
struct RoomDisplayNameFramePayload {
    room_id: String,
    display_name: String,
}

impl From<RoomDisplayNameFrame> for RoomDisplayNameFramePayload {
    fn from(frame: RoomDisplayNameFrame) -> Self {
        Self {
            room_id: frame.room_id,
            display_name: frame.display_name,
        }
    }
}

/// The `type` tag for a room-details change frame (ADR 0126).
const ROOM_DETAILS_CHANGED: &str = "room_details.changed";

/// The wire payload for a `room_details.changed` frame: which of the room's
/// reads changed. A client re-reads each named endpoint; it never applies a
/// diff from the frame. See [`RoomDetailsFrame`].
#[derive(Debug, Serialize)]
struct RoomDetailsFramePayload {
    room_id: String,
    /// `metadata` (`GET …/metadata`), `member_counts` (`GET …/info`),
    /// `homeserver_details` (`GET …/homeserver_details`),
    /// `space_hierarchy` (`GET …/space/hierarchy` of this room, a space),
    /// `discovery` (`GET …/discovery` of this room, an unjoined room),
    /// `identity_changes` (`GET …/info`), `space_graph` (the account's
    /// `GET …/spaces/graph`), `space_browse` (the root's
    /// `GET …/space/browse` and the account's cached discovered memberships),
    /// `pinned` (`GET …/pinned`), `members` (`GET …/members/page`) and
    /// `image_packs` (`GET …/emoji-packs`), in that order.
    /// Clients ignore values they do not know. Route `space_graph` and
    /// `image_packs` by the envelope's account ID alone: a pack in one room
    /// can be enabled in all of them. Their room ID names one affected room.
    sources: Vec<&'static str>,
}

/// The wire name of a [`RoomDetailSource`].
fn room_detail_source(source: RoomDetailSource) -> &'static str {
    match source {
        RoomDetailSource::Metadata => "metadata",
        RoomDetailSource::MemberCounts => "member_counts",
        RoomDetailSource::HomeserverDetails => "homeserver_details",
        RoomDetailSource::SpaceHierarchy => "space_hierarchy",
        RoomDetailSource::Discovery => "discovery",
        RoomDetailSource::IdentityChanges => "identity_changes",
        RoomDetailSource::SpaceGraph => "space_graph",
        RoomDetailSource::SpaceBrowse => "space_browse",
        RoomDetailSource::Pinned => "pinned",
        RoomDetailSource::Members => "members",
        RoomDetailSource::ImagePacks => "image_packs",
    }
}

impl From<RoomDetailsFrame> for RoomDetailsFramePayload {
    fn from(frame: RoomDetailsFrame) -> Self {
        Self {
            room_id: frame.room_id,
            sources: frame.sources.into_iter().map(room_detail_source).collect(),
        }
    }
}

/// The `type` tag for an account sync-readiness transition frame (ADR 0030,
/// issue #241).
const ACCOUNT_SYNC_STATE: &str = "account.sync_state";

/// The wire payload for an `account.sync_state` frame: the account's new
/// readiness value. See [`crate::dto::AccountDto::sync_state`] for what each
/// value means.
#[derive(Debug, Serialize)]
struct SyncStateFramePayload {
    sync_state: &'static str,
}

impl From<SyncStateFrame> for SyncStateFramePayload {
    fn from(frame: SyncStateFrame) -> Self {
        Self {
            sync_state: frame.sync_state,
        }
    }
}

/// The `type` tag for an account lifecycle transition (ADR 0154).
const ACCOUNT_STATE_CHANGED: &str = "account.state_changed";

/// The wire payload for an `account.state_changed` frame. See
/// [`crate::dto::AccountDto`] for both fields.
#[derive(Debug, Serialize)]
struct AccountStateFramePayload {
    state: &'static str,
    session_rejected_at: Option<String>,
}

impl From<AccountStateFrame> for AccountStateFramePayload {
    fn from(frame: AccountStateFrame) -> Self {
        Self {
            state: frame.state,
            session_rejected_at: frame.session_rejected_at,
        }
    }
}

/// The `type` tag for a change to an account's push rules, or to the modes
/// the room list shows for its rooms (ADR 0145 § 1). Sent after the list has
/// the new modes.
const NOTIFICATION_SETTINGS_CHANGED: &str = "notification_settings.changed";

/// The wire payload for a `notification_settings.changed` frame: empty. The
/// envelope's `account_id` names the account; a client re-reads the
/// notification settings it displays. Raw `m.push_rules` stays off the bus.
#[derive(Debug, Serialize)]
struct NotificationSettingsFramePayload {}

/// The `type` tag for an asynchronous media send's new committed status (ADR
/// 0143 section 3). The payload is the status, as its `GET` returns it.
const MEDIA_SEND_UPDATED: &str = "media_send.updated";

/// The `type` tag for a newly persisted (or refreshed) pending invite
/// (ADR 0091).
const INVITE_ADDED: &str = "invite.added";

/// The `type` tag for a pending invite that is no longer pending (ADR 0091).
const INVITE_REMOVED: &str = "invite.removed";

/// Wire payload for `invite.added`: the same fields as [`InviteDto`](crate::dto::InviteDto).
#[derive(Debug, Serialize)]
struct InviteAddedFramePayload {
    account_id: uuid::Uuid,
    account_user_id: String,
    room_id: String,
    name: Option<String>,
    avatar_url: Option<String>,
    topic: Option<String>,
    canonical_alias: Option<String>,
    room_type: Option<String>,
    inviter_user_id: String,
    inviter_display_name: Option<String>,
    is_direct: bool,
    encrypted: bool,
    invited_at: String,
}

impl From<InviteAddedFrame> for InviteAddedFramePayload {
    fn from(frame: InviteAddedFrame) -> Self {
        Self {
            account_id: frame.account_id,
            account_user_id: frame.account_user_id,
            room_id: frame.room_id,
            name: frame.name,
            avatar_url: frame.avatar_url,
            topic: frame.topic,
            canonical_alias: frame.canonical_alias,
            room_type: frame.room_type,
            inviter_user_id: frame.inviter_user_id,
            inviter_display_name: frame.inviter_display_name,
            is_direct: frame.is_direct,
            encrypted: frame.encrypted,
            invited_at: frame.invited_at.to_rfc3339(),
        }
    }
}

/// Wire payload for `invite.removed`.
#[derive(Debug, Serialize)]
struct InviteRemovedFramePayload {
    room_id: String,
}

impl From<InviteRemovedFrame> for InviteRemovedFramePayload {
    fn from(frame: InviteRemovedFrame) -> Self {
        Self {
            room_id: frame.room_id,
        }
    }
}

/// The `type` tag for a persisted Matrix account-data frame (ADR 0103).
const ACCOUNT_DATA_CHANGED: &str = "account_data.changed";

/// Wire payload for `account_data.changed`. `room_id` is omitted for global
/// account data (`m.direct`, and the image-pack types of ADR 0156).
#[derive(Debug, Serialize)]
struct AccountDataFramePayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    room_id: Option<String>,
    event_type: String,
    content: serde_json::Value,
}

impl From<AccountDataFrame> for AccountDataFramePayload {
    fn from(frame: AccountDataFrame) -> Self {
        Self {
            room_id: frame.room_id,
            event_type: frame.event_type,
            content: frame.content,
        }
    }
}

/// The `type` tag for an instance-preference write (ADR 0103).
const PREFERENCES_CHANGED: &str = "preferences.changed";

/// Wire payload for `preferences.changed`. Receivers drop frames whose
/// `device_id` is their own.
#[derive(Debug, Serialize)]
struct PreferencesFramePayload {
    key: String,
    value: serde_json::Value,
    device_id: Uuid,
}

impl From<PreferencesFrame> for PreferencesFramePayload {
    fn from(frame: PreferencesFrame) -> Self {
        Self {
            key: frame.key,
            value: frame.value,
            device_id: frame.device_id,
        }
    }
}

/// The `type` tag for a verification frame of the given kind.
fn verification_type(kind: VerificationFrameKind) -> &'static str {
    match kind {
        VerificationFrameKind::Requested { .. } => "verification.requested",
        VerificationFrameKind::Sas => "verification.sas",
        VerificationFrameKind::Done => "verification.done",
        VerificationFrameKind::Cancelled => "verification.cancelled",
    }
}

impl From<VerificationFrame> for VerificationFramePayload {
    fn from(frame: VerificationFrame) -> Self {
        Self {
            flow_id: frame.flow_id,
            user_id: frame.target_user_id,
            device_id: frame.target_device_id,
            emoji: frame.emoji.map(|pairs| {
                pairs
                    .into_iter()
                    .map(|(symbol, description)| EmojiPair {
                        symbol,
                        description,
                    })
                    .collect()
            }),
            decimals: frame.decimals.map(|(a, b, c)| [a, b, c]),
            reason: frame.outcome,
            needs_accept: match frame.kind {
                VerificationFrameKind::Requested { needs_accept } => Some(needs_accept),
                _ => None,
            },
        }
    }
}

/// `GET /v1/ws` — authenticate, then upgrade the connection and stream live
/// frames to the client.
pub async fn ws_handler(
    State(live): State<broadcast::Sender<LiveFrame>>,
    State(verifier): State<Arc<dyn TokenVerifier>>,
    State(WsRevalidationInterval(revalidation)): State<WsRevalidationInterval>,
    State(WsHeartbeatInterval(heartbeat)): State<WsHeartbeatInterval>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    // Token via the Authorization header, or a `bearer.<token>` subprotocol for
    // browser clients that can't set headers on a socket.
    let Some(token) = auth::bearer_from_headers(&headers)
        .map(str::to_owned)
        .or_else(|| bearer_subprotocol(&headers))
    else {
        // The upgrade is an ordinary HTTP request until the 101, so the same
        // RFC 6750 `WWW-Authenticate` challenges as the HTTP gate apply here.
        return auth::missing_token_response("missing bearer token");
    };
    match verifier.verify(&token).await {
        Ok(Some(_)) => {}
        Ok(None) => return auth::invalid_token_response(),
        Err(err) => return err.into_response(),
    }

    // Subscribe before the upgrade completes so no event that arrives during the
    // handshake is missed. We echo the benign `axon` subprotocol when the client
    // offered it (`protocols` selects a protocol only if the client requested it),
    // which keeps the 101 handshake RFC 6455-compliant for browsers. We never echo
    // the token-bearing `bearer.<token>` entry — that would place the secret in the
    // 101 response headers, where proxies and access logs may capture it. Header-auth
    // clients (the TUI) offer no subprotocols, so nothing is negotiated for them.
    let rx = live.subscribe();
    ws.protocols([WS_SUBPROTOCOL])
        .on_upgrade(move |socket| pump(socket, rx, verifier, token, revalidation, heartbeat))
}

/// Find a `bearer.<token>` entry in the `Sec-WebSocket-Protocol` header and
/// return the token. The credential is accepted here but never echoed back as
/// the negotiated subprotocol — the server negotiates the benign
/// [`WS_SUBPROTOCOL`] instead (see [`ws_handler`]).
fn bearer_subprotocol(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("sec-websocket-protocol")?.to_str().ok()?;
    raw.split(',')
        .map(str::trim)
        .find_map(|proto| proto.strip_prefix("bearer."))
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

/// Serialize a [`LiveFrame`] to its `/v1/ws` envelope JSON. Each frame kind has
/// its own `type` tag and payload type, so the branches serialize separately.
fn encode_frame(frame: LiveFrame) -> Result<String, serde_json::Error> {
    match frame {
        LiveFrame::Timeline(event) => serde_json::to_string(&WsEnvelope {
            kind: TIMELINE_EVENT,
            account_id: event.account_id,
            payload: EventDto::from(event),
        }),
        LiveFrame::EventDecrypted(frame) => serde_json::to_string(&WsEnvelope {
            kind: TIMELINE_EVENT_DECRYPTED,
            account_id: frame.account_id,
            payload: EventDecryptedPayload {
                room_id: frame.room_id,
                event_id: frame.event_id,
                arrival_order: frame.arrival_order,
            },
        }),
        LiveFrame::Verification(frame) => serde_json::to_string(&WsEnvelope {
            kind: verification_type(frame.kind),
            account_id: frame.account_id,
            payload: VerificationFramePayload::from(frame),
        }),
        LiveFrame::OwnIdentityChanged(frame) => serde_json::to_string(&WsEnvelope {
            kind: ACCOUNT_OWN_IDENTITY_CHANGED,
            account_id: frame.account_id,
            payload: OwnIdentityFramePayload {
                own_identity_changed: frame.own_identity_changed,
                identity_replaced: frame.identity_replaced,
            },
        }),
        LiveFrame::SenderTrustChanged(frame) => serde_json::to_string(&WsEnvelope {
            kind: SENDER_TRUST_VIOLATION,
            account_id: frame.account_id,
            payload: SenderTrustFramePayload::from(frame),
        }),
        LiveFrame::DeviceState(frame) => serde_json::to_string(&WsEnvelope {
            kind: DEVICE_STATE_CHANGED,
            account_id: frame.account_id,
            payload: DeviceStateFramePayload::from(frame),
        }),
        LiveFrame::Ephemeral(frame) => serde_json::to_string(&WsEnvelope {
            kind: EPHEMERAL_PASSTHROUGH,
            account_id: frame.account_id,
            payload: EphemeralFramePayload::from(frame),
        }),
        LiveFrame::UnreadCountsChanged(frame) => serde_json::to_string(&WsEnvelope {
            kind: UNREAD_COUNTS_CHANGED,
            account_id: frame.account_id,
            payload: UnreadCountsFramePayload::from(frame),
        }),
        LiveFrame::RoomDisplayNameChanged(frame) => serde_json::to_string(&WsEnvelope {
            kind: ROOM_DISPLAY_NAME_CHANGED,
            account_id: frame.account_id,
            payload: RoomDisplayNameFramePayload::from(frame),
        }),
        LiveFrame::RoomDetailsChanged(frame) => serde_json::to_string(&WsEnvelope {
            kind: ROOM_DETAILS_CHANGED,
            account_id: frame.account_id,
            payload: RoomDetailsFramePayload::from(frame),
        }),
        LiveFrame::SyncStateChanged(frame) => serde_json::to_string(&WsEnvelope {
            kind: ACCOUNT_SYNC_STATE,
            account_id: frame.account_id,
            payload: SyncStateFramePayload::from(frame),
        }),
        LiveFrame::AccountStateChanged(frame) => serde_json::to_string(&WsEnvelope {
            kind: ACCOUNT_STATE_CHANGED,
            account_id: frame.account_id,
            payload: AccountStateFramePayload::from(frame),
        }),
        LiveFrame::InviteAdded(frame) => serde_json::to_string(&WsEnvelope {
            kind: INVITE_ADDED,
            account_id: frame.account_id,
            payload: InviteAddedFramePayload::from(frame),
        }),
        LiveFrame::InviteRemoved(frame) => serde_json::to_string(&WsEnvelope {
            kind: INVITE_REMOVED,
            account_id: frame.account_id,
            payload: InviteRemovedFramePayload::from(frame),
        }),
        LiveFrame::AccountDataChanged(frame) => serde_json::to_string(&WsEnvelope {
            kind: ACCOUNT_DATA_CHANGED,
            account_id: frame.account_id,
            payload: AccountDataFramePayload::from(frame),
        }),
        LiveFrame::NotificationSettingsChanged(frame) => serde_json::to_string(&WsEnvelope {
            kind: NOTIFICATION_SETTINGS_CHANGED,
            account_id: frame.account_id,
            payload: NotificationSettingsFramePayload {},
        }),
        LiveFrame::MediaSendUpdated(status) => serde_json::to_string(&WsEnvelope {
            kind: MEDIA_SEND_UPDATED,
            account_id: status.account_id,
            payload: crate::dto::MediaSendStatusDto::from(status),
        }),
        LiveFrame::PollChanged(frame) => serde_json::to_string(&WsEnvelope {
            kind: POLL_CHANGED,
            account_id: frame.account_id,
            payload: PollChangedPayload {
                room_id: frame.room_id,
                event_id: frame.event_id,
            },
        }),
        LiveFrame::PreferencesChanged(frame) => serde_json::to_string(&WsEnvelope {
            kind: PREFERENCES_CHANGED,
            // Instance-scoped. The envelope still carries `account_id` so
            // existing clients that require the field on every frame can
            // ignore an unknown `type` instead of treating the frame as a
            // protocol error. The nil UUID is the sentinel that this frame
            // is not account-scoped — a consumer that self-filters by known
            // accounts must special-case this type rather than drop it.
            account_id: Uuid::nil(),
            payload: PreferencesFramePayload::from(frame),
        }),
    }
}

/// The result of a [`send_with_timeout`] call.
enum SendOutcome {
    /// The peer's socket accepted the message.
    Delivered,
    /// The peer hung up.
    Closed,
    /// The peer didn't drain the write within [`WRITE_TIMEOUT`].
    TimedOut,
}

/// Send one message on `socket`, bounded by [`WRITE_TIMEOUT`]. Every send in
/// `pump` goes through this — including the best-effort revocation `Close`
/// notice — so a peer that stops draining its TCP receive buffer (suspended
/// laptop, half-open NAT, deliberately slow reader) can never park the task
/// indefinitely, which would otherwise also suspend the `select!`'s
/// revalidation branch and let a revoked token keep its stream open (#290).
async fn send_with_timeout(socket: &mut WebSocket, message: Message) -> SendOutcome {
    match tokio::time::timeout(WRITE_TIMEOUT, socket.send(message)).await {
        Ok(Ok(())) => SendOutcome::Delivered,
        Ok(Err(_)) => SendOutcome::Closed,
        Err(_) => SendOutcome::TimedOut,
    }
}

/// Forward live frames to one connected client until either side hangs up or the
/// client's token is revoked.
///
/// `verifier` + `token` + `revalidation` drive a periodic token re-check:
/// revocation happens out-of-process (the `axon token revoke` CLI writes the DB),
/// so a live socket polls to notice it and closes when the token stops verifying.
///
/// `heartbeat` drives the [`HEARTBEAT`] beat that lets a client measure silence
/// on an otherwise idle socket.
async fn pump(
    mut socket: WebSocket,
    mut rx: broadcast::Receiver<LiveFrame>,
    verifier: Arc<dyn TokenVerifier>,
    token: String,
    revalidation: Duration,
    heartbeat: Duration,
) {
    let mut revalidate = tokio::time::interval(revalidation);
    // The interval's first tick is immediate; consume it — we just verified the
    // token at upgrade, so the first *re*-check should be one interval out.
    revalidate.tick().await;

    let mut beat = tokio::time::interval(heartbeat);
    // A beat is only ever evidence about *now*, so a tick missed while this task
    // was busy elsewhere has nothing to catch up on. The default `Burst`
    // behaviour would fire every skipped tick back to back the moment the task
    // resumes — a long `send_with_timeout` on a slow peer is enough — which
    // would spend the client's whole silence budget in one instant and teach it
    // nothing. `Delay` just resumes the cadence from here.
    beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // As above: the first tick is immediate, and the client has just seen the
    // 101 — the first *beat* belongs one interval out.
    beat.tick().await;

    loop {
        tokio::select! {
            // Periodic token revalidation. A revoked token closes the socket; a
            // transient verifier error is logged but does not drop a live client.
            _ = revalidate.tick() => {
                match verifier.verify(&token).await {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        tracing::info!("websocket token revoked; closing socket");
                        // Best-effort notice: the socket is closing either way, so a
                        // timed-out or failed send changes nothing here.
                        let _ = send_with_timeout(&mut socket, Message::Close(None)).await;
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(error = ?err, "websocket token revalidation failed; keeping socket open");
                    }
                }
            }

            // The periodic liveness beat. A failed or timed-out write means the
            // same thing here as anywhere else in this loop: the peer is gone.
            _ = beat.tick() => {
                let text = match serde_json::to_string(&WsEnvelope {
                    kind: HEARTBEAT,
                    account_id: Uuid::nil(),
                    payload: HeartbeatPayload {},
                }) {
                    Ok(text) => text,
                    Err(err) => {
                        // A fixed, field-less struct cannot realistically fail to
                        // serialize; log and skip rather than dropping a live client.
                        tracing::error!(error = %err, "failed to serialize heartbeat frame");
                        continue;
                    }
                };
                match send_with_timeout(&mut socket, Message::Text(text.into())).await {
                    SendOutcome::Delivered => {}
                    SendOutcome::Closed => break,
                    SendOutcome::TimedOut => {
                        tracing::info!("websocket heartbeat write timed out; closing socket");
                        break;
                    }
                }
            }

            // A live frame to push out.
            received = rx.recv() => match received {
                Ok(frame) => {
                    let text = match encode_frame(frame) {
                        Ok(text) => text,
                        Err(err) => {
                            // Serializing a JSON value can't realistically fail;
                            // log and skip rather than dropping the connection.
                            tracing::error!(error = %err, "failed to serialize live frame");
                            continue;
                        }
                    };
                    match send_with_timeout(&mut socket, Message::Text(text.into())).await {
                        SendOutcome::Delivered => {}
                        // The client is gone; stop pumping.
                        SendOutcome::Closed => break,
                        // The client hasn't drained the socket in time; treat it like a
                        // dead peer rather than parking here and stalling revalidation.
                        SendOutcome::TimedOut => {
                            tracing::info!("websocket write timed out; closing socket");
                            break;
                        }
                    }
                }
                // The client couldn't keep up and the channel overwrote unread
                // events. Skipping the backlog is the intended degradation for a
                // live tail — note it and keep the connection alive.
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "websocket client lagged; dropped live events");
                }
                // The sender was dropped (engine shutting down): no more events.
                Err(broadcast::error::RecvError::Closed) => break,
            },

            // Client -> server traffic. We accept no commands yet, but must read
            // the socket to observe a close and let axum answer control frames
            // (ping/pong) automatically.
            from_client = socket.recv() => match from_client {
                Some(Ok(Message::Close(_))) | None => break,
                Some(Err(_)) => break,
                // Ignore any data frames a client sends; there's no protocol for
                // them yet.
                Some(Ok(_)) => {}
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axon_core::{
        AccountDataFrame, EphemeralFrame, EventDecryptedFrame, LiveEvent, PreferencesFrame,
        SenderTrustFrame, SyncStateFrame, UnreadCountsFrame, VerificationFrame,
        VerificationFrameKind,
    };
    use serde_json::Value;

    fn decode(frame: LiveFrame) -> Value {
        serde_json::from_str(&encode_frame(frame).expect("encode")).expect("json")
    }

    #[test]
    fn event_decrypted_frame_identifies_the_stored_event() {
        let account_id = Uuid::new_v4();
        let frame = decode(LiveFrame::EventDecrypted(EventDecryptedFrame {
            account_id,
            room_id: "!room:example.org".to_owned(),
            event_id: "$event:example.org".to_owned(),
            arrival_order: 7,
        }));
        assert_eq!(
            frame,
            serde_json::json!({
                "type": "timeline.event_decrypted",
                "account_id": account_id,
                "payload": {
                    "room_id": "!room:example.org",
                    "event_id": "$event:example.org",
                    "arrival_order": 7
                }
            })
        );
    }

    /// The beat is an ordinary envelope, so a client that predates it decodes it
    /// and routes it nowhere rather than choking. The nil `account_id` is what
    /// keeps it out of every consumer's self-filter (ADR 0020).
    #[test]
    fn heartbeat_frame_keeps_its_wire_shape() {
        let text = serde_json::to_string(&WsEnvelope {
            kind: HEARTBEAT,
            account_id: Uuid::nil(),
            payload: HeartbeatPayload {},
        })
        .expect("encode");
        let v: Value = serde_json::from_str(&text).expect("json");

        assert_eq!(v["type"], "heartbeat");
        assert_eq!(v["account_id"], Uuid::nil().to_string());
        assert_eq!(v["payload"], serde_json::json!({}));
    }

    #[test]
    fn timeline_frame_keeps_its_wire_shape() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::Timeline(LiveEvent {
            account_id,
            event_id: "$e:localhost".to_owned(),
            room_id: "!r:localhost".to_owned(),
            sender: "@a:localhost".to_owned(),
            state_key: None,
            prev_content: None,
            origin_ts: 42,
            arrival_order: 7,
            event_type: "m.room.message".to_owned(),
            content: None,
            body: Some("hi".to_owned()),
            relates_to: None,
            sender_trust: Some("verified".to_owned()),
            utd_reason: None,
            notifies: true,
        }));
        assert_eq!(v["type"], "timeline.event");
        assert_eq!(v["account_id"], account_id.to_string());
        assert_eq!(v["payload"]["event_id"], "$e:localhost");
        assert_eq!(v["payload"]["sender_trust"], "verified");
        // A live frame carries arrival order like a timeline read does: a client
        // choosing a read-receipt target must not have to treat a live event as a
        // special case with no position (ADR 0089).
        assert_eq!(v["payload"]["arrival_order"], 7);
        assert_eq!(v["payload"]["notifies"], true);
    }

    #[test]
    fn timeline_frame_carries_the_utd_reason() {
        let v = decode(LiveFrame::Timeline(LiveEvent {
            account_id: Uuid::new_v4(),
            event_id: "$e:localhost".to_owned(),
            room_id: "!r:localhost".to_owned(),
            sender: "@a:localhost".to_owned(),
            state_key: None,
            prev_content: None,
            origin_ts: 42,
            arrival_order: 7,
            event_type: "m.room.encrypted".to_owned(),
            content: None,
            body: None,
            relates_to: None,
            sender_trust: None,
            utd_reason: Some(axon_core::UtdReason::withheld("m.unverified")),
            notifies: false,
        }));
        // Present when false: a client reads its absence as an older server.
        assert_eq!(v["payload"]["notifies"], false);
        assert_eq!(
            v["payload"]["utd_reason"],
            serde_json::json!({
                "kind": "withheld",
                "withheld_code": "m.unverified",
                "verification_level": null,
            })
        );
    }

    #[test]
    fn sas_frame_carries_emoji_and_decimals() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::Verification(VerificationFrame {
            account_id,
            flow_id: "$flow".to_owned(),
            kind: VerificationFrameKind::Sas,
            target_user_id: "@u:hs".to_owned(),
            target_device_id: Some("DEV".to_owned()),
            emoji: Some(vec![("🐶".to_owned(), "Dog".to_owned())]),
            decimals: Some((1, 2, 3)),
            outcome: None,
        }));
        assert_eq!(v["type"], "verification.sas");
        assert_eq!(v["account_id"], account_id.to_string());
        assert_eq!(v["payload"]["flow_id"], "$flow");
        assert_eq!(v["payload"]["device_id"], "DEV");
        assert_eq!(v["payload"]["emoji"][0]["symbol"], "🐶");
        assert_eq!(v["payload"]["emoji"][0]["description"], "Dog");
        assert_eq!(v["payload"]["decimals"], serde_json::json!([1, 2, 3]));
        // Fields that don't apply to this stage are omitted, not null.
        assert!(v["payload"].get("reason").is_none());
    }

    #[test]
    fn requested_and_terminal_frames_tag_correctly() {
        let account_id = Uuid::new_v4();
        let requested = decode(LiveFrame::Verification(VerificationFrame {
            account_id,
            flow_id: "$f".to_owned(),
            kind: VerificationFrameKind::Requested { needs_accept: true },
            target_user_id: "@u:hs".to_owned(),
            target_device_id: Some("DEV".to_owned()),
            emoji: None,
            decimals: None,
            outcome: None,
        }));
        assert_eq!(requested["type"], "verification.requested");
        // No SAS yet → emoji/decimals omitted.
        assert!(requested["payload"].get("emoji").is_none());
        assert!(requested["payload"].get("decimals").is_none());
        assert_eq!(requested["payload"]["needs_accept"], true);

        let cancelled = decode(LiveFrame::Verification(VerificationFrame {
            account_id,
            flow_id: "$f".to_owned(),
            kind: VerificationFrameKind::Cancelled,
            target_user_id: "@u:hs".to_owned(),
            target_device_id: Some("DEV".to_owned()),
            emoji: None,
            decimals: None,
            outcome: Some("user cancelled".to_owned()),
        }));
        assert_eq!(cancelled["type"], "verification.cancelled");
        assert_eq!(cancelled["payload"]["reason"], "user cancelled");
        assert!(cancelled["payload"].get("needs_accept").is_none());

        let done = decode(LiveFrame::Verification(VerificationFrame {
            account_id,
            flow_id: "$f".to_owned(),
            kind: VerificationFrameKind::Done,
            target_user_id: "@u:hs".to_owned(),
            target_device_id: Some("DEV".to_owned()),
            emoji: None,
            decimals: None,
            outcome: None,
        }));
        assert_eq!(done["type"], "verification.done");
    }

    #[test]
    fn device_state_frame_wire_shape() {
        let account_id = Uuid::new_v4();
        let device_id = Uuid::new_v4();
        let v = decode(LiveFrame::DeviceState(DeviceStateFrame {
            account_id,
            device_id,
            namespace: "drafts".to_owned(),
            entries: vec![
                (
                    "!r:localhost".to_owned(),
                    Some(serde_json::json!({"text": "hi"})),
                ),
                ("!gone:localhost".to_owned(), None),
            ],
            updated_at: chrono::Utc::now(),
        }));
        assert_eq!(v["type"], "device_state.changed");
        assert_eq!(v["account_id"], account_id.to_string());
        assert_eq!(v["payload"]["device_id"], device_id.to_string());
        assert_eq!(v["payload"]["namespace"], "drafts");
        assert_eq!(v["payload"]["entries"]["!r:localhost"]["text"], "hi");
        // A deletion rides as an explicit null, not an absent key.
        assert!(v["payload"]["entries"]["!gone:localhost"].is_null());
        assert!(v["payload"]["updated_at"].is_string());
    }

    #[test]
    fn ephemeral_frame_wire_shape() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::Ephemeral(EphemeralFrame {
            account_id,
            room_id: Some("!r:localhost".to_owned()),
            event_type: "m.typing".to_owned(),
            content: serde_json::json!({ "user_ids": ["@alice:localhost"] }),
        }));
        assert_eq!(v["type"], "ephemeral.passthrough");
        assert_eq!(v["account_id"], account_id.to_string());
        assert_eq!(v["payload"]["room_id"], "!r:localhost");
        assert_eq!(v["payload"]["event_type"], "m.typing");
        assert_eq!(v["payload"]["content"]["user_ids"][0], "@alice:localhost");
    }

    #[test]
    fn ephemeral_frame_omits_room_id_when_absent() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::Ephemeral(EphemeralFrame {
            account_id,
            room_id: None,
            event_type: "m.presence".to_owned(),
            content: serde_json::json!({ "presence": "online" }),
        }));
        assert!(v["payload"].get("room_id").is_none());
    }

    #[test]
    fn sender_trust_violation_frame_wire_shape() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::SenderTrustChanged(SenderTrustFrame {
            account_id,
            user_id: "@bob:localhost".to_owned(),
            verification_violation: true,
        }));
        assert_eq!(v["type"], "sender_trust.violation");
        assert_eq!(v["account_id"], account_id.to_string());
        assert_eq!(v["payload"]["user_id"], "@bob:localhost");
        assert_eq!(v["payload"]["verification_violation"], true);
    }

    #[test]
    fn unread_counts_changed_frame_wire_shape() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::UnreadCountsChanged(UnreadCountsFrame {
            account_id,
            room_id: "!r:localhost".to_owned(),
            notification_count: 3,
            highlight_count: 1,
            unread_message_count: 5,
        }));
        assert_eq!(v["type"], "unread_counts.changed");
        assert_eq!(v["account_id"], account_id.to_string());
        assert_eq!(v["payload"]["room_id"], "!r:localhost");
        assert_eq!(v["payload"]["notification_count"], 3);
        assert_eq!(v["payload"]["highlight_count"], 1);
        assert_eq!(v["payload"]["unread_message_count"], 5);
    }

    #[test]
    fn room_display_name_changed_frame_wire_shape() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::RoomDisplayNameChanged(RoomDisplayNameFrame {
            account_id,
            room_id: "!r:localhost".to_owned(),
            display_name: "Alice, Bob".to_owned(),
        }));
        assert_eq!(v["type"], "room_display_name.changed");
        assert_eq!(v["account_id"], account_id.to_string());
        assert_eq!(v["payload"]["room_id"], "!r:localhost");
        assert_eq!(v["payload"]["display_name"], "Alice, Bob");
    }

    #[test]
    fn room_details_changed_frame_wire_shape() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::RoomDetailsChanged(RoomDetailsFrame {
            account_id,
            room_id: "!r:localhost".to_owned(),
            sources: [
                RoomDetailSource::ImagePacks,
                RoomDetailSource::Members,
                RoomDetailSource::Pinned,
                RoomDetailSource::SpaceBrowse,
                RoomDetailSource::SpaceGraph,
                RoomDetailSource::IdentityChanges,
                RoomDetailSource::Discovery,
                RoomDetailSource::SpaceHierarchy,
                RoomDetailSource::HomeserverDetails,
                RoomDetailSource::MemberCounts,
                RoomDetailSource::Metadata,
            ]
            .into(),
        }));
        assert_eq!(v["type"], "room_details.changed");
        assert_eq!(v["account_id"], account_id.to_string());
        assert_eq!(
            v["payload"],
            serde_json::json!({"room_id": "!r:localhost", "sources": ["metadata", "member_counts", "homeserver_details", "space_hierarchy", "discovery", "identity_changes", "space_graph", "space_browse", "pinned", "members", "image_packs"]})
        );
    }

    #[test]
    fn poll_changed_frame_wire_shape() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::PollChanged(axon_core::PollChangedFrame {
            account_id,
            room_id: "!r:localhost".to_owned(),
            event_id: "$poll".to_owned(),
        }));
        assert_eq!(v["type"], "poll.changed");
        assert_eq!(v["account_id"], account_id.to_string());
        assert_eq!(
            v["payload"],
            serde_json::json!({ "room_id": "!r:localhost", "event_id": "$poll" })
        );
    }

    #[test]
    fn notification_settings_changed_frame_wire_shape() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::NotificationSettingsChanged(
            axon_core::NotificationSettingsFrame { account_id },
        ));
        assert_eq!(v["type"], "notification_settings.changed");
        assert_eq!(v["account_id"], account_id.to_string());
        assert_eq!(v["payload"], serde_json::json!({}));
    }

    #[test]
    fn sync_state_changed_frame_wire_shape() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::SyncStateChanged(SyncStateFrame {
            account_id,
            sync_state: "ready",
        }));
        assert_eq!(v["type"], "account.sync_state");
        assert_eq!(v["account_id"], account_id.to_string());
        assert_eq!(v["payload"]["sync_state"], "ready");
    }

    #[test]
    fn account_state_changed_frame_wire_shape() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::AccountStateChanged(AccountStateFrame {
            account_id,
            state: "deactivated",
            session_rejected_at: Some("2026-12-26T18:00:00+00:00".to_owned()),
        }));
        assert_eq!(
            v,
            serde_json::json!({
                "type": "account.state_changed",
                "account_id": account_id,
                "payload": {
                    "state": "deactivated",
                    "session_rejected_at": "2026-12-26T18:00:00+00:00",
                },
            })
        );
        // The reason is always present, so a client can tell "not rejected"
        // from a server that does not say.
        let v = decode(LiveFrame::AccountStateChanged(AccountStateFrame {
            account_id,
            state: "active",
            session_rejected_at: None,
        }));
        assert_eq!(
            v["payload"],
            serde_json::json!({"state": "active", "session_rejected_at": null})
        );
    }

    #[test]
    fn own_identity_changed_frame_wire_shape() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::OwnIdentityChanged(axon_core::OwnIdentityFrame {
            account_id,
            own_identity_changed: true,
            identity_replaced: true,
        }));
        assert_eq!(ACCOUNT_OWN_IDENTITY_CHANGED, "account.own_identity_changed");
        assert_eq!(
            v,
            serde_json::json!({
                "type": ACCOUNT_OWN_IDENTITY_CHANGED,
                "account_id": account_id,
                "payload": {"own_identity_changed": true, "identity_replaced": true},
            })
        );
    }

    #[test]
    fn invite_added_frame_wire_shape() {
        let account_id = Uuid::new_v4();
        let invited_at = chrono::DateTime::parse_from_rfc3339("2026-08-14T12:00:00Z")
            .expect("ts")
            .with_timezone(&chrono::Utc);
        let v = decode(LiveFrame::InviteAdded(InviteAddedFrame {
            account_id,
            account_user_id: "@me:localhost".to_owned(),
            room_id: "!r:localhost".to_owned(),
            name: Some("Room".to_owned()),
            avatar_url: None,
            topic: None,
            canonical_alias: None,
            room_type: None,
            inviter_user_id: "@inviter:localhost".to_owned(),
            inviter_display_name: Some("Inviter".to_owned()),
            is_direct: true,
            encrypted: false,
            invited_at,
        }));
        assert_eq!(v["type"], "invite.added");
        assert_eq!(v["account_id"], account_id.to_string());
        assert_eq!(v["payload"]["room_id"], "!r:localhost");
        assert_eq!(v["payload"]["inviter_user_id"], "@inviter:localhost");
        assert_eq!(v["payload"]["is_direct"], true);
        assert_eq!(v["payload"]["encrypted"], false);
        assert_eq!(v["payload"]["invited_at"], "2026-08-14T12:00:00+00:00");
    }

    /// ADR 0143 section 3: the payload is the send's status, with only the
    /// fields its state carries.
    #[test]
    fn media_send_updated_frame_wire_shape() {
        use axon_core::media_attempt::{MediaSendPhase, MediaSendStatus};
        let account_id = Uuid::new_v4();
        let send_id = Uuid::new_v4();
        let status = |state, event_id: Option<&str>, error_code: Option<&str>| MediaSendStatus {
            account_id,
            room_id: "!r:localhost".to_owned(),
            send_id,
            txn_id: "t1".to_owned(),
            attempt: 2,
            revision: 7,
            state,
            event_id: event_id.map(str::to_owned),
            error_code: error_code.map(str::to_owned),
            retry_allowed: true,
            reconciliation_open: true,
        };
        let v = decode(LiveFrame::MediaSendUpdated(status(
            MediaSendPhase::Sent,
            Some("$e"),
            None,
        )));
        assert_eq!(
            v,
            serde_json::json!({
                "type": "media_send.updated",
                "account_id": account_id,
                "payload": {
                    "send_id": send_id,
                    "txn_id": "t1",
                    "room_id": "!r:localhost",
                    "attempt": 2,
                    "revision": 7,
                    "state": "sent",
                    "event_id": "$e",
                },
            })
        );
        let failed = decode(LiveFrame::MediaSendUpdated(status(
            MediaSendPhase::Failed,
            None,
            Some("upstream_error"),
        )));
        assert_eq!(
            failed["payload"]["error"],
            serde_json::json!({"code": "upstream_error", "retry_allowed": true})
        );
        assert!(failed["payload"].get("reconciliation_open").is_none());
        let unknown = decode(LiveFrame::MediaSendUpdated(status(
            MediaSendPhase::OutcomeUnknown,
            None,
            None,
        )));
        assert_eq!(unknown["payload"]["state"], "outcome_unknown");
        assert_eq!(unknown["payload"]["reconciliation_open"], true);
        assert!(unknown["payload"].get("error").is_none());
        let queued = decode(LiveFrame::MediaSendUpdated(status(
            MediaSendPhase::Queued,
            None,
            None,
        )));
        let mut keys: Vec<_> = queued["payload"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            ["attempt", "revision", "room_id", "send_id", "state", "txn_id"]
        );
    }

    #[test]
    fn invite_removed_frame_wire_shape() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::InviteRemoved(InviteRemovedFrame {
            account_id,
            room_id: "!r:localhost".to_owned(),
        }));
        assert_eq!(v["type"], "invite.removed");
        assert_eq!(v["account_id"], account_id.to_string());
        assert_eq!(v["payload"]["room_id"], "!r:localhost");
    }

    #[test]
    fn account_data_changed_frame_omits_room_id_when_global() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::AccountDataChanged(AccountDataFrame {
            account_id,
            room_id: None,
            event_type: "m.direct".to_owned(),
            content: serde_json::json!({ "@bob:localhost": ["!dm:localhost"] }),
        }));
        assert_eq!(v["type"], "account_data.changed");
        assert_eq!(v["account_id"], account_id.to_string());
        assert!(v["payload"].get("room_id").is_none());
        assert_eq!(v["payload"]["event_type"], "m.direct");
        assert_eq!(
            v["payload"]["content"]["@bob:localhost"][0],
            "!dm:localhost"
        );
    }

    #[test]
    fn account_data_changed_frame_includes_room_id_for_m_tag() {
        let account_id = Uuid::new_v4();
        let v = decode(LiveFrame::AccountDataChanged(AccountDataFrame {
            account_id,
            room_id: Some("!r:localhost".to_owned()),
            event_type: "m.tag".to_owned(),
            content: serde_json::json!({ "tags": { "m.favourite": { "order": 0.25 } } }),
        }));
        assert_eq!(v["payload"]["room_id"], "!r:localhost");
        assert_eq!(v["payload"]["event_type"], "m.tag");
        assert_eq!(
            v["payload"]["content"]["tags"]["m.favourite"]["order"],
            0.25
        );
    }

    #[test]
    fn preferences_changed_frame_uses_nil_account_id() {
        let device_id = Uuid::new_v4();
        let v = decode(LiveFrame::PreferencesChanged(PreferencesFrame {
            key: "space_order".to_owned(),
            value: serde_json::json!({ "spaces": [] }),
            device_id,
        }));
        assert_eq!(v["type"], "preferences.changed");
        assert_eq!(v["account_id"], Uuid::nil().to_string());
        assert_eq!(v["payload"]["key"], "space_order");
        assert_eq!(v["payload"]["value"]["spaces"], serde_json::json!([]));
        assert_eq!(v["payload"]["device_id"], device_id.to_string());
    }
}
