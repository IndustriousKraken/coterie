//! `/api/docs` serves Swagger UI and `/api/docs/openapi.json` the spec.
//!
//! The routes are mounted by hand in `src/api/docs.rs` rather than by
//! `utoipa-swagger-ui`'s axum integration, so what that integration
//! provided is pinned here: the redirect to the trailing-slash form, the
//! index page, an initializer pointing at this application's spec, the
//! spec itself, and a 404 for anything that is not a Swagger UI asset.
//!
//! Run: cargo test --features test-utils --test api_docs_routes_test

use axum::{
    body::Body,
    http::{header, HeaderMap, Request, StatusCode},
};
use tower::ServiceExt;
use utoipa::OpenApi;

mod common;
use common::{build_app_state, fresh_pool};

async fn get(uri: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let app = coterie::api::create_app(build_app_state(fresh_pool().await).await);
    let resp = app
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, headers, body)
}

fn content_type(headers: &HeaderMap) -> &str {
    headers[header::CONTENT_TYPE].to_str().unwrap()
}

#[tokio::test]
async fn bare_path_redirects_to_the_trailing_slash() {
    let (status, headers, _) = get("/api/docs").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(headers[header::LOCATION], "/api/docs/");
}

#[tokio::test]
async fn index_is_the_swagger_ui_page() {
    let (status, headers, body) = get("/api/docs/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type(&headers).starts_with("text/html"));
    let html = String::from_utf8(body).unwrap();
    assert!(html.contains("swagger-ui"), "swagger ui markup");
    assert!(
        html.contains("swagger-initializer.js"),
        "loads the initializer"
    );
}

#[tokio::test]
async fn initializer_points_at_this_applications_spec() {
    let (status, headers, body) = get("/api/docs/swagger-initializer.js").await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type(&headers).contains("javascript"));
    let js = String::from_utf8(body).unwrap();
    assert!(
        js.contains("/api/docs/openapi.json"),
        "initializer names the spec url: {js}"
    );
}

#[tokio::test]
async fn bundled_assets_are_served() {
    for asset in ["swagger-ui.css", "swagger-ui-bundle.js"] {
        let (status, _, body) = get(&format!("/api/docs/{asset}")).await;
        assert_eq!(status, StatusCode::OK, "{asset}");
        assert!(!body.is_empty(), "{asset}");
    }
}

#[tokio::test]
async fn spec_is_served_as_json_and_matches_the_document() {
    let (status, headers, body) = get("/api/docs/openapi.json").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "application/json");
    let served: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let expected = serde_json::to_value(coterie::api::docs::ApiDoc::openapi()).unwrap();
    assert_eq!(served, expected);
}

#[tokio::test]
async fn unknown_asset_is_not_found() {
    let (status, _, _) = get("/api/docs/no-such-file.js").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
