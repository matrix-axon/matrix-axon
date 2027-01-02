//! Composition-root adapter: binds `axon-sync`'s concrete [`SdkGateway`] to
//! `axon-api`'s [`MessageSender`], [`EphemeralSender`], [`MembershipSender`],
//! [`RoomEntrySender`], [`RoomSettingsSender`], [`ImagePackSender`], [`PowerLevelsSender`],
//! [`NotificationSettingsSender`], and [`AccountActionsSender`] ports.
//!
//! `axon-api` and `axon-sync` never depend on each other; this binary is the one
//! place that knows both, so the adapter lives here. It delegates each call to
//! the SDK gateway and maps the sync-layer [`GatewayError`] onto the API-layer
//! [`SendError`] — a mechanical 1:1 translation, the small cost of keeping the
//! two crates decoupled.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use async_trait::async_trait;
use axon_api::{
    AccountActionsSender, EphemeralSender, Formatted, ImagePackSender, LeaveOutcome,
    MediaAttachment, MembershipSender, MessageSender, NotificationSettingsSender,
    PowerLevelsSender, Relation, RoomEntrySender, RoomSettingsSender, SendError,
};
use axon_core::image_pack::edit::{NewPack, PackEdit, PackPermissions, PackUpload, WrittenPack};
use axon_core::{
    AccountNotificationSettings, AccountNotificationSettingsChange, CreateRoomRequest,
    MatrixProfile, MediaSend, PowerLevelChanges, PublicRoomsPage, PublicRoomsQuery,
    ResolvedPowerLevels, RoomNotificationSetting, RoomNotificationState,
};
use axon_sync::{GatewayError, GatewayLeaveOutcome, InteractiveCall, MediaSendBounds, SdkGateway};
use uuid::Uuid;

/// Wraps the sync engine's gateway so it satisfies the API's `MessageSender`
/// port. The orphan rule requires a local newtype to carry the impl.
pub struct GatewayAdapter {
    gateway: SdkGateway,
    /// Per-call timeout for `send`/`edit`/`redact`/`react` (ADR 0030 decision
    /// #4, issue #241) — see [`MessageSender`]'s impl below.
    send_mutation_timeout: Duration,
    upstream_upload_timeout: Duration,
    /// Read receipts are durable state, so they get longer than typing
    /// notices, which expire on their own (issue #627).
    read_receipt_timeout: Duration,
    typing_timeout: Duration,
    membership_mutation_timeout: Duration,
    /// Also bounds `leave` and `forget`: leaving a large room needs state
    /// resolution, just as joining one needs federation (ADR 0121 decision 5).
    room_entry_timeout: Duration,
}

/// The most a leave waits, once the homeserver has accepted it, to store a
/// departure that sync will not report (ADR 0037, amended). It gets less when
/// the leave has used up more of its own timeout: see [`leave_then_record`].
const RECORD_DEPARTURE_TIMEOUT: Duration = Duration::from_secs(5);

/// Every timeout [`GatewayAdapter`] applies, one per kind of call.
pub struct GatewayTimeouts {
    pub send_mutation: Duration,
    pub upstream_upload: Duration,
    pub read_receipt: Duration,
    pub typing: Duration,
    pub membership_mutation: Duration,
    pub room_entry: Duration,
}

impl GatewayAdapter {
    pub fn new(gateway: SdkGateway, timeouts: GatewayTimeouts) -> Self {
        Self {
            gateway,
            send_mutation_timeout: timeouts.send_mutation,
            upstream_upload_timeout: timeouts.upstream_upload,
            read_receipt_timeout: timeouts.read_receipt,
            typing_timeout: timeouts.typing,
            membership_mutation_timeout: timeouts.membership_mutation,
            room_entry_timeout: timeouts.room_entry,
        }
    }

    /// Runs one outbound call through [`run_bounded`], reporting how it ended
    /// to `account_id`'s homeserver gate (ADR 0122 decision 1): a user is
    /// waiting on every call here, so a homeserver that stops answering, or
    /// fails under load, slows axon's background requests first. Every
    /// outbound call in this adapter goes through it.
    ///
    /// Not an `async fn`: returning [`run_bounded`]'s future directly keeps
    /// each call's future one level shallower, which the larger gateway calls
    /// need to stay inside the compiler's layout depth limit.
    fn bounded<'a, T: 'a>(
        &self,
        account_id: Uuid,
        timeout: Duration,
        verb: &'a str,
        fut: impl Future<Output = Result<T, GatewayError>> + 'a,
    ) -> impl Future<Output = Result<T, SendError>> + 'a {
        run_bounded(
            self.gateway.interactive_call(account_id),
            Some(timeout),
            verb,
            fut,
        )
    }

    /// [`bounded`](Self::bounded) under
    /// [`send_mutation_timeout`](Self::send_mutation_timeout). Used by the
    /// [`MessageSender`] methods below.
    fn with_mutation_timeout<'a, T: 'a>(
        &self,
        account_id: Uuid,
        verb: &'a str,
        fut: impl Future<Output = Result<T, GatewayError>> + 'a,
    ) -> impl Future<Output = Result<T, SendError>> + 'a {
        self.bounded(account_id, self.send_mutation_timeout, verb, fut)
    }

    /// [`bounded`](Self::bounded) under
    /// [`upstream_upload_timeout`](Self::upstream_upload_timeout), for the
    /// calls that upload bytes. Their timeout is not reported to the gate: it
    /// says as much about the file's size and axon's uplink as about the
    /// homeserver. A 5xx, 429 or transport error still is.
    fn with_upload_timeout<'a, T: 'a>(
        &self,
        account_id: Uuid,
        verb: &'a str,
        fut: impl Future<Output = Result<T, GatewayError>> + 'a,
    ) -> impl Future<Output = Result<T, SendError>> + 'a {
        run_bounded(
            self.gateway
                .interactive_call(account_id)
                .ignoring_timeouts(),
            Some(self.upstream_upload_timeout),
            verb,
            fut,
        )
    }

    /// [`with_upload_timeout`](Self::with_upload_timeout) for a send the
    /// gateway bounds itself under [`media_bounds`](Self::media_bounds). No
    /// outer timeout: one here would also run while the thumbnail uploads,
    /// and could cancel the send during the step that must never fail it
    /// (ADR 0142 section 6). The gateway bounds every step of the call,
    /// resolving the room included, so nothing here waits unbounded.
    fn with_media_bounds<'a, T: 'a>(
        &self,
        account_id: Uuid,
        verb: &'a str,
        fut: impl Future<Output = Result<T, GatewayError>> + 'a,
    ) -> impl Future<Output = Result<T, SendError>> + 'a {
        run_bounded(
            self.gateway
                .interactive_call(account_id)
                .ignoring_timeouts(),
            None,
            verb,
            fut,
        )
    }

    /// A media send's per-step bounds (ADR 0142 section 8, see
    /// [`MediaSendBounds`]): the upload timeout for the original's upload,
    /// the thumbnail upload's own 10 s, and the send-mutation timeout for the
    /// event, as a text send has. A text send with previews runs under the
    /// upload timeout alone.
    fn media_bounds(&self) -> MediaSendBounds {
        MediaSendBounds {
            upload: self.upstream_upload_timeout,
            thumbnail: MediaSendBounds::THUMBNAIL_UPLOAD,
            event: self.send_mutation_timeout,
        }
    }
}

/// Runs `fut` under `timeout`, finishes `call` with the result, reports a
/// timeout via [`timed_out`] and maps a gateway error via [`map_err`], so no
/// outbound call can report a timeout any other way. `None` is for a call the
/// gateway bounds itself, which reports running out as
/// [`GatewayError::Timeout`].
///
/// The SDK's own request timeout (30 s by default) can fire first. That is
/// reported in the same `<verb> timed out after Ns` form, with how long Axon
/// actually waited, so a client matching on the message (the web client's
/// join/knock hint) sees one shape. The SDK logs the failed request itself.
async fn run_bounded<T>(
    call: InteractiveCall,
    timeout: Option<Duration>,
    verb: &str,
    fut: impl Future<Output = Result<T, GatewayError>>,
) -> Result<T, SendError> {
    let started = tokio::time::Instant::now();
    let result = match timeout {
        Some(timeout) => tokio::time::timeout(timeout, fut).await,
        None => Ok(fut.await),
    };
    call.finish(&result);
    match result {
        Err(_) => Err(timed_out(
            verb,
            timeout.unwrap_or_else(|| started.elapsed()),
        )),
        Ok(Err(GatewayError::Timeout(_))) => Err(timed_out(verb, started.elapsed())),
        Ok(Err(GatewayError::SendRejected(error)))
            if matches!(*error, GatewayError::Timeout(_)) =>
        {
            Err(SendError::Rejected(Box::new(timed_out(
                verb,
                started.elapsed(),
            ))))
        }
        Ok(result) => result.map_err(map_err),
    }
}

/// Awaits `leave`, then `record` if sync will not report the departure.
/// `record` starts only after `leave` has its result, so running out of time
/// there cannot turn a leave that succeeded into a `504`. It is given what is
/// left of `timeout`, the bound `leave` already runs under, so the two together
/// still answer within the time clients wait for a leave.
async fn leave_then_record<F: Future<Output = ()>>(
    timeout: Duration,
    leave: impl Future<Output = Result<GatewayLeaveOutcome, SendError>>,
    record: impl FnOnce(Duration) -> F,
) -> Result<LeaveOutcome, SendError> {
    let started = tokio::time::Instant::now();
    Ok(match leave.await? {
        GatewayLeaveOutcome::Left => LeaveOutcome::Left,
        GatewayLeaveOutcome::LeftUnsynced => {
            let left = timeout.saturating_sub(started.elapsed());
            record(left.min(RECORD_DEPARTURE_TIMEOUT)).await;
            LeaveOutcome::Left
        }
        GatewayLeaveOutcome::Gone => LeaveOutcome::Gone,
        GatewayLeaveOutcome::Unconfirmed => LeaveOutcome::Unconfirmed,
    })
}

/// The [`SendError::Timeout`] (a `504`) an outbound call reports when it hits
/// its timeout before the homeserver answers (ADR 0121 decision 5, extending
/// ADR 0030 decision #4 beyond sends). Dropping the SDK call ends Axon's wait,
/// not the homeserver's work, so the call may still take effect; a `502` is
/// kept for a homeserver that answered with an error.
fn timed_out(verb: &str, timeout: Duration) -> SendError {
    SendError::Timeout(format!("{verb} timed out after {}s", timeout.as_secs()))
}

/// Map a sync-layer gateway error onto the API-layer send error (and thus an
/// HTTP status): unknown account / room → not found, a failed connect →
/// unavailable, bad input → invalid, a homeserver failure → upstream.
fn map_err(err: GatewayError) -> SendError {
    match err {
        GatewayError::SendRejected(error) => SendError::Rejected(Box::new(map_err(*error))),
        GatewayError::SendRateLimited(delay) => SendError::RateLimited(delay.map(|delay| {
            let seconds = delay
                .as_secs()
                .saturating_add(u64::from(delay.subsec_nanos() != 0));
            u32::try_from(seconds).unwrap_or(u32::MAX)
        })),
        GatewayError::EventTooLarge => SendError::EventTooLarge,
        GatewayError::PreviewsChanged => SendError::PreviewsChanged,
        GatewayError::PushRulesChanged => SendError::PushRulesChanged,
        GatewayError::UnknownAccount(id) => SendError::NotFound(format!("no such account: {id}")),
        GatewayError::AccountNotActive(id) => {
            SendError::Forbidden(format!("account not active: {id}"))
        }
        GatewayError::RoomNotFound(room) => SendError::NotFound(format!("room not found: {room}")),
        GatewayError::ImagePackNotFound(room) => {
            SendError::NotFound(format!("no such image pack in room {room}"))
        }
        GatewayError::ImagePack(err) => SendError::ImagePack(err),
        GatewayError::NoEvents(_) => SendError::NoEvents,
        GatewayError::Internal(msg) => SendError::Internal(msg),
        GatewayError::MediaNotFound(media) => {
            SendError::NotFound(format!("media not found: {media}"))
        }
        GatewayError::Forbidden(msg) => SendError::Forbidden(msg),
        GatewayError::NotConnected(msg) => SendError::Unavailable(msg),
        GatewayError::Invalid(msg) => SendError::Invalid(msg),
        GatewayError::Upstream(msg)
        | GatewayError::Overloaded(msg)
        | GatewayError::UploadTooLarge(msg) => SendError::Upstream(msg),
        GatewayError::Timeout(msg) => SendError::Timeout(msg),
        GatewayError::TrustRefused(refusal) => SendError::TrustRefused(refusal),
        // Unreachable on this path: mutations upload attachments, they never
        // download and decrypt one, so only the media proxy can produce this.
        // Folded onto `Upstream` rather than asserted away, so a future caller
        // that does reach it degrades to the previous behaviour instead of
        // panicking in production.
        GatewayError::Undecryptable(msg) => SendError::Upstream(msg),
    }
}

#[async_trait]
impl MessageSender for GatewayAdapter {
    async fn send_with_previews(
        &self,
        account_id: Uuid,
        room_id: &str,
        message: axon_core::link_preview::PreviewSend<'_>,
        attachment: Option<MediaSend>,
        txn_id: Option<&str>,
    ) -> Result<String, SendError> {
        self.with_media_bounds(
            account_id,
            "preview send",
            self.gateway.send_with_previews(
                account_id,
                room_id,
                message,
                attachment,
                txn_id,
                self.media_bounds(),
            ),
        )
        .await
    }
    async fn send_message(
        &self,
        account_id: Uuid,
        room_id: &str,
        body: &str,
        formatted: Option<Formatted<'_>>,
        relation: Relation<'_>,
        matrix_txn: Option<&str>,
    ) -> Result<String, SendError> {
        run_bounded(
            self.gateway.interactive_call(account_id),
            matrix_txn.is_none().then_some(self.send_mutation_timeout),
            "send",
            self.gateway.send_message(
                account_id,
                room_id,
                body,
                formatted,
                relation,
                matrix_txn.map(|txn| (txn, self.send_mutation_timeout)),
            ),
        )
        .await
    }

    async fn send_sticker(
        &self,
        account_id: Uuid,
        room_id: &str,
        sticker: &axon_core::image_pack::Sticker,
        relation: Relation<'_>,
        matrix_txn: Option<&str>,
    ) -> Result<String, SendError> {
        run_bounded(
            self.gateway.interactive_call(account_id),
            matrix_txn.is_none().then_some(self.send_mutation_timeout),
            "sticker send",
            self.gateway.send_sticker(
                account_id,
                room_id,
                sticker,
                relation,
                matrix_txn.map(|txn| (txn, self.send_mutation_timeout)),
            ),
        )
        .await
    }

    async fn send_poll_event(
        &self,
        account_id: Uuid,
        room_id: &str,
        event: axon_core::poll::Outgoing<'_>,
        matrix_txn: Option<&str>,
    ) -> Result<String, SendError> {
        run_bounded(
            self.gateway.interactive_call(account_id),
            matrix_txn.is_none().then_some(self.send_mutation_timeout),
            "poll send",
            self.gateway.send_poll_event(
                account_id,
                room_id,
                event,
                matrix_txn.map(|txn| (txn, self.send_mutation_timeout)),
            ),
        )
        .await
    }

    async fn send_media(
        &self,
        account_id: Uuid,
        room_id: &str,
        attachment: MediaSend,
        caption: Option<&str>,
        formatted: Option<Formatted<'_>>,
        relation: Relation<'_>,
        txn_id: Option<&str>,
    ) -> Result<String, SendError> {
        self.with_media_bounds(
            account_id,
            "media send",
            self.gateway.send_media(
                account_id,
                room_id,
                attachment,
                caption,
                formatted,
                relation,
                txn_id,
                self.media_bounds(),
            ),
        )
        .await
    }

    /// No outer timeout and no interactive-call report: the attempt runs in
    /// the background with nobody waiting, and the gateway bounds each of
    /// its steps itself (ADR 0143 section 5).
    async fn send_media_attempt(
        &self,
        account_id: Uuid,
        room_id: &str,
        attempt: axon_core::media_attempt::MediaAttempt<'_>,
        ledger: std::sync::Arc<dyn axon_core::media_attempt::MediaSendLedger>,
    ) -> axon_core::media_attempt::MediaAttemptOutcome {
        self.gateway
            .send_media_attempt(account_id, room_id, attempt, ledger, self.media_bounds())
            .await
    }

    async fn edit(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
        edit: axon_core::edit_preview::PreviewEdit<'_>,
    ) -> Result<String, SendError> {
        // An edit that sets its previews is bounded like a preview send, which
        // is how a client sizes its own deadline for it: by whether the request
        // carries `url_previews`, not by whether it uploads, exactly as
        // `send_with_previews` is. Carry-forward reads nothing from the
        // network, so an edit that omits the field keeps the mutation bound.
        if edit.previews.is_some() {
            return self
                .with_upload_timeout(
                    account_id,
                    "preview edit",
                    self.gateway.edit(account_id, room_id, event_id, edit),
                )
                .await;
        }
        self.with_mutation_timeout(
            account_id,
            "edit",
            self.gateway.edit(account_id, room_id, event_id, edit),
        )
        .await
    }

    async fn redact(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
        reason: Option<&str>,
    ) -> Result<String, SendError> {
        self.with_mutation_timeout(
            account_id,
            "redact",
            self.gateway.redact(account_id, room_id, event_id, reason),
        )
        .await
    }

    async fn react(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
        key: &str,
    ) -> Result<String, SendError> {
        self.with_mutation_timeout(
            account_id,
            "react",
            self.gateway.react(account_id, room_id, event_id, key),
        )
        .await
    }

    async fn react_with_shortcode(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
        key: &str,
        shortcode: Option<&str>,
    ) -> Result<String, SendError> {
        self.with_mutation_timeout(
            account_id,
            "react",
            self.gateway
                .react_with_shortcode(account_id, room_id, event_id, key, shortcode),
        )
        .await
    }
}

#[async_trait]
impl EphemeralSender for GatewayAdapter {
    async fn send_read_receipt(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
    ) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.read_receipt_timeout,
            "read receipt",
            self.gateway
                .send_read_receipt(account_id, room_id, event_id),
        )
        .await
    }

    async fn mark_room_read(
        &self,
        account_id: Uuid,
        room_id: &str,
        time_left: Duration,
    ) -> Result<String, SendError> {
        self.bounded(
            account_id,
            self.read_receipt_timeout.min(time_left),
            "mark room read",
            self.gateway.mark_room_read(account_id, room_id),
        )
        .await
    }

    async fn send_typing_notice(
        &self,
        account_id: Uuid,
        room_id: &str,
        typing: bool,
    ) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.typing_timeout,
            "typing notice",
            self.gateway.send_typing_notice(account_id, room_id, typing),
        )
        .await
    }
}

#[async_trait]
impl MembershipSender for GatewayAdapter {
    async fn leave(&self, account_id: Uuid, room_id: &str) -> Result<LeaveOutcome, SendError> {
        let leave = self.bounded(
            account_id,
            self.room_entry_timeout,
            "leave",
            self.gateway.leave(account_id, room_id),
        );
        leave_then_record(self.room_entry_timeout, leave, |timeout| async move {
            // Not `bounded`: a timeout here says as much about how long the
            // leave took, and about Axon's store, as about the homeserver, so
            // it is not reported to the gate.
            let recorded = run_bounded(
                self.gateway
                    .interactive_call(account_id)
                    .ignoring_timeouts(),
                Some(timeout),
                "recording the departure",
                self.gateway.record_unsynced_departure(account_id, room_id),
            )
            .await;
            if let Err(err) = recorded {
                tracing::warn!(
                    %account_id, %room_id, error = ?err,
                    "leave: succeeded, but the departure could not be stored; \
                     the room may stay listed"
                );
            }
        })
        .await
    }

    async fn forget(&self, account_id: Uuid, room_id: &str) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.room_entry_timeout,
            "forget",
            self.gateway.forget(account_id, room_id),
        )
        .await
    }

    async fn invite(
        &self,
        account_id: Uuid,
        room_id: &str,
        user_id: &str,
    ) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "invite",
            self.gateway.invite(account_id, room_id, user_id),
        )
        .await
    }

    async fn kick(
        &self,
        account_id: Uuid,
        room_id: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "kick",
            self.gateway.kick(account_id, room_id, user_id, reason),
        )
        .await
    }

    async fn ban(
        &self,
        account_id: Uuid,
        room_id: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "ban",
            self.gateway.ban(account_id, room_id, user_id, reason),
        )
        .await
    }

    async fn unban(
        &self,
        account_id: Uuid,
        room_id: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "unban",
            self.gateway.unban(account_id, room_id, user_id, reason),
        )
        .await
    }
}

#[async_trait]
impl RoomEntrySender for GatewayAdapter {
    async fn join(
        &self,
        account_id: Uuid,
        room_id_or_alias: &str,
        server_names: &[String],
    ) -> Result<String, SendError> {
        self.bounded(
            account_id,
            self.room_entry_timeout,
            "join",
            self.gateway
                .join(account_id, room_id_or_alias, server_names),
        )
        .await
    }

    async fn knock(
        &self,
        account_id: Uuid,
        room_id_or_alias: &str,
        reason: Option<&str>,
        server_names: &[String],
    ) -> Result<String, SendError> {
        self.bounded(
            account_id,
            self.room_entry_timeout,
            "knock",
            self.gateway
                .knock(account_id, room_id_or_alias, reason, server_names),
        )
        .await
    }

    async fn create_room(
        &self,
        account_id: Uuid,
        request: CreateRoomRequest,
    ) -> Result<String, SendError> {
        self.bounded(
            account_id,
            self.room_entry_timeout,
            "create_room",
            self.gateway.create_room(account_id, request),
        )
        .await
    }

    async fn create_dm(&self, account_id: Uuid, user_id: &str) -> Result<String, SendError> {
        self.bounded(
            account_id,
            self.room_entry_timeout,
            "create_dm",
            self.gateway.create_dm(account_id, user_id),
        )
        .await
    }
}

#[async_trait]
impl RoomSettingsSender for GatewayAdapter {
    async fn set_name(&self, account_id: Uuid, room_id: &str, name: &str) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "set_name",
            self.gateway.set_name(account_id, room_id, name),
        )
        .await
    }

    async fn set_topic(
        &self,
        account_id: Uuid,
        room_id: &str,
        topic: &str,
    ) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "set_topic",
            self.gateway.set_topic(account_id, room_id, topic),
        )
        .await
    }

    async fn set_avatar(
        &self,
        account_id: Uuid,
        room_id: &str,
        attachment: MediaAttachment,
    ) -> Result<(), SendError> {
        // Reuses the media-upload timeout (not `membership_mutation_timeout`)
        // since this call, unlike the other five, does a real upload to the
        // homeserver — the same reason `send_media` uses it.
        self.with_upload_timeout(
            account_id,
            "set_avatar",
            self.gateway.set_avatar(account_id, room_id, attachment),
        )
        .await
    }

    async fn remove_avatar(&self, account_id: Uuid, room_id: &str) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "remove_avatar",
            self.gateway.remove_avatar(account_id, room_id),
        )
        .await
    }

    async fn set_tag(
        &self,
        account_id: Uuid,
        room_id: &str,
        tag: &str,
        order: Option<f64>,
    ) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "set_tag",
            self.gateway.set_tag(account_id, room_id, tag, order),
        )
        .await
    }

    async fn remove_tag(
        &self,
        account_id: Uuid,
        room_id: &str,
        tag: &str,
    ) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "remove_tag",
            self.gateway.remove_tag(account_id, room_id, tag),
        )
        .await
    }

    async fn set_direct(
        &self,
        account_id: Uuid,
        room_id: &str,
        direct: bool,
    ) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "set_direct",
            self.gateway.set_direct(account_id, room_id, direct),
        )
        .await
    }
}

// A pack edit is two reads and up to two writes of room state, and a change to
// the enabled lists is the same for account data, so they share the
// membership-mutation bound (ADR 0121). Creating a pack can also create its
// room, so it has what joining one has.
#[async_trait]
impl ImagePackSender for GatewayAdapter {
    async fn create(&self, account_id: Uuid, pack: NewPack) -> Result<WrittenPack, SendError> {
        self.bounded(
            account_id,
            self.room_entry_timeout,
            "create_image_pack",
            self.gateway.create_image_pack(account_id, &pack),
        )
        .await
    }

    async fn edit(
        &self,
        account_id: Uuid,
        room_id: &str,
        state_key: &str,
        edit: PackEdit,
    ) -> Result<WrittenPack, SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "edit_image_pack",
            self.gateway
                .edit_image_pack(account_id, room_id, state_key, &edit),
        )
        .await
    }

    async fn delete(
        &self,
        account_id: Uuid,
        room_id: &str,
        state_key: &str,
    ) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "delete_image_pack",
            self.gateway
                .delete_image_pack(account_id, room_id, state_key),
        )
        .await
    }

    async fn set_enabled(
        &self,
        account_id: Uuid,
        room_id: &str,
        state_key: &str,
        enabled: bool,
    ) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "set_image_pack_enabled",
            self.gateway
                .set_image_pack_enabled(account_id, room_id, state_key, enabled),
        )
        .await
    }

    async fn upload_image(&self, account_id: Uuid, image: PackUpload) -> Result<String, SendError> {
        self.with_upload_timeout(
            account_id,
            "upload_pack_image",
            self.gateway.upload_pack_image(account_id, image),
        )
        .await
    }

    async fn permissions(
        &self,
        account_id: Uuid,
        room_ids: &[String],
    ) -> HashMap<String, PackPermissions> {
        tokio::time::timeout(
            self.membership_mutation_timeout,
            self.gateway.image_pack_permissions(account_id, room_ids),
        )
        .await
        .unwrap_or_default()
    }
}

#[async_trait]
impl PowerLevelsSender for GatewayAdapter {
    async fn set_power_levels(
        &self,
        account_id: Uuid,
        room_id: &str,
        changes: PowerLevelChanges,
    ) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "set_power_levels",
            self.gateway.set_power_levels(account_id, room_id, changes),
        )
        .await
    }

    async fn cached_power_levels(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Option<ResolvedPowerLevels> {
        tokio::time::timeout(
            self.membership_mutation_timeout,
            self.gateway.cached_power_levels(account_id, room_id),
        )
        .await
        .ok()
        .flatten()
    }

    async fn power_levels(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<ResolvedPowerLevels, SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "power_levels",
            self.gateway.power_levels(account_id, room_id),
        )
        .await
    }
}

// Push-rule reads and writes are local to the homeserver, like a room
// state write, so they share the membership-mutation bound (ADR 0121). The
// largest, a change to all four account defaults, is eight small requests.
#[async_trait]
impl NotificationSettingsSender for GatewayAdapter {
    async fn room_notification_mode(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<RoomNotificationState, SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "room_notification_mode",
            self.gateway.room_notification_mode(account_id, room_id),
        )
        .await
    }

    async fn set_room_notification_mode(
        &self,
        account_id: Uuid,
        room_id: &str,
        setting: RoomNotificationSetting,
    ) -> Result<RoomNotificationState, SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "set_room_notification_mode",
            self.gateway
                .set_room_notification_mode(account_id, room_id, setting),
        )
        .await
    }

    async fn notification_settings(
        &self,
        account_id: Uuid,
    ) -> Result<AccountNotificationSettings, SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "notification_settings",
            self.gateway.notification_settings(account_id),
        )
        .await
    }

    async fn set_notification_settings(
        &self,
        account_id: Uuid,
        change: AccountNotificationSettingsChange,
    ) -> Result<AccountNotificationSettings, SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "set_notification_settings",
            self.gateway.set_notification_settings(account_id, change),
        )
        .await
    }
}

#[async_trait]
impl AccountActionsSender for GatewayAdapter {
    async fn set_display_name(
        &self,
        account_id: Uuid,
        display_name: &str,
    ) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "set_display_name",
            self.gateway.set_display_name(account_id, display_name),
        )
        .await
    }

    async fn set_avatar(
        &self,
        account_id: Uuid,
        attachment: MediaAttachment,
    ) -> Result<(), SendError> {
        // Reuses the media-upload timeout (not `membership_mutation_timeout`)
        // since this call does a real upload to the homeserver — the same
        // reason `RoomSettingsSender::set_avatar` uses it.
        self.with_upload_timeout(
            account_id,
            "set_avatar",
            self.gateway.set_account_avatar(account_id, attachment),
        )
        .await
    }

    async fn remove_avatar(&self, account_id: Uuid) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "remove_avatar",
            self.gateway.remove_account_avatar(account_id),
        )
        .await
    }

    async fn user_profile(
        &self,
        account_id: Uuid,
        user_id: &str,
    ) -> Result<MatrixProfile, SendError> {
        // Reuses `room_entry_timeout` (not `membership_mutation_timeout`):
        // `user_id` may be any Matrix user, not just one local to this
        // account's homeserver, and the C-S spec has the homeserver proxy a
        // non-local profile lookup over federation — the same
        // federation-resolution risk `public_rooms` below is given the
        // longer budget for.
        self.bounded(
            account_id,
            self.room_entry_timeout,
            "user_profile",
            self.gateway.fetch_user_profile_of(account_id, user_id),
        )
        .await
    }

    async fn ignore_user(&self, account_id: Uuid, user_id: &str) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "ignore_user",
            self.gateway.ignore_user(account_id, user_id),
        )
        .await
    }

    async fn unignore_user(&self, account_id: Uuid, user_id: &str) -> Result<(), SendError> {
        self.bounded(
            account_id,
            self.membership_mutation_timeout,
            "unignore_user",
            self.gateway.unignore_user(account_id, user_id),
        )
        .await
    }

    async fn public_rooms(
        &self,
        account_id: Uuid,
        query: PublicRoomsQuery,
    ) -> Result<PublicRoomsPage, SendError> {
        // Reuses `room_entry_timeout` (not `membership_mutation_timeout`):
        // like join/knock, a directory search can involve federation
        // resolution — `query.server` explicitly lets a caller target
        // another homeserver's directory rather than a purely local read.
        self.bounded(
            account_id,
            self.room_entry_timeout,
            "public_rooms",
            self.gateway.public_rooms(account_id, query),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use axon_sync::HomeserverGates;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_call_the_homeserver_never_answers_is_a_504_naming_the_verb() {
        let result: Result<(), SendError> = run_bounded(
            InteractiveCall::default(),
            Some(Duration::from_secs(30)),
            "leave",
            std::future::pending(),
        )
        .await;
        match result {
            Err(SendError::Timeout(message)) => assert_eq!(message, "leave timed out after 30s"),
            other => panic!("expected a timeout, got {other:?}"),
        }
    }

    /// The homeserver accepts a leave and then never answers the membership
    /// read. The read runs out alone, so the leave is still a success, not a
    /// `504`, and the two together stay inside the leave's own timeout.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_departure_read_does_not_time_out_the_leave() {
        const TIMEOUT: Duration = Duration::from_secs(30);
        for (accepted_at, answered_at) in [(1, 6), (29, 30)] {
            let started = tokio::time::Instant::now();
            let leave = run_bounded(InteractiveCall::default(), Some(TIMEOUT), "leave", async {
                tokio::time::sleep(Duration::from_secs(accepted_at)).await;
                Ok(GatewayLeaveOutcome::LeftUnsynced)
            });
            let mut recorded = None;
            let slot = &mut recorded;
            let outcome = leave_then_record(TIMEOUT, leave, |timeout| async move {
                let result: Result<(), SendError> = run_bounded(
                    InteractiveCall::default(),
                    Some(timeout),
                    "recording the departure",
                    std::future::pending(),
                )
                .await;
                *slot = Some(result);
            })
            .await;
            assert!(matches!(outcome, Ok(LeaveOutcome::Left)), "{outcome:?}");
            assert!(
                matches!(recorded, Some(Err(SendError::Timeout(_)))),
                "{recorded:?}"
            );
            assert_eq!(started.elapsed().as_secs(), answered_at);
        }
    }

    /// Sync reports every other departure, and a failed leave is not one.
    #[tokio::test]
    async fn only_an_unsynced_leave_is_recorded() {
        for outcome in [
            Ok(GatewayLeaveOutcome::Left),
            Ok(GatewayLeaveOutcome::Gone),
            Ok(GatewayLeaveOutcome::Unconfirmed),
            Err(SendError::Timeout("leave timed out after 30s".to_owned())),
        ] {
            let label = format!("{outcome:?}");
            let mut recorded = false;
            let result = leave_then_record(Duration::from_secs(30), async { outcome }, |_| async {
                recorded = true;
            })
            .await;
            assert!(!recorded, "{label}");
            assert_eq!(result.is_err(), label.starts_with("Err"), "{label}");
        }
    }

    /// The SDK's own request timeout (30 s by default) fires inside a longer
    /// adapter deadline, so the sync layer's typed timeout must come out as a
    /// `504` as well.
    #[tokio::test(start_paused = true)]
    async fn an_sdk_timeout_inside_the_deadline_is_a_504_too() {
        let result: Result<(), SendError> = run_bounded(
            InteractiveCall::default(),
            Some(Duration::from_secs(45)),
            "leave",
            async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Err(GatewayError::Timeout("operation timed out".to_owned()))
            },
        )
        .await;
        match result {
            Err(SendError::Timeout(message)) => assert_eq!(message, "leave timed out after 30s"),
            other => panic!("expected a timeout, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_homeserver_error_inside_the_timeout_stays_a_502() {
        let result: Result<(), SendError> = run_bounded(
            InteractiveCall::default(),
            Some(Duration::from_secs(30)),
            "leave",
            async { Err(GatewayError::Upstream("M_UNKNOWN".to_owned())) },
        )
        .await;
        match result {
            Err(SendError::Upstream(message)) => assert_eq!(message, "M_UNKNOWN"),
            other => panic!("expected an upstream error, got {other:?}"),
        }
    }

    /// A user's call that times out, or that the homeserver fails under load,
    /// halves the homeserver's gate for axon's background requests (ADR 0122
    /// decision 1); the client still sees the same `504` or `502`.
    #[tokio::test(start_paused = true)]
    async fn a_timeout_or_an_overloaded_homeserver_feeds_the_gate() {
        let homeserver = url::Url::parse("http://hs.test").unwrap();

        let gates = HomeserverGates::default();
        let result: Result<(), SendError> = run_bounded(
            gates.interactive_call(&homeserver),
            Some(Duration::from_secs(30)),
            "leave",
            std::future::pending(),
        )
        .await;
        assert!(matches!(result, Err(SendError::Timeout(_))), "{result:?}");
        assert_eq!(gates.snapshot()[0].limit, 1);

        let gates = HomeserverGates::default();
        let result: Result<(), SendError> = run_bounded(
            gates.interactive_call(&homeserver),
            Some(Duration::from_secs(30)),
            "leave",
            async { Err(GatewayError::Overloaded("503".to_owned())) },
        )
        .await;
        assert!(matches!(result, Err(SendError::Upstream(_))), "{result:?}");
        assert_eq!(gates.snapshot()[0].limit, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_homeserver_answer_leaves_the_gate_alone() {
        let homeserver = url::Url::parse("http://hs.test").unwrap();
        let gates = HomeserverGates::default();
        let result: Result<(), SendError> = run_bounded(
            gates.interactive_call(&homeserver),
            Some(Duration::from_secs(30)),
            "leave",
            async { Err(GatewayError::Upstream("M_UNKNOWN".to_owned())) },
        )
        .await;
        assert!(matches!(result, Err(SendError::Upstream(_))), "{result:?}");
        assert_eq!(gates.snapshot()[0].limit, 2);
    }

    /// A failed local read is not `Unavailable`, which clients retry and whose
    /// text they are shown; an empty room is not a missing one.
    #[test]
    fn local_failures_keep_their_own_kind() {
        let internal = super::map_err(GatewayError::Internal("sql".to_owned()));
        assert!(matches!(internal, SendError::Internal(_)), "{internal:?}");
        let empty = super::map_err(GatewayError::NoEvents("!r:localhost".to_owned()));
        assert!(matches!(empty, SendError::NoEvents), "{empty:?}");
    }

    /// ADR 0136 decision 7: the refusal crosses the adapter intact, so the
    /// API answers its own 409 code instead of the generic 502.
    #[test]
    fn a_trust_refusal_keeps_its_code_across_the_adapter() {
        use axon_core::insecure_devices::SendTrustRefusal;
        let refusal = SendTrustRefusal::VerifiedUserChangedIdentity(vec!["@amy:localhost".into()]);
        match super::map_err(GatewayError::TrustRefused(refusal.clone())) {
            SendError::TrustRefused(mapped) => assert_eq!(mapped, refusal),
            other => panic!("expected a trust refusal, got {other:?}"),
        }
    }
}
