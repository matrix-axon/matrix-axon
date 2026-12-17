//! Asynchronous `send-media` (ADR 0143 section 1): accept a send, answer
//! `202` with its status, and let the client read the status back.

use std::sync::Arc;

use axon_core::BasePath;
use axon_store::Store;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use uuid::Uuid;

use crate::dto::{MediaSendStatusDto, SendMediaAsyncRequest};
use crate::extract::{check_room_id, Json, Path};
use crate::media_sends::{fingerprint, Admission, Admitted, MediaSends, StoredRequest};
use crate::response::{ApiError, ApiResponse};

use super::media_send::MediaFields;
use super::messages::check_send_media;

/// Send media asynchronously
///
/// Accept a staged media upload for sending, and answer as soon as Axon has
/// recorded it, without waiting for the upload to the homeserver or the
/// event (ADR 0143). Advertised as `send_media_async` on `GET
/// /v1/capabilities`. The body is `send-media`'s, with `txn_id` required, and
/// `retry_of` to retry a failed attempt.
///
/// The request is checked as `send-media` checks it before answering: a
/// malformed `info` or relation, an invalid thumbnail, a field or thumbnail the upload's
/// kind cannot carry, reused upload ids, or invalid previews are a `400`, and
/// leave every upload staged. Accepted, the uploads belong to the send until
/// it ends: consumed when it is sent, kept for 15 minutes for a retry when it
/// fails.
///
/// `202` carries the new status and a `Location` to read it from. A repeat
/// of an accepted request (the same `txn_id` and body, with or without the
/// same uploads, and no `retry_of` or one already accepted) answers `200`
/// with the current status and sends nothing, so a client that lost the `202`
/// repeats its request to learn the `send_id`. Updates arrive on `/v1/ws` as
/// `media_send.updated`.
///
/// An accepted attempt waits at most 15 minutes for a worker, and then fails
/// with `queue_timeout`. At most 16 sends are admitted, queued or running at
/// once on the server; beyond that, a request that is not a repeat is a
/// `503` with `Retry-After`, and nothing is claimed.
#[utoipa::path(
    post,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/send-media/async",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    request_body = SendMediaAsyncRequest,
    responses(
        (status = 202, description = "Accepted: a new attempt is queued", body = ApiResponse<MediaSendStatusDto>,
            headers(("Location" = String, description = "The send's status route"))),
        (status = 200, description = "A repeat of an accepted request: the send's current status. Nothing more is sent, and the request's own uploads stay staged.", body = ApiResponse<MediaSendStatusDto>,
            headers(("Location" = String, description = "The send's status route"))),
        (status = 400, description = "Malformed request: no txn_id, invalid info, txn_id, retry_of, reply_to or thread_root, a NUL character in its text, a field or thumbnail the upload's kind cannot carry, an invalid thumbnail or preview image, reused upload ids, or invalid preview metadata. Nothing is accepted and every upload stays staged.", body = crate::response::ErrorResponse),
        (status = 403, description = "The account is not active", body = crate::response::ErrorResponse),
        (status = 404, description = "Account or upload not found, or an upload is expired or in use by another send. Nothing is accepted.", body = crate::response::ErrorResponse),
        (status = 409, description = "txn_id was used for a different send in this room, or retry_of is not this send's current failed attempt, or names an attempt of a send with none accepted. Nothing is accepted and the request's uploads stay staged.", body = crate::response::ErrorResponse),
        (status = 413, description = "payload_too_large: an upload is now over the account's `media_upload_limit.max_bytes`, which can drop after staging. Or event_too_large / preview_too_large, as on `send-media`. Nothing is accepted.", body = crate::response::ErrorResponse),
        (status = 503, description = "With `Retry-After`: too many sends are in progress, the same txn_id is still being admitted, or the uploads could not be checked in time; repeat the request after that many seconds. Without it: the account is not signed in, no image decoder came free for a preview image, or this server does not run asynchronous sends (`send_media_async` is false on `GET /v1/capabilities`), which waiting does not change. Nothing is accepted and every upload stays staged.", body = crate::response::ErrorResponse),
    ),
    tag = "messages",
)]
pub async fn send_media_async(
    State(sends): State<Option<Arc<MediaSends>>>,
    State(base_path): State<BasePath>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
    Json(req): Json<SendMediaAsyncRequest>,
) -> Result<Response, ApiError> {
    let sends = sends.ok_or_else(|| {
        ApiError::service_unavailable("asynchronous media sends are not available")
    })?;
    check_room_id(&room_id)?;
    let SendMediaAsyncRequest { send, retry_of } = req;
    // Everything `send-media` checks before claiming, so a malformed request
    // claims nothing.
    let fields = MediaFields::from(&send);
    check_send_media(&send, &fields)?;
    let txn_id = send
        .txn_id
        .clone()
        .ok_or_else(|| ApiError::bad_request("txn_id is required"))?;
    if retry_of.is_some_and(|attempt| attempt < 1) {
        return Err(ApiError::bad_request("retry_of must be at least 1"));
    }
    let request = StoredRequest::from(&send);
    if request.has_nul() {
        return Err(ApiError::bad_request(
            "the request's text must not contain NUL characters",
        ));
    }
    let admission = Admission {
        account_id,
        room_id,
        txn_id,
        retry_of,
        fingerprint: fingerprint(&send),
        request,
    };
    let (status_code, status) = match sends.admit(admission).await? {
        Admitted::Accepted(status) => (StatusCode::ACCEPTED, status),
        Admitted::Existing(status) => (StatusCode::OK, status),
    };
    let location = status_path(&base_path, account_id, &status.room_id, status.send_id);
    Ok((
        status_code,
        [(header::LOCATION, location)],
        ApiResponse::new(MediaSendStatusDto::from(status)),
    )
        .into_response())
}

/// Get an asynchronous media send's status
///
/// The current status of a send `POST …/send-media/async` accepted, for the
/// same account and room. Readable after the account signs out, so a client
/// can still learn how its sends ended.
#[utoipa::path(
    get,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/send-media/async/{send_id}",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
        ("send_id" = Uuid, Path, description = "The send's id, from its `Location`"),
    ),
    responses(
        (status = 200, description = "The send's current status. Never cached.", body = ApiResponse<MediaSendStatusDto>),
        (status = 404, description = "No such send in this account and room", body = crate::response::ErrorResponse),
    ),
    tag = "messages",
)]
pub async fn get_media_send(
    State(store): State<Store>,
    Path((account_id, room_id, send_id)): Path<(Uuid, String, Uuid)>,
) -> Result<Response, ApiError> {
    let status = store
        .get_media_send(account_id, &room_id, send_id)
        .await?
        .and_then(|record| record.status())
        .ok_or_else(|| ApiError::not_found("media send not found"))?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        ApiResponse::new(MediaSendStatusDto::from(status)),
    )
        .into_response())
}

/// The status route of a send, as a client reaches it under `base_path`.
fn status_path(base_path: &BasePath, account_id: Uuid, room_id: &str, send_id: Uuid) -> String {
    // A room id is one path segment, escaped as one.
    let mut url = url::Url::parse("http://axon.invalid/").expect("a valid base");
    if let Ok(mut segments) = url.path_segments_mut() {
        segments.extend([
            "v1",
            "accounts",
            &account_id.to_string(),
            "rooms",
            room_id,
            "send-media",
            "async",
            &send_id.to_string(),
        ]);
    }
    base_path.join(url.path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_location_escapes_the_room_and_honours_the_base_path() {
        let (account, send) = (Uuid::nil(), Uuid::max());
        assert_eq!(
            status_path(&BasePath::root(), account, "!a/b:x", send),
            format!("/v1/accounts/{account}/rooms/!a%2Fb:x/send-media/async/{send}")
        );
        assert_eq!(
            status_path(&BasePath::parse("/axon").unwrap(), account, "!r:x", send),
            format!("/axon/v1/accounts/{account}/rooms/!r:x/send-media/async/{send}")
        );
    }
}
