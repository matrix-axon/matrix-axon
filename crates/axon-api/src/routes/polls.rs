//! Sending polls (ADR 0155 section 7): start one, vote in one, end one. The
//! reads are on the events themselves and in [`super::events::get_poll`].
//!
//! A vote or an end is checked against the poll as Axon has it, by the rules
//! that count it, so that what is sent is what will count. With a `txn_id` that
//! check runs after the receipt's, so a retry of a vote that got through just
//! before the poll closed returns its event.

use std::sync::Arc;

use axon_core::poll::{closing_text, Answer, Definition, Outgoing, MAX_ANSWERS};
use axon_core::Relation;
use axon_store::{Poll, Store, StoreError};
use axum::extract::State;
use uuid::Uuid;

use super::message_send_receipts;
use super::messages::include_room_key_withheld;
use crate::dto::{
    CreatePollRequest, EndPollRequest, PollKindDto, SendResultDto, VoteInPollRequest,
};
use crate::extract::{check_event_id, Json, Path};
use crate::response::{ApiError, ApiResponse};
use crate::sender::MessageSender;

/// Create a poll
///
/// Start a poll in a room, or in a thread with `thread_root`. The server gives
/// each answer its ID. Votes are not anonymous, whatever the poll's `kind`.
#[utoipa::path(
    post,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/polls",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    request_body = CreatePollRequest,
    responses(
        (status = 200, description = "Poll sent, or the event ID of a confirmed replay", body = ApiResponse<SendResultDto>),
        (status = 400, description = "A blank question or answer, fewer than 2 or more than 20 answers, a `max_selections` out of range, or a malformed event ID", body = crate::response::ErrorResponse),
        (status = 403, description = "The account may not send this in the room", body = crate::response::ErrorResponse),
        (status = 404, description = "Account or room not found", body = crate::response::ErrorResponse),
        (status = 409, description = "cross_signing_not_set_up, own_device_not_cross_signed or verified_user_changed_identity (with user_ids): the account excludes insecure devices and a trust requirement refused the send (ADR 0136). Nothing was sent. A transaction can also conflict with existing content or return send_outcome_unconfirmed.", body = crate::response::SendConflictResponse),
        (status = 413, description = "event_too_large: the question and answers do not fit in one event. Nothing was sent.", body = crate::response::ErrorResponse),
        (status = 429, description = "Homeserver rate limit refused the send. Retry-After gives the wait when supplied.", body = crate::response::ErrorResponse,
            headers(("Retry-After" = u32, description = "Seconds to wait before retrying, when supplied"))),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
        (status = 504, description = "Send deadline exceeded", body = crate::response::ErrorResponse),
    ),
    tag = "messages",
)]
pub async fn create_poll(
    State(sender): State<Arc<dyn MessageSender>>,
    State(store): State<Store>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
    Json(req): Json<CreatePollRequest>,
) -> Result<ApiResponse<SendResultDto>, ApiError> {
    check_new_poll(&req)?;
    let disclosed = req.kind == PollKindDto::Disclosed;
    // From the request, not the event, whose answer IDs are new on each attempt.
    let fingerprint = serde_json::json!([
        "poll",
        &req.question,
        &req.answers,
        disclosed,
        req.max_selections,
        &req.reply_to,
        &req.thread_root,
    ]);
    let response = message_send_receipts::send(
        store.clone(),
        account_id,
        room_id.clone(),
        req.txn_id,
        fingerprint,
        move |txn, room_id| async move {
            let poll = Definition {
                question: req.question,
                answers: req
                    .answers
                    .into_iter()
                    .map(|text| Answer {
                        id: Uuid::new_v4().to_string(),
                        text,
                    })
                    .collect(),
                disclosed,
                max_selections: req.max_selections,
            };
            let event = Outgoing::Start {
                poll: &poll,
                relation: Relation {
                    reply_to: req.reply_to.as_deref(),
                    thread_root: req.thread_root.as_deref(),
                },
            };
            let event_id = sender
                .send_poll_event(account_id, &room_id, event, txn.as_deref())
                .await?;
            tracing::info!(%account_id, %room_id, %event_id, "poll sent");
            Ok(ApiResponse::new(SendResultDto::new(event_id)))
        },
    )
    .await?;
    Ok(include_room_key_withheld(response, &store, account_id, &room_id).await)
}

/// Vote in a poll
///
/// Send the account's vote, which replaces its earlier one. An empty
/// `answer_ids` withdraws the vote. A vote that crosses with the poll's end is
/// accepted here and then does not count.
#[utoipa::path(
    post,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/polls/{event_id}/votes",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
        ("event_id" = String, Path, description = "Matrix event id of the poll's start"),
    ),
    request_body = VoteInPollRequest,
    responses(
        (status = 200, description = "Vote sent, or the event ID of a confirmed replay", body = ApiResponse<SendResultDto>),
        (status = 400, description = "An answer the poll does not have, or more than its `max_selections`", body = crate::response::ErrorResponse),
        (status = 403, description = "The account may not send this in the room", body = crate::response::ErrorResponse),
        (status = 404, description = "No such poll in this room, or it is redacted or not decrypted; or the account or room is not found", body = crate::response::ErrorResponse),
        (status = 409, description = "poll_closed: the poll has ended and nothing was sent. cross_signing_not_set_up, own_device_not_cross_signed or verified_user_changed_identity (with user_ids): the account excludes insecure devices and a trust requirement refused the send (ADR 0136). Nothing was sent. A transaction can also conflict with existing content or return send_outcome_unconfirmed.", body = crate::response::SendConflictResponse),
        (status = 413, description = "event_too_large: the vote does not fit in one event. Nothing was sent.", body = crate::response::ErrorResponse),
        (status = 429, description = "Homeserver rate limit refused the send. Retry-After gives the wait when supplied.", body = crate::response::ErrorResponse,
            headers(("Retry-After" = u32, description = "Seconds to wait before retrying, when supplied"))),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
        (status = 504, description = "Send deadline exceeded", body = crate::response::ErrorResponse),
    ),
    tag = "messages",
)]
pub async fn vote_in_poll(
    State(sender): State<Arc<dyn MessageSender>>,
    State(store): State<Store>,
    Path((account_id, room_id, poll_id)): Path<(Uuid, String, String)>,
    Json(req): Json<VoteInPollRequest>,
) -> Result<ApiResponse<SendResultDto>, ApiError> {
    let fingerprint = serde_json::json!(["poll_vote", &poll_id, &req.answer_ids]);
    let polls = store.clone();
    let response = message_send_receipts::send(
        store.clone(),
        account_id,
        room_id.clone(),
        req.txn_id,
        fingerprint,
        move |txn, room_id| async move {
            let poll = polls.poll(account_id, &poll_id).await;
            let poll = in_room(poll, |poll| poll, &room_id)?;
            if poll.closed_at.is_some() {
                return Err(ApiError::poll_closed());
            }
            let answers = check_vote(&poll, req.answer_ids)?;
            let event = Outgoing::Vote {
                poll: &poll_id,
                answers: &answers,
            };
            let event_id = sender
                .send_poll_event(account_id, &room_id, event, txn.as_deref())
                .await?;
            tracing::info!(%account_id, %room_id, %poll_id, %event_id, "poll vote sent");
            Ok(ApiResponse::new(SendResultDto::new(event_id)))
        },
    )
    .await?;
    Ok(include_room_key_withheld(response, &store, account_id, &room_id).await)
}

/// End a poll
///
/// Close a poll for everyone. Allowed for whoever started it and for anyone with
/// the power to redact other people's messages in the room. The event carries a
/// short text naming the top answers, for clients that cannot show polls.
#[utoipa::path(
    post,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/polls/{event_id}/end",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
        ("event_id" = String, Path, description = "Matrix event id of the poll's start"),
    ),
    request_body = Option<EndPollRequest>,
    responses(
        (status = 200, description = "Poll ended, or the event ID of a confirmed replay", body = ApiResponse<SendResultDto>),
        (status = 400, description = "Malformed request", body = crate::response::ErrorResponse),
        (status = 403, description = "The account did not start the poll and cannot redact other people's messages, or may not send this in the room", body = crate::response::ErrorResponse),
        (status = 404, description = "No such poll in this room, or it is redacted or not decrypted; or the account or room is not found", body = crate::response::ErrorResponse),
        (status = 409, description = "poll_closed: the poll has already ended and nothing was sent. cross_signing_not_set_up, own_device_not_cross_signed or verified_user_changed_identity (with user_ids): the account excludes insecure devices and a trust requirement refused the send (ADR 0136). Nothing was sent. A transaction can also conflict with existing content or return send_outcome_unconfirmed.", body = crate::response::SendConflictResponse),
        (status = 429, description = "Homeserver rate limit refused the send. Retry-After gives the wait when supplied.", body = crate::response::ErrorResponse,
            headers(("Retry-After" = u32, description = "Seconds to wait before retrying, when supplied"))),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
        (status = 504, description = "Send deadline exceeded", body = crate::response::ErrorResponse),
    ),
    tag = "messages",
)]
pub async fn end_poll(
    State(sender): State<Arc<dyn MessageSender>>,
    State(store): State<Store>,
    Path((account_id, room_id, poll_id)): Path<(Uuid, String, String)>,
    req: Option<Json<EndPollRequest>>,
) -> Result<ApiResponse<SendResultDto>, ApiError> {
    let req = req.map(|Json(req)| req).unwrap_or_default();
    let fingerprint = serde_json::json!(["poll_end", &poll_id]);
    let polls = store.clone();
    let response = message_send_receipts::send(
        store.clone(),
        account_id,
        room_id.clone(),
        req.txn_id,
        fingerprint,
        move |txn, room_id| async move {
            let ending = polls.poll_to_end(account_id, &poll_id).await;
            let ending = in_room(ending, |ending| &ending.poll, &room_id)?;
            if !ending.may_end {
                return Err(ApiError::forbidden(
                    "only the poll's creator or someone who can redact messages may end it",
                ));
            }
            let poll = ending.poll;
            if poll.closed_at.is_some() {
                return Err(ApiError::poll_closed());
            }
            let results = poll
                .answers
                .iter()
                .map(|answer| (answer.text.as_str(), answer.count.unwrap_or(0)));
            let text = closing_text(results, poll.undecryptable_count == 0);
            let event = Outgoing::End {
                poll: &poll_id,
                text: &text,
            };
            let event_id = sender
                .send_poll_event(account_id, &room_id, event, txn.as_deref())
                .await?;
            tracing::info!(%account_id, %room_id, %poll_id, %event_id, "poll end sent");
            Ok(ApiResponse::new(SendResultDto::new(event_id)))
        },
    )
    .await?;
    Ok(include_room_key_withheld(response, &store, account_id, &room_id).await)
}

fn check_new_poll(req: &CreatePollRequest) -> Result<(), ApiError> {
    if req.question.trim().is_empty() {
        return Err(ApiError::bad_request("question must not be blank"));
    }
    if !(2..=MAX_ANSWERS).contains(&req.answers.len()) {
        return Err(ApiError::bad_request(format!(
            "a poll needs 2 to {MAX_ANSWERS} answers"
        )));
    }
    if req.answers.iter().any(|answer| answer.trim().is_empty()) {
        return Err(ApiError::bad_request("answers must not be blank"));
    }
    if !(1..=req.answers.len() as u64).contains(&req.max_selections) {
        return Err(ApiError::bad_request(
            "max_selections must be between 1 and the number of answers",
        ));
    }
    for (field, event_id) in [
        ("reply_to", &req.reply_to),
        ("thread_root", &req.thread_root),
    ] {
        if let Some(event_id) = event_id {
            check_event_id(field, event_id)?;
        }
    }
    Ok(())
}

/// The answers to send, each once, or a `400` when the vote would be spoiled or
/// cut short by the rules that count it.
fn check_vote(poll: &Poll, picked: Vec<String>) -> Result<Vec<String>, ApiError> {
    let mut answers: Vec<String> = Vec::new();
    for id in picked {
        if poll.answers.iter().all(|answer| answer.id != id) {
            return Err(ApiError::bad_request("the poll has no such answer"));
        }
        if !answers.contains(&id) {
            answers.push(id);
        }
    }
    if answers.len() as u64 > poll.max_selections {
        return Err(ApiError::bad_request(format!(
            "at most {} answers may be picked",
            poll.max_selections
        )));
    }
    Ok(answers)
}

/// What a read of a poll found, if the poll is in the room of the path. A read
/// that failed comes before any send, so it is marked as a refusal: otherwise a
/// tracked send would keep its receipt with nothing to confirm it.
fn in_room<T>(
    read: Result<Option<T>, StoreError>,
    poll: impl Fn(&T) -> &Poll,
    room_id: &str,
) -> Result<T, ApiError> {
    read.map_err(|error| ApiError::from(error).reject_send())?
        .filter(|found| poll(found).room_id == room_id)
        .ok_or_else(|| ApiError::not_found("no such poll in this room"))
}
