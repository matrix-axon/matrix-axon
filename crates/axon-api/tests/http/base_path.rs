//! Serving under a base path (ADR 0144): the prefix is accepted and not
//! required, segment-aware, before routing; the web client's `index.html`
//! points at the base; and a base that would shadow a root route is refused.

use super::*;
use axon_api::{BasePathSetupError, RelocateError};
use axon_core::BasePath;

const MARKED_INDEX: &[u8] =
    br#"<!doctype html><head><base href="/"><script type="module" src="./assets/app-1a2b.js"></script>"#;
const RELOCATED_INDEX: &[u8] =
    br#"<!doctype html><head><base href="/axon/"><script type="module" src="./assets/app-1a2b.js"></script>"#;
const MARKED_FILES: &[(&str, &[u8])] = &[
    ("/index.html", MARKED_INDEX),
    ("/assets/app-1a2b.js", WEB_CHUNK),
];
static MARKED_BUNDLE: std::sync::LazyLock<axon_api::WebBundle> =
    std::sync::LazyLock::new(|| axon_api::WebBundle::new(MARKED_FILES).expect("has an index"));

fn base(path: &str) -> BasePath {
    BasePath::parse(path).expect("a valid base path")
}

/// The read router with the marked bundle, served under `base_path`.
fn app_under(store: Store, base_path: &str) -> axum::Router {
    let state = read_state(store)
        .with_web_client_bundle(&MARKED_BUNDLE)
        .with_base_path(base(base_path))
        .expect("an allowed base path");
    axon_api::router(state)
}

/// Each row of ADR 0144 section 2: a pass-through proxy sends the prefix, a
/// stripping proxy and old scripts do not, and both reach the same handler.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn prefixed_and_unprefixed_requests_reach_the_same_routes() {
    let app = app_under(store().await, "/axon/");

    for uri in ["/axon/healthz", "/healthz"] {
        let (status, body) = request(&app, "GET", uri, None, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(body["status"], "ok", "{uri}");
    }
    for uri in ["/axon/v1/not-a-route", "/v1/not-a-route"] {
        let (status, _, err) = request_parts(&app, "GET", uri, None, None).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{uri}: still behind the gate"
        );
        assert_eq!(err["error"]["code"], "unauthorized", "{uri}");
        let (status, body) = request(&app, "GET", uri, None, Some(&bearer())).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(body["error"]["code"], "not_found", "{uri}");
    }
    for uri in [
        "/axon/v1/accounts",
        "/v1/accounts?x=1",
        "/axon/v1/accounts?x=1",
    ] {
        let (status, body) = get(&app, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert!(body["data"].is_array(), "{uri}: {body}");
    }

    // The web client at the base, with and without a trailing slash, at a
    // client route under it, and at the root as the server is browsed
    // directly: never a redirect, always the relocated index.
    for uri in [
        "/axon",
        "/axon/",
        "/axon/rooms/!x:y",
        "/axon?matrixLink=x",
        "/",
    ] {
        let (status, headers, bytes) = send_request(&app, "GET", uri, None, None, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert!(headers.get("location").is_none(), "{uri}");
        assert_eq!(headers["cache-control"], "no-cache", "{uri}");
        assert_eq!(bytes, RELOCATED_INDEX, "{uri}");
    }
    for uri in ["/axon/assets/app-1a2b.js", "/assets/app-1a2b.js"] {
        let (status, headers, bytes) = send_request(&app, "GET", uri, None, None, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(
            headers["cache-control"], "public, max-age=31536000, immutable",
            "{uri}"
        );
        assert_eq!(bytes, WEB_CHUNK, "{uri}");
    }
    let (status, headers, _) =
        send_request(&app, "GET", "/axon/assets/app-9z9z.js", None, None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(headers["cache-control"], "no-store");

    // `/axonx` shares the prefix's characters, not its segment: it is not
    // stripped, so `/axonx/healthz` is a client route, not the probe.
    for uri in ["/axonx", "/axonx/healthz", "/axonx/v1/accounts"] {
        let (status, _, bytes) = send_request(&app, "GET", uri, None, Some(&bearer()), None).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(bytes, RELOCATED_INDEX, "{uri}");
    }
}

/// The relocated index has its own validator, which revalidates, while the
/// assets keep the ones they have at the root.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_relocated_index_has_its_own_validator() {
    let store = store().await;
    let root = axon_api::router(read_state(store.clone()).with_web_client_bundle(&MARKED_BUNDLE));
    let app = app_under(store, "/axon");

    let etag = |app: axum::Router, uri: &'static str| async move {
        let (_, headers, _) = send_request(&app, "GET", uri, None, None, None).await;
        headers["etag"].to_str().unwrap().to_owned()
    };
    let relocated = etag(app.clone(), "/axon/").await;
    assert_ne!(relocated, etag(root.clone(), "/").await);
    assert_eq!(
        etag(app.clone(), "/axon/assets/app-1a2b.js").await,
        etag(root, "/assets/app-1a2b.js").await
    );

    let (status, _, bytes) = send_request(
        &app,
        "GET",
        "/axon/rooms/abc",
        None,
        None,
        Some(("if-none-match", &relocated)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(bytes.is_empty());
}

/// One direction of the reserved-root check (ADR 0144 section 1): every
/// listed root reaches a handler rather than the web client, with and without
/// the base. The other direction is a unit test in `lib.rs`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn every_undocumented_root_reaches_a_handler() {
    let store = store().await;
    let root = axon_api::router(read_state(store.clone()).with_web_client_bundle(&MARKED_BUNDLE));
    let prefixed = app_under(store, "/apps/axon");
    let mut checked = 0;
    for segment in axon_api::undocumented_root_segments() {
        for (app, uri) in [
            (&root, format!("/{segment}")),
            (&prefixed, format!("/{segment}")),
            (&prefixed, format!("/apps/axon/{segment}")),
        ] {
            let (_, headers, bytes) = send_request(app, "GET", &uri, None, None, None).await;
            assert_eq!(
                headers["content-type"], "application/json",
                "{uri} reached the web client"
            );
            assert_ne!(bytes, MARKED_INDEX, "{uri}");
            assert_ne!(bytes, RELOCATED_INDEX, "{uri}");
        }
        checked += 1;
    }
    assert_eq!(checked, 2, "healthz and bootstrap");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_base_that_would_shadow_a_root_route_is_refused() {
    let store = store().await;
    for (path, segment) in [
        ("/v1", "v1"),
        ("/v1/axon", "v1"),
        ("/healthz", "healthz"),
        ("/bootstrap/", "bootstrap"),
        ("/assets", "assets"),
        ("/index.html", "index.html"),
    ] {
        let refused = read_state(store.clone())
            .with_web_client_bundle(&MARKED_BUNDLE)
            .with_base_path(base(path))
            .err()
            .unwrap_or_else(|| panic!("{path} was accepted"));
        match &refused {
            BasePathSetupError::Reserved {
                segment: reported, ..
            } => assert_eq!(reported, segment, "{path}"),
            other => panic!("{path}: {other}"),
        }
        assert!(refused.to_string().contains(segment), "{path}: {refused}");
    }
    // Client route roots are not reserved, and only the first segment counts.
    for path in ["/rooms", "/settings", "/apps/v1", "/v1x"] {
        read_state(store.clone())
            .with_web_client_bundle(&MARKED_BUNDLE)
            .with_base_path(base(path))
            .unwrap_or_else(|e| panic!("{path}: {e}"));
    }
}

/// ADR 0144 section 6: a hand-built bundle without the marker cannot be
/// served under a base, and says how to serve the API alone. Switched off, it
/// is not served, so it does not matter.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_unmarked_bundle_is_refused_only_when_it_would_be_served() {
    let store = store().await;
    let refused = read_state(store.clone())
        .with_web_client_bundle(&WEB_BUNDLE)
        .with_base_path(base("/axon"))
        .err()
        .expect("no marker");
    assert!(matches!(
        refused,
        BasePathSetupError::WebClient(RelocateError::NoMarker)
    ));
    assert!(refused.to_string().contains("server.web_client = false"));

    read_state(store.clone())
        .with_web_client_bundle(&WEB_BUNDLE)
        .with_web_client(false)
        .with_base_path(base("/axon"))
        .expect("not served, so not relocated");
    read_state(store)
        .with_web_client_bundle(&WEB_BUNDLE)
        .with_base_path(BasePath::root())
        .expect("the root serves what it serves today");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_no_web_client_page_points_under_the_base() {
    let state = read_state(store().await)
        .with_web_client(false)
        .with_base_path(base("/axon"))
        .unwrap();
    let app = axon_api::router(state);
    let (status, _, body) = request_text_parts(&app, "GET", "/axon/", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("No web interface is served at this address"));
    assert!(body.contains("<code>/axon/healthz</code>"), "{body}");
    assert!(body.contains("<code>/axon/v1/</code>"), "{body}");
}
