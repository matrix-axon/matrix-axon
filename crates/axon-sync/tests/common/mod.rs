//! A loopback homeserver and an SDK client signed in to it, shared by the
//! tests that drive sliding sync end to end.

use std::{collections::HashMap, net::SocketAddr, time::Duration};

use axum::{
    extract::Query,
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use matrix_sdk::{
    authentication::matrix::MatrixSession,
    ruma::{api::MatrixVersion, user_id},
    store::RoomLoadSettings,
    Client, SessionMeta, SessionTokens,
};
use serde_json::{json, Value};

/// The routes every test needs. `sliding_sync` answers a request, given the
/// `pos` it asks from and its body. A test adds its own routes to the result.
pub fn homeserver(
    sliding_sync: impl Fn(Option<String>, Value) -> Value + Clone + Send + Sync + 'static,
) -> Router {
    Router::new()
        .route(
            "/_matrix/client/unstable/org.matrix.simplified_msc3575/sync",
            post(
                move |Query(query): Query<HashMap<String, String>>, Json(body): Json<Value>| async move {
                    // A long poll would wait here; a short pause keeps the
                    // loop from spinning.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Json(sliding_sync(query.get("pos").cloned(), body))
                },
            ),
        )
        .route(
            "/_matrix/client/versions",
            get(|| async { Json(json!({ "versions": ["v1.11"] })) }),
        )
        // Key uploads, key queries and account data: none of them matter
        // here, and the SDK carries on when they fail.
        .fallback(|| async {
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "errcode": "M_UNRECOGNIZED", "error": "not served" })),
            )
        })
}

pub async fn serve(router: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr
}

/// A client signed in as `@me:localhost`.
pub async fn client_for(addr: SocketAddr) -> Client {
    let client = Client::builder()
        .homeserver_url(format!("http://{addr}"))
        .server_versions([MatrixVersion::V1_11])
        .build()
        .await
        .expect("client against the stand-in homeserver");
    client
        .matrix_auth()
        .restore_session(
            MatrixSession {
                meta: SessionMeta {
                    user_id: user_id!("@me:localhost").to_owned(),
                    device_id: "MEDEVICE".into(),
                },
                tokens: SessionTokens {
                    access_token: "me-token".to_owned(),
                    refresh_token: None,
                },
            },
            RoomLoadSettings::default(),
        )
        .await
        .expect("restore a session");
    client
}
