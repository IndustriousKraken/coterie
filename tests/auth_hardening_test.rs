//! Regression tests for the account-security hardening pass: second
//! factor enrolment and step-up, identifier rules, attempt limits,
//! token hygiene, and the response headers that go with them.
//!
//! Run with: cargo test --features test-utils --test auth_hardening_test

use axum::{
    body::{to_bytes, Body},
    http::{header, HeaderMap, Request, StatusCode},
    Router,
};
use coterie::{
    api::state::AppState,
    domain::{CreateMemberRequest, MemberStatus, UpdateMemberRequest},
};
use sqlx::SqlitePool;
use tower::ServiceExt;
use totp_rs::{Algorithm, Secret, TOTP};
use uuid::Uuid;

mod common;
use common::{build_app_state, fresh_pool, merged_router};

const PASSWORD: &str = "Correct-Horse-9-Battery";

async fn harness() -> (SqlitePool, AppState, Router) {
    let pool = fresh_pool().await;
    let state = build_app_state(pool.clone()).await;
    state
        .admin_exists_observed
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let app = merged_router(state.clone());
    (pool, state, app)
}

async fn active_member(state: &AppState, password: &str) -> (Uuid, String, String) {
    let suffix = Uuid::new_v4();
    let email = format!("u-{suffix}@example.com");
    let username = format!("u_{}", suffix.simple());
    let member = state
        .service_context
        .member_repo
        .create(CreateMemberRequest {
            email: email.clone(),
            username: username.clone(),
            full_name: "Test User".to_string(),
            password: password.to_string(),
            membership_type_id: None,
            ..Default::default()
        })
        .await
        .expect("create member");
    state
        .service_context
        .member_repo
        .update(
            member.id,
            UpdateMemberRequest {
                status: Some(MemberStatus::Active),
                ..Default::default()
            },
        )
        .await
        .expect("activate member");
    (member.id, email, username)
}

async fn session_and_csrf(state: &AppState, member_id: Uuid) -> (String, String) {
    let (session, token) = state
        .service_context
        .auth_service
        .create_session(member_id, 24)
        .await
        .expect("create session");
    let csrf = state
        .service_context
        .csrf_service
        .generate_token(&session.id)
        .await
        .expect("csrf token");
    (token, csrf)
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={}", urlencode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let resp = app.clone().oneshot(request).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn post_portal_form(
    app: &Router,
    uri: &str,
    session: &str,
    body: String,
) -> (StatusCode, HeaderMap, String) {
    send(
        app,
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, format!("session={session}"))
            .body(Body::from(body))
            .unwrap(),
    )
    .await
}

fn totp_for(secret_base32: &str, email: &str) -> TOTP {
    TOTP::new(
        Algorithm::SHA1,
        6,
        1,
        30,
        Secret::Encoded(secret_base32.to_string())
            .to_bytes()
            .expect("decode secret"),
        Some("Coterie".to_string()),
        email.to_string(),
    )
    .expect("totp")
}

/// Enrol `member_id` through the service and return the authenticator
/// that now belongs to the account.
async fn enrol(state: &AppState, member_id: Uuid, email: &str) -> TOTP {
    let totp_service = &state.service_context.totp_service;
    let init = totp_service.begin_enrollment(email).expect("begin");
    let totp = totp_for(&init.secret_base32, email);
    let code = totp.generate_current().expect("code");
    assert!(totp_service
        .confirm_enrollment(member_id, &init.secret_base32, &code, email)
        .await
        .expect("confirm"));
    totp
}

// ---------------------------------------------------------------------
// A1: enrolment only ever turns 2FA on
// ---------------------------------------------------------------------

#[tokio::test]
async fn enrol_confirm_refuses_an_account_that_already_has_two_factor() {
    let (_pool, state, app) = harness().await;
    let (member_id, email, _) = active_member(&state, PASSWORD).await;
    let owners = enrol(&state, member_id, &email).await;
    let totp_service = &state.service_context.totp_service;

    let other = totp_service.begin_enrollment(&email).expect("begin");
    let others = totp_for(&other.secret_base32, &email);

    let (session, csrf) = session_and_csrf(&state, member_id).await;
    let (_, _, body) = post_portal_form(
        &app,
        "/portal/profile/security/totp/enroll/confirm",
        &session,
        form(&[
            ("csrf_token", &csrf),
            ("secret_base32", &other.secret_base32),
            ("code", &others.generate_current().unwrap()),
        ]),
    )
    .await;

    assert!(
        body.contains("already enabled"),
        "an enrolled account must be told so, not re-enrolled: {body}"
    );
    assert!(
        !body.contains("recovery codes"),
        "no recovery codes may be issued: {body}"
    );
    assert!(
        !totp_service
            .verify_for_member(member_id, &others.generate_current().unwrap(), &email)
            .await
            .unwrap(),
        "the submitted secret must not have replaced the stored one"
    );
    assert!(
        totp_service
            .verify_for_member(member_id, &owners.generate_current().unwrap(), &email)
            .await
            .unwrap(),
        "the owner's authenticator must still work"
    );
}

#[tokio::test]
async fn confirm_enrollment_never_overwrites_an_existing_secret() {
    let (_pool, state, _app) = harness().await;
    let (member_id, email, _) = active_member(&state, PASSWORD).await;
    let owners = enrol(&state, member_id, &email).await;
    let totp_service = &state.service_context.totp_service;

    let other = totp_service.begin_enrollment(&email).expect("begin");
    let others = totp_for(&other.secret_base32, &email);
    let replaced = totp_service
        .confirm_enrollment(
            member_id,
            &other.secret_base32,
            &others.generate_current().unwrap(),
            &email,
        )
        .await
        .expect("confirm");

    assert!(!replaced, "a second enrolment must report failure");
    assert!(totp_service
        .verify_for_member(member_id, &owners.generate_current().unwrap(), &email)
        .await
        .unwrap());
}

#[tokio::test]
async fn enrol_confirm_only_accepts_the_secret_this_session_was_issued() {
    let (_pool, state, app) = harness().await;
    let (member_id, email, _) = active_member(&state, PASSWORD).await;
    let totp_service = &state.service_context.totp_service;
    let (session, csrf) = session_and_csrf(&state, member_id).await;

    // A secret the server never issued to this session, with a valid
    // code for it: nothing to confirm.
    let foreign = totp_service.begin_enrollment(&email).expect("begin");
    let (_, _, body) = post_portal_form(
        &app,
        "/portal/profile/security/totp/enroll/confirm",
        &session,
        form(&[
            ("csrf_token", &csrf),
            ("secret_base32", &foreign.secret_base32),
            (
                "code",
                &totp_for(&foreign.secret_base32, &email)
                    .generate_current()
                    .unwrap(),
            ),
        ]),
    )
    .await;
    assert!(!body.contains("recovery codes"), "{body}");
    assert!(!totp_service.is_enabled(member_id).await.unwrap());
}
