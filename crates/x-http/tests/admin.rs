//! The admin router behaves like the `service-bootstrap` spec says it does.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ratatoskr_service_runtime::Readiness;
use tower::ServiceExt as _;
use x_http::admin::{RuntimeState, admin_router};

async fn get(path: &'static str) -> axum::response::Response {
    let router = admin_router(Arc::new(RuntimeState::new(Readiness::new())), String::new);
    let request = Request::builder()
        .uri(path)
        .body(Body::empty())
        .expect("a valid request");
    router
        .oneshot(request)
        .await
        .expect("the router is infallible")
}

async fn body_string(response: &mut axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(std::mem::take(response.body_mut()), 1 << 20)
        .await
        .expect("a readable body");
    String::from_utf8(bytes.to_vec()).expect("utf8 bodies")
}

#[tokio::test]
async fn live_reports_running_state() {
    let mut response = get("/health/live").await;
    assert_eq!(response.status(), StatusCode::OK, "liveness while running");
    let body = body_string(&mut response).await;
    assert!(body.contains("live"), "liveness state is reported: {body}");
}

/// The status and the body of the readiness route.
async fn ready(router: &axum::Router) -> (StatusCode, String) {
    let request = Request::builder()
        .uri("/health/ready")
        .body(Body::empty())
        .expect("a valid request");
    let mut response = router
        .clone()
        .oneshot(request)
        .await
        .expect("the router is infallible");
    let body = body_string(&mut response).await;
    (response.status(), body)
}

#[tokio::test]
async fn readiness_needs_a_started_process_whose_tasks_all_work() {
    let tasks = Readiness::new();
    let bus = tasks.component("bus");
    let state = Arc::new(RuntimeState::new(tasks));
    let router = admin_router(Arc::clone(&state), String::new);

    bus.ready();
    let (status, body) = ready(&router).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "still starting");
    assert_eq!(
        body,
        r#"{"state":"not_ready","checks":[{"name":"lifecycle","ready":false,"reason":"starting"},{"name":"bus","ready":true}]}"#
    );

    state.mark_started();
    let (status, body) = ready(&router).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"state":"ready","checks":[{"name":"lifecycle","ready":true},{"name":"bus","ready":true}]}"#
    );

    bus.down("disconnected");
    let (status, body) = ready(&router).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body.contains(r#"{"name":"bus","ready":false,"reason":"disconnected"}"#),
        "{body}"
    );
    bus.ready();
    assert_eq!(ready(&router).await.0, StatusCode::OK, "a task can recover");
}

#[tokio::test]
async fn a_draining_process_is_never_ready() {
    let tasks = Readiness::new();
    let bus = tasks.component("bus");
    let state = Arc::new(RuntimeState::new(tasks));
    let router = admin_router(Arc::clone(&state), String::new);
    state.mark_started();
    state.begin_drain();
    bus.ready();

    let (status, body) = ready(&router).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains(r#""reason":"draining""#), "{body}");
}

#[tokio::test]
async fn metrics_serves_prometheus_exposition() {
    let router = admin_router(Arc::new(RuntimeState::new(Readiness::new())), || {
        "ratatoskr_x_bootstrap_total 1".to_owned()
    });
    let request = Request::builder()
        .uri("/metrics")
        .body(Body::empty())
        .expect("request");
    let mut response = router.oneshot(request).await.expect("infallible");
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(
        content_type.starts_with("text/plain; version=0.0.4"),
        "prometheus exposition content type: {content_type}"
    );
    let body = body_string(&mut response).await;
    assert!(
        body.contains("ratatoskr_x_bootstrap_total"),
        "counter rendered: {body}"
    );
}

#[tokio::test]
async fn version_identifies_service_build() {
    let mut response = get("/version").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_string(&mut response).await;
    for expected in [
        "\"ratatoskr-x\"",
        x_core::identity::VERSION,
        x_core::identity::GIT_SHA,
        x_core::identity::RUST_VERSION,
    ] {
        assert!(
            body.contains(expected),
            "version reports {expected}: {body}"
        );
    }
}

#[tokio::test]
async fn state_endpoints_disable_caching() {
    for path in ["/health/live", "/health/ready", "/metrics", "/version"] {
        let mut response = if path == "/metrics" {
            let router = admin_router(Arc::new(RuntimeState::new(Readiness::new())), || {
                String::from("# HELP x")
            });
            let request = Request::builder()
                .uri(path)
                .body(Body::empty())
                .expect("request");
            router.oneshot(request).await.expect("infallible")
        } else {
            get(path).await
        };
        let cache_control = response
            .headers()
            .get(axum::http::header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        assert_eq!(cache_control, "no-store", "{path} must not be cached");
        body_string(&mut response).await;
    }
}
