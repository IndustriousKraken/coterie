//! The CSRF layer buffers a multipart body to find its token, before
//! routing and before any admin gate. How much it will hold depends on
//! the route: the large upload budget on the routes that take a file,
//! the ordinary form budget everywhere else.
//!
//! Run: cargo test --features test-utils --test csrf_multipart_limit_test

use axum::http::StatusCode;
use coterie::api::middleware::security::UPLOAD_PATHS;
use uuid::Uuid;

#[path = "common/admin_forms.rs"]
mod admin_forms;
mod common;

use admin_forms::{body_string, harness};

const MB: usize = 1024 * 1024;

#[tokio::test]
async fn a_large_multipart_body_is_refused_on_a_route_that_takes_no_upload() {
    let h = harness().await;
    let member = h.login("Mia Member", false).await;
    let filler = "x".repeat(2 * MB);

    for uri in [
        "/portal/anything",
        "/portal/profile",
        "/portal/admin/settings",
        "/portal/admin/members/import",
        "/logout",
    ] {
        let resp = h.post_as(&member, uri, &[("filler", &filler)]).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
        assert!(
            body_string(resp).await.contains("Request body too large"),
            "{uri}"
        );
    }
}

#[tokio::test]
async fn an_ordinary_multipart_form_still_passes_on_a_route_that_takes_no_upload() {
    let h = harness().await;
    let member = h.login("Mia Member", false).await;
    let filler = "x".repeat(MB / 2);

    let resp = h
        .post_as(&member, "/portal/anything", &[("filler", &filler)])
        .await;

    assert_eq!(resp.status(), StatusCode::NOT_FOUND, "reached the router");
}

#[tokio::test]
async fn every_upload_route_accepts_a_body_over_the_ordinary_form_limit() {
    let h = harness().await;
    let filler = "x".repeat(2 * MB);
    let id = Uuid::new_v4().to_string();

    for pattern in UPLOAD_PATHS {
        let uri = pattern.replace(":id", &id);
        let resp = h.post(&uri, &[("filler", &filler)]).await;
        let status = resp.status();
        let body = body_string(resp).await;
        assert!(
            status != StatusCode::PAYLOAD_TOO_LARGE && !body.contains("too large"),
            "{uri} refused a 2 MB form: {status}"
        );
    }
}
