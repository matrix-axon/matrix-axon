//! Prepare sends from current registration state and apply provider outcomes.
//!
//! Follow [the transport's logging rules](super::direct) here too. Keep provider
//! URLs, device tokens, authorization headers, and payloads out of delivery logs.

use std::time::Duration;

use axon_core::PushMaterial;
use axon_store::{PushTarget, Store};
use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::direct::{ApnsHeaders, ApnsTarget, DirectTransport, ProviderOutcome, Subject};
use super::message::{at_localpart, PushMessage};
use super::payload;

const LIVENESS_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct Delivery {
    store: Store,
    direct: DirectTransport,
}

impl Delivery {
    pub(super) fn new(store: Store, material: PushMaterial) -> Self {
        Self {
            store,
            direct: DirectTransport::new(material),
        }
    }

    /// Send one alert. The snapshot token is used only when the liveness read fails.
    ///
    /// `banner` is shared by every device receiving this message, so the name
    /// lookup runs once.
    pub(crate) async fn deliver(
        &self,
        snapshot: &PushTarget,
        account_id: Uuid,
        room_id: &str,
        message: &PushMessage,
        banner: &SharedBanner,
        cancel: &CancellationToken,
    ) {
        if cancel.is_cancelled() {
            return;
        }
        let target = match self.resolve_target(snapshot).await {
            Some(target) => target,
            None => return,
        };
        if cancel.is_cancelled() {
            return;
        }
        let (room_name, sender_display) = banner.resolve(&self.store).await;
        let badge = if target.provider == "apns" && target.badge {
            banner.badge_total(&self.store).await
        } else {
            None
        };
        let account = account_id.to_string();
        let Some((body, collapse)) = payload::fit_outbound(&payload::OutboundRequest {
            provider: &target.provider,
            disclosure: &target.disclosure,
            room_name: room_name.as_deref(),
            sender_display: &sender_display,
            account_id: &account,
            room_id,
            message,
            fcm_token: &target.token,
            badge,
        }) else {
            tracing::warn!(
                registration_id = %target.id,
                %account_id,
                room_id,
                event_id = %message.event_id,
                "push payload exceeded 4096 bytes; wake dropped"
            );
            // The alert suppressed this observation's badge-only push, so
            // the total it would have carried goes out on its own (ADR 0129).
            if let Some(total) = badge {
                self.send_badge(&target, total).await;
            }
            return;
        };
        let subject = Subject::Room {
            account_id,
            room_id,
        };
        let outcome = match target.provider.as_str() {
            "apns" => {
                let headers = ApnsHeaders::Alert {
                    collapse: &collapse,
                };
                self.direct
                    .send_configured_apns(ApnsTarget::from(&target), subject, headers, body)
                    .await
            }
            "fcm" => {
                self.direct
                    .send_configured_fcm(target.id, subject, body)
                    .await
            }
            other => {
                tracing::warn!(
                    registration_id = %target.id,
                    provider = other,
                    "push registration has an unknown provider"
                );
                return;
            }
        };
        self.apply_outcome(target.id, target.updated_at, outcome)
            .await;
    }

    /// Send the instance unread total as a badge-only APNs push (ADR 0129).
    ///
    /// The total is read here, after the liveness check, so a burst that
    /// coalesced into this one send carries the newest number. A registration
    /// that has since turned the badge off, or that is not APNs, sends nothing.
    /// A failed or slow total read skips the push: a guessed number is worse
    /// than the one already on the icon.
    pub(crate) async fn deliver_badge(&self, snapshot: &PushTarget, cancel: &CancellationToken) {
        if cancel.is_cancelled() {
            return;
        }
        let Some(target) = self.resolve_target(snapshot).await else {
            return;
        };
        if target.provider != "apns" || !target.badge {
            tracing::debug!(
                registration_id = %target.id,
                "push badge skipped; the registration no longer wants a badge"
            );
            return;
        }
        if cancel.is_cancelled() {
            return;
        }
        let Some(total) = read_badge_total(&self.store).await else {
            return;
        };
        self.send_badge(&target, total).await;
    }

    /// Send `{"aps":{"badge":N}}` to an APNs registration.
    async fn send_badge(&self, target: &PushTarget, total: u64) {
        let outcome = self
            .direct
            .send_configured_apns(
                target.into(),
                Subject::Badge { total },
                ApnsHeaders::Badge,
                payload::apns_badge_body(total),
            )
            .await;
        self.apply_outcome(target.id, target.updated_at, outcome)
            .await;
    }

    /// Tell an Android device that a room was read, so it cancels that room's
    /// notification (ADR 0129). APNs registrations send nothing.
    pub(crate) async fn deliver_room_read(
        &self,
        snapshot: &PushTarget,
        account_id: Uuid,
        room_id: &str,
        cancel: &CancellationToken,
    ) {
        if cancel.is_cancelled() {
            return;
        }
        let Some(target) = self.resolve_target(snapshot).await else {
            return;
        };
        if target.provider != "fcm" {
            return;
        }
        if cancel.is_cancelled() {
            return;
        }
        let collapse = payload::collapse_id(room_id);
        let body =
            payload::fcm_room_read_body(&target.token, &account_id.to_string(), room_id, &collapse);
        let outcome = self
            .direct
            .send_configured_fcm(
                target.id,
                Subject::Room {
                    account_id,
                    room_id,
                },
                body,
            )
            .await;
        self.apply_outcome(target.id, target.updated_at, outcome)
            .await;
    }

    async fn resolve_target(&self, snapshot: &PushTarget) -> Option<PushTarget> {
        match tokio::time::timeout(LIVENESS_TIMEOUT, self.store.push_send_check(snapshot.id)).await
        {
            Ok(Ok(Some(check))) if !check.session_live => {
                self.delete_registration(snapshot.id, "session not live")
                    .await;
                None
            }
            Ok(Ok(Some(check))) => Some(check.target),
            Ok(Ok(None)) => None,
            Ok(Err(err)) => {
                tracing::warn!(
                    registration_id = %snapshot.id,
                    error = %err,
                    "push liveness check failed; sending"
                );
                Some(snapshot.clone())
            }
            Err(_) => {
                tracing::warn!(
                    registration_id = %snapshot.id,
                    "push liveness check timed out; sending"
                );
                Some(snapshot.clone())
            }
        }
    }

    async fn apply_outcome(&self, id: Uuid, updated_at: DateTime<Utc>, outcome: ProviderOutcome) {
        if should_remove_registration(outcome, updated_at) {
            self.delete_registration(id, "provider rejected the device token")
                .await;
        }
    }

    async fn delete_registration(&self, id: Uuid, why: &'static str) {
        match self.store.delete_push_registration_id(id).await {
            Ok(_) => tracing::info!(registration_id = %id, why, "push registration deleted"),
            Err(err) => tracing::warn!(
                registration_id = %id,
                error = %err,
                "failed to delete push registration"
            ),
        }
    }
}

impl<'a> From<&'a PushTarget> for ApnsTarget<'a> {
    fn from(target: &'a PushTarget) -> Self {
        Self {
            id: target.id,
            token: &target.token,
            environment: target.environment.as_deref(),
        }
    }
}

fn should_remove_registration(outcome: ProviderOutcome, updated_at: DateTime<Utc>) -> bool {
    match outcome {
        ProviderOutcome::InvalidToken => true,
        ProviderOutcome::ApnsUnregistered { timestamp_ms } => {
            timestamp_ms.is_some_and(|timestamp| timestamp > updated_at.timestamp_millis())
        }
        ProviderOutcome::Sent | ProviderOutcome::Failed => false,
    }
}

/// The instance unread total, or `None` when it cannot be read in time.
///
/// Bounded like the liveness check. The caller skips the badge on `None`.
async fn read_badge_total(store: &Store) -> Option<u64> {
    match tokio::time::timeout(LIVENESS_TIMEOUT, store.unread_badge_total()).await {
        Ok(Ok(total)) => Some(total),
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "push badge total unavailable; badge skipped");
            None
        }
        Err(_) => {
            tracing::warn!("push badge total timed out; badge skipped");
            None
        }
    }
}

/// One name lookup, and one badge total read, shared by every device that
/// receives the same message.
pub(crate) struct SharedBanner {
    account_id: Uuid,
    room_id: String,
    sender: String,
    once: tokio::sync::OnceCell<(Option<String>, String)>,
    badge: tokio::sync::OnceCell<u64>,
}

impl SharedBanner {
    pub(crate) fn new(account_id: Uuid, room_id: &str, sender: &str) -> Self {
        Self {
            account_id,
            room_id: room_id.to_owned(),
            sender: sender.to_owned(),
            once: tokio::sync::OnceCell::new(),
            badge: tokio::sync::OnceCell::new(),
        }
    }

    async fn resolve(&self, store: &Store) -> (Option<String>, String) {
        self.once
            .get_or_init(|| banner_names(store, self.account_id, &self.room_id, &self.sender))
            .await
            .clone()
    }

    /// The unread total for this alert's `aps.badge`. Read by the first
    /// badge-enabled device to need it. A failed read leaves the badge off
    /// that device's alert, which still sends, and is not kept: the next
    /// device reads again.
    async fn badge_total(&self, store: &Store) -> Option<u64> {
        keep_success(&self.badge, || read_badge_total(store)).await
    }
}

/// `cell`'s value, or `read`'s if the cell is empty. Only a `Some` is kept,
/// so a failed read is retried by the next caller.
async fn keep_success<F, Fut>(cell: &tokio::sync::OnceCell<u64>, read: F) -> Option<u64>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<u64>>,
{
    cell.get_or_try_init(|| async { read().await.ok_or(()) })
        .await
        .ok()
        .copied()
}

/// Names for the banner. A failed or blank read uses the fallback and still sends.
async fn banner_names(
    store: &Store,
    account_id: Uuid,
    room_id: &str,
    sender: &str,
) -> (Option<String>, String) {
    let (room_name, member_name) = tokio::join!(
        tokio::time::timeout(
            LIVENESS_TIMEOUT,
            store.room_display_name(account_id, room_id)
        ),
        tokio::time::timeout(
            LIVENESS_TIMEOUT,
            store.member_display_name(account_id, room_id, sender)
        ),
    );
    let room_name = match room_name {
        Ok(Ok(name)) => name,
        Ok(Err(err)) => {
            tracing::debug!(%account_id, room_id, error = %err, "push room name unavailable");
            None
        }
        Err(_) => None,
    };
    let sender_display = match member_name {
        Ok(Ok(Some(name))) => name,
        Ok(Err(err)) => {
            tracing::debug!(%account_id, room_id, error = %err, "push sender name unavailable");
            at_localpart(sender)
        }
        _ => at_localpart(sender),
    };
    (room_name, sender_display)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::test_fixtures::response_fixtures;

    #[test]
    fn registration_cleanup_matches_the_gateway_fixtures() {
        for fixture in response_fixtures() {
            let updated_at =
                DateTime::from_timestamp_millis(fixture.registration_updated_ms.unwrap_or(1000))
                    .unwrap();
            assert_eq!(
                should_remove_registration(fixture.expected_outcome(), updated_at),
                fixture.delete_registration,
                "{}",
                fixture.name
            );
        }
    }

    #[tokio::test]
    async fn a_failed_badge_total_is_retried_and_a_read_one_is_kept() {
        let cell = tokio::sync::OnceCell::new();
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let read = |result: Option<u64>| {
            let reads = &reads;
            move || async move {
                reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                result
            }
        };

        assert_eq!(keep_success(&cell, read(None)).await, None);
        assert_eq!(keep_success(&cell, read(Some(3))).await, Some(3));
        assert_eq!(keep_success(&cell, read(Some(9))).await, Some(3));
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
