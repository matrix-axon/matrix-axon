//! Extractor wrappers that surface rejections through the API error envelope.
//!
//! axum's stock [`Path`](axum::extract::Path) / [`Query`](axum::extract::Query)
//! reject malformed input (e.g. a path segment or query value that isn't a valid
//! UUID) with a plain-text `400` that bypasses our `{ "error": … }` envelope.
//! These newtype wrappers delegate to the stock extractors but map any rejection
//! into [`ApiError::bad_request`], so *every* `/v1/` error — handler-raised or
//! extractor-raised — has the same JSON shape.

use axum::body::{Body, Bytes};
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, FromRequestParts, OptionalFromRequest, Request};
use axum::http::request::Parts;
use serde::de::DeserializeOwned;

use crate::response::ApiError;

pub(crate) const MAX_MATRIX_ROOM_ID_BYTES: usize = ruma_identifiers_validation::ID_MAX_BYTES;

/// Older room routes accept unknown IDs, but control characters cannot
/// occur in a Matrix room ID and PostgreSQL rejects NUL in a text argument.
pub(crate) fn room_id_has_control_character(room_id: &str) -> bool {
    room_id.bytes().any(|byte| byte.is_ascii_control())
}

/// A bounded room ID for use in a keyset cursor. Kept compatible with cursors
/// issued by the older hierarchy and joined-graph endpoints.
pub(crate) fn room_id_fits_cursor(room_id: &str) -> bool {
    room_id.len() <= MAX_MATRIX_ROOM_ID_BYTES && !room_id.contains('\0')
}

/// Space browse paths and cursors historically accept a bare sigil.
pub(crate) fn room_id_has_valid_shape(room_id: &str) -> bool {
    // Keep the byte cap even when Ruma's length check is disabled.
    room_id.len() <= MAX_MATRIX_ROOM_ID_BYTES
        && !room_id_has_control_character(room_id)
        && ruma_identifiers_validation::room_id::validate(room_id).is_ok()
}

/// Require an identifier after the sigil on routes with strict validation.
pub(crate) fn check_room_id(room_id: &str) -> Result<(), ApiError> {
    if room_id.len() <= 1 || !room_id_has_valid_shape(room_id) {
        return Err(ApiError::bad_request("invalid Matrix room ID"));
    }
    Ok(())
}

/// Require a Matrix event ID in the body field `field`, by the rule the SDK
/// gateway parses it with, so a route can refuse it before claiming anything.
pub(crate) fn check_event_id(field: &str, event_id: &str) -> Result<(), ApiError> {
    ruma_identifiers_validation::event_id::validate(event_id)
        .map_err(|error| ApiError::bad_request(format!("{field}: {error}")))
}

/// Drop-in replacement for [`axum::extract::Path`] whose rejection is an
/// [`ApiError`] (`400`) rather than axum's default plain-text body.
pub struct Path<T>(pub T);

impl<T, S> FromRequestParts<S> for Path<T>
where
    T: DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match axum::extract::Path::<T>::from_request_parts(parts, state).await {
            Ok(axum::extract::Path(value)) => Ok(Path(value)),
            Err(rejection) => Err(ApiError::bad_request(rejection.body_text())),
        }
    }
}

/// Drop-in replacement for [`axum::extract::Query`] whose rejection is an
/// [`ApiError`] (`400`) rather than axum's default plain-text body.
pub struct Query<T>(pub T);

impl<T, S> FromRequestParts<S> for Query<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match axum::extract::Query::<T>::from_request_parts(parts, state).await {
            Ok(axum::extract::Query(value)) => Ok(Query(value)),
            Err(rejection) => Err(ApiError::bad_request(rejection.body_text())),
        }
    }
}

/// Drop-in replacement for [`axum::Json`] whose rejection is an [`ApiError`]
/// (`400`) — a malformed or missing request body returns the same
/// `{ "error": … }` envelope as every other failure rather than axum's default
/// plain-text body. Body-consuming, so it must be the last extractor in a handler.
pub struct Json<T>(pub T);

impl<T, S> FromRequest<S> for Json<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match <axum::Json<T> as FromRequest<S>>::from_request(req, state).await {
            Ok(axum::Json(value)) => Ok(Json(value)),
            Err(rejection) => Err(json_rejection(&rejection)),
        }
    }
}

/// `Option<Json<T>>`: `None` when the body is empty, whatever its `Content-Type`.
/// Any other body has to be JSON and say so, as for [`Json`]. axum's own rule
/// goes by the header alone, so it would ignore a body sent without one.
impl<T, S> OptionalFromRequest<S> for Json<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Option<Self>, Self::Rejection> {
        let (parts, body) = req.into_parts();
        // The clone keeps the extension that holds the route's body limit.
        let bytes = Bytes::from_request(Request::from_parts(parts.clone(), body), state)
            .await
            .map_err(|rejection| json_rejection(&rejection.into()))?;
        if bytes.is_empty() {
            return Ok(None);
        }
        let req = Request::from_parts(parts, Body::from(bytes));
        <Self as FromRequest<S>>::from_request(req, state)
            .await
            .map(Some)
    }
}

fn json_rejection(rejection: &JsonRejection) -> ApiError {
    if rejection.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
        return ApiError::payload_too_large("request body too large");
    }
    ApiError::bad_request(rejection.body_text())
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{to_bytes, Body},
        extract::DefaultBodyLimit,
        http::{Request, StatusCode},
        routing::post,
        Router,
    };
    use serde_json::Value;
    use tower::ServiceExt;

    use super::{check_room_id, room_id_has_valid_shape, Json};

    #[test]
    fn strict_room_ids_require_a_localpart_and_limit_bytes() {
        assert!(room_id_has_valid_shape("!"));
        for id in [
            "!",
            "room",
            "!a\0b",
            "!a\nb",
            &format!("!{}a", "é".repeat(127)),
        ] {
            assert!(check_room_id(id).is_err(), "{id:?}");
        }
        assert!(check_room_id(&format!("!{}", "é".repeat(127))).is_ok());
    }

    async fn accept_json(Json(_): Json<Value>) {}

    async fn echo_optional(body: Option<Json<Value>>) -> String {
        body.map_or("none".into(), |Json(value)| value.to_string())
    }

    #[tokio::test]
    async fn an_optional_body_is_absent_only_when_empty() {
        let app = Router::new()
            .route("/", post(echo_optional))
            .layer(DefaultBodyLimit::max(8));
        let json = Some("application/json");
        for (content_type, body, status, reply) in [
            (None, "", StatusCode::OK, "none"),
            (json, "", StatusCode::OK, "none"),
            (json, r#"{"a":1}"#, StatusCode::OK, r#"{"a":1}"#),
            (json, "{", StatusCode::BAD_REQUEST, "bad_request"),
            (None, r#"{"a":1}"#, StatusCode::BAD_REQUEST, "bad_request"),
            (
                None,
                r#"{"long":"body"}"#,
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
            ),
        ] {
            let mut request = Request::post("/");
            if let Some(content_type) = content_type {
                request = request.header("content-type", content_type);
            }
            let request = request.body(Body::from(body)).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), status, "{content_type:?} {body:?}");
            let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
            let got = String::from_utf8(bytes.to_vec()).unwrap();
            if status == StatusCode::OK {
                assert_eq!(got, reply, "{content_type:?} {body:?}");
            } else {
                let got: Value = serde_json::from_str(&got).unwrap();
                assert_eq!(got["error"]["code"], reply, "{content_type:?} {body:?}");
            }
        }
    }

    #[tokio::test]
    async fn json_body_limit_uses_the_api_error_envelope() {
        let app = Router::new()
            .route("/", post(accept_json))
            .layer(DefaultBodyLimit::max(8));
        let response = app
            .oneshot(
                Request::post("/")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"long":"body"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], "payload_too_large");
    }
}
