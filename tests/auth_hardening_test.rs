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
use totp_rs::{Algorithm, Secret, TOTP};
use tower::ServiceExt;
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

/// A code for the next time step: inside the verifier's clock-skew
/// allowance, and not the one enrolment just used.
fn next_code(totp: &TOTP) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    totp.generate(now + 30)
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
            .verify_for_member(member_id, &next_code(&owners), &email)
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
        .verify_for_member(member_id, &next_code(&owners), &email)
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

// ---------------------------------------------------------------------
// A7: enrolment needs the password; a 2FA change ends other sessions
// ---------------------------------------------------------------------

async fn get_with_session(
    app: &Router,
    uri: &str,
    session: &str,
) -> (StatusCode, HeaderMap, String) {
    send(
        app,
        Request::builder()
            .uri(uri)
            .header(header::COOKIE, format!("session={session}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

/// The `session=` value a response set, if it set one.
fn session_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|v| {
            let value = v.strip_prefix("session=")?.split(';').next()?;
            (!value.is_empty()).then(|| value.to_string())
        })
}

async fn session_is_live(app: &Router, session: &str) -> bool {
    let (status, _, _) = get_with_session(app, "/portal/profile/security", session).await;
    status == StatusCode::OK
}

/// The manual-entry secret shown in the enrolment fragment.
fn shown_secret(fragment: &str) -> String {
    let start = fragment.find("break-all\">").expect("secret block") + "break-all\">".len();
    let end = fragment[start..].find('<').expect("secret end") + start;
    fragment[start..end].trim().to_string()
}

#[tokio::test]
async fn starting_enrolment_requires_the_current_password() {
    let (_pool, state, app) = harness().await;
    let (member_id, _email, _) = active_member(&state, PASSWORD).await;
    let (session, csrf) = session_and_csrf(&state, member_id).await;
    let start = "/portal/profile/security/totp/enroll/start";

    let (_, _, body) =
        post_portal_form(&app, start, &session, form(&[("csrf_token", &csrf)])).await;
    assert!(
        !body.contains("Scan this QR"),
        "no password, no secret: {body}"
    );

    let (_, _, body) = post_portal_form(
        &app,
        start,
        &session,
        form(&[
            ("csrf_token", &csrf),
            ("current_password", "Not-The-Password-1"),
        ]),
    )
    .await;
    assert!(
        !body.contains("Scan this QR"),
        "wrong password, no secret: {body}"
    );

    let (_, _, body) = post_portal_form(
        &app,
        start,
        &session,
        form(&[("csrf_token", &csrf), ("current_password", PASSWORD)]),
    )
    .await;
    assert!(body.contains("Scan this QR"), "{body}");
}

#[tokio::test]
async fn enabling_two_factor_ends_the_members_other_sessions() {
    let (_pool, state, app) = harness().await;
    let (member_id, email, _) = active_member(&state, PASSWORD).await;
    let (other_session, _) = session_and_csrf(&state, member_id).await;
    let (session, csrf) = session_and_csrf(&state, member_id).await;

    let (_, _, fragment) = post_portal_form(
        &app,
        "/portal/profile/security/totp/enroll/start",
        &session,
        form(&[("csrf_token", &csrf), ("current_password", PASSWORD)]),
    )
    .await;
    let secret = shown_secret(&fragment);
    let code = totp_for(&secret, &email).generate_current().unwrap();
    let (status, headers, body) = post_portal_form(
        &app,
        "/portal/profile/security/totp/enroll/confirm",
        &session,
        form(&[
            ("csrf_token", &csrf),
            ("secret_base32", &secret),
            ("code", &code),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Two-factor authentication enabled"), "{body}");

    assert!(
        !session_is_live(&app, &other_session).await,
        "a session opened before 2FA was enabled must not survive it"
    );
    let reissued = session_cookie(&headers).expect("the caller is handed a new session");
    assert!(session_is_live(&app, &reissued).await);
}

#[tokio::test]
async fn disabling_two_factor_ends_the_members_other_sessions() {
    let (_pool, state, app) = harness().await;
    let (member_id, email, _) = active_member(&state, PASSWORD).await;
    let totp = enrol(&state, member_id, &email).await;
    let (other_session, _) = session_and_csrf(&state, member_id).await;
    let (session, csrf) = session_and_csrf(&state, member_id).await;

    let (status, headers, _) = post_portal_form(
        &app,
        "/portal/profile/security/totp/disable",
        &session,
        form(&[("csrf_token", &csrf), ("code", &next_code(&totp))]),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!state
        .service_context
        .totp_service
        .is_enabled(member_id)
        .await
        .unwrap());

    assert!(!session_is_live(&app, &other_session).await);
    let reissued = session_cookie(&headers).expect("the caller is handed a new session");
    assert!(session_is_live(&app, &reissued).await);
}

// ---------------------------------------------------------------------
// A2: a username is never an email address
// ---------------------------------------------------------------------

async fn post_json(
    app: &Router,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, HeaderMap, String) {
    send(
        app,
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
}

async fn member_count(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM members")
        .fetch_one(pool)
        .await
        .expect("count members")
}

#[tokio::test]
async fn signup_refuses_a_username_that_is_an_email_address() {
    let (pool, state, app) = harness().await;
    let (_, victim_email, _) = active_member(&state, PASSWORD).await;
    let before = member_count(&pool).await;

    let (status, _, body) = post_json(
        &app,
        "/public/signup",
        serde_json::json!({
            "email": "someone-else@example.com",
            "username": victim_email,
            "full_name": "Some One",
            "password": "Sup3rSecret!",
        }),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(member_count(&pool).await, before, "no row may be written");
}

#[tokio::test]
async fn an_email_login_finds_the_member_with_that_email_first() {
    let (pool, state, app) = harness().await;
    let (_, victim_email, _) = active_member(&state, PASSWORD).await;

    // A row from before the username rule, spelling the victim's email.
    let (squatter, _, _) = active_member(&state, "Another-Password-77").await;
    sqlx::query("UPDATE members SET username = ? WHERE id = ?")
        .bind(&victim_email)
        .bind(squatter.to_string())
        .execute(&pool)
        .await
        .expect("plant legacy username");

    let (status, _, body) = post_json(
        &app,
        "/login",
        serde_json::json!({ "username": victim_email, "password": PASSWORD }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the member must still be able to sign in with their email: {body}"
    );
}

#[tokio::test]
async fn an_existing_username_containing_an_at_sign_still_signs_in() {
    let (pool, state, app) = harness().await;
    let (member_id, _, _) = active_member(&state, PASSWORD).await;
    sqlx::query("UPDATE members SET username = 'old@style' WHERE id = ?")
        .bind(member_id.to_string())
        .execute(&pool)
        .await
        .expect("plant legacy username");

    let (status, _, body) = post_json(
        &app,
        "/login",
        serde_json::json!({ "username": "old@style", "password": PASSWORD }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn the_repository_refuses_a_username_outside_the_allowed_characters() {
    let (pool, state, _app) = harness().await;
    for username in ["treasurer@club.org", "has space", "semi;colon", ""] {
        let result = state
            .service_context
            .member_repo
            .create(CreateMemberRequest {
                email: format!("{}@example.com", Uuid::new_v4()),
                username: username.to_string(),
                full_name: "Test User".to_string(),
                password: PASSWORD.to_string(),
                membership_type_id: None,
                ..Default::default()
            })
            .await;
        assert!(result.is_err(), "{username:?} must be refused");
    }
    assert_eq!(member_count(&pool).await, 0);
}

#[tokio::test]
async fn setup_refuses_a_username_that_is_an_email_address() {
    let pool = fresh_pool().await;
    let state = build_app_state(pool.clone()).await;
    let app = merged_router(state);

    let (status, _, body) = post_json(
        &app,
        "/setup",
        serde_json::json!({
            "org_name": "Test Org",
            "email": "admin@example.com",
            "username": "admin@example.com",
            "full_name": "Admin User",
            "password": "WizardPass1",
            "password_confirm": "WizardPass1",
        }),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(member_count(&pool).await, 0);
}

fn admin_cli_args(username: &str, password: &str) -> coterie::admin_cli::Cli {
    coterie::admin_cli::Cli {
        email: "founder@example.com".to_string(),
        username: username.to_string(),
        full_name: "Founder Person".to_string(),
        password: coterie::admin_cli::PasswordSource {
            password: Some(password.to_string()),
            password_file: None,
        },
    }
}

#[tokio::test]
async fn create_admin_refuses_a_username_that_is_an_email_address() {
    let pool = fresh_pool().await;
    let result = coterie::admin_cli::run_with_pool(
        &admin_cli_args("founder@example.com", "BootstrapPass1"),
        &pool,
    )
    .await;
    assert!(result.is_err());
    assert_eq!(member_count(&pool).await, 0);
}

// ---------------------------------------------------------------------
// A4: single-use tokens stay out of the log
// ---------------------------------------------------------------------

/// Everything a subscriber was handed, span fields and event fields
/// alike, rendered to text.
#[derive(Clone, Default)]
struct LogText(std::sync::Arc<std::sync::Mutex<String>>);

impl LogText {
    fn text(&self) -> String {
        self.0.lock().unwrap().clone()
    }
}

impl tracing::field::Visit for LogText {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let mut text = self.0.lock().unwrap();
        text.push_str(&format!("{}={:?}\n", field.name(), value));
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LogText {
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        _id: &tracing::span::Id,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        attrs.record(&mut self.clone());
    }

    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        event.record(&mut self.clone());
    }
}

fn capture_log(level: tracing::Level) -> (LogText, tracing::subscriber::DefaultGuard) {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::Layer;
    let log = LogText::default();
    let subscriber = tracing_subscriber::registry().with(
        log.clone()
            .with_filter(tracing_subscriber::filter::LevelFilter::from_level(level)),
    );
    (log, tracing::subscriber::set_default(subscriber))
}

#[tokio::test]
async fn the_request_log_records_the_path_without_the_query_string() {
    let (log, _guard) = capture_log(tracing::Level::TRACE);
    let (_pool, _state, app) = harness().await;

    for uri in [
        "/reset-password?token=RESET-TOKEN-PLAINTEXT",
        "/verify?token=VERIFY-TOKEN-PLAINTEXT",
    ] {
        send(
            &app,
            Request::builder().uri(uri).body(Body::empty()).unwrap(),
        )
        .await;
    }

    let text = log.text();
    assert!(text.contains("/reset-password"), "{text}");
    assert!(!text.contains("RESET-TOKEN-PLAINTEXT"), "{text}");
    assert!(!text.contains("VERIFY-TOKEN-PLAINTEXT"), "{text}");
}

#[tokio::test]
async fn requests_are_still_logged_at_the_default_info_level() {
    let (log, _guard) = capture_log(tracing::Level::INFO);
    let (_pool, _state, app) = harness().await;

    send(
        &app,
        Request::builder()
            .uri("/login")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    let text = log.text();
    assert!(text.contains("/login"), "{text}");
    assert!(text.contains("finished processing request"), "{text}");
}

fn reset_email() -> coterie::email::EmailMessage {
    coterie::email::EmailMessage {
        to: "member@example.com".to_string(),
        subject: "Reset your password".to_string(),
        text_body: "https://club.example/reset-password?token=RESET-TOKEN-PLAINTEXT".to_string(),
        html_body:
            "<a href=\"https://club.example/reset-password?token=RESET-TOKEN-PLAINTEXT\">reset</a>"
                .to_string(),
    }
}

#[tokio::test]
async fn log_mode_email_logs_the_envelope_but_not_the_body() {
    use coterie::email::EmailSender;
    let sender = coterie::email::LogSender::new("club@example.com".into(), "Club".into());

    let (log, guard) = capture_log(tracing::Level::INFO);
    sender.send(&reset_email()).await.unwrap();
    let text = log.text();
    assert!(text.contains("member@example.com"), "{text}");
    assert!(text.contains("Reset your password"), "{text}");
    assert!(!text.contains("RESET-TOKEN-PLAINTEXT"), "{text}");
    drop(guard);

    let (log, _guard) = capture_log(tracing::Level::DEBUG);
    sender.send(&reset_email()).await.unwrap();
    assert!(log.text().contains("RESET-TOKEN-PLAINTEXT"));
}

// ---------------------------------------------------------------------
// A5 + I12: step-up prompts have a per-account attempt limit
// ---------------------------------------------------------------------

#[tokio::test]
async fn two_factor_disable_stops_accepting_codes_after_repeated_failures() {
    let (_pool, state, app) = harness().await;
    let (member_id, email, _) = active_member(&state, PASSWORD).await;
    let totp = enrol(&state, member_id, &email).await;
    let (session, csrf) = session_and_csrf(&state, member_id).await;
    let disable = "/portal/profile/security/totp/disable";

    for _ in 0..5 {
        post_portal_form(
            &app,
            disable,
            &session,
            form(&[("csrf_token", &csrf), ("code", "000000")]),
        )
        .await;
    }
    post_portal_form(
        &app,
        disable,
        &session,
        form(&[("csrf_token", &csrf), ("code", &next_code(&totp))]),
    )
    .await;

    assert!(
        state
            .service_context
            .totp_service
            .is_enabled(member_id)
            .await
            .unwrap(),
        "after five wrong codes even the right one must be refused for the window"
    );
}

#[tokio::test]
async fn recovery_code_regeneration_stops_accepting_codes_after_repeated_failures() {
    let (_pool, state, app) = harness().await;
    let (member_id, email, _) = active_member(&state, PASSWORD).await;
    let totp = enrol(&state, member_id, &email).await;
    let (session, csrf) = session_and_csrf(&state, member_id).await;
    let regenerate = "/portal/profile/security/totp/recovery-codes/regenerate";

    for _ in 0..5 {
        post_portal_form(
            &app,
            regenerate,
            &session,
            form(&[("csrf_token", &csrf), ("code", "000000")]),
        )
        .await;
    }
    let (_, _, body) = post_portal_form(
        &app,
        regenerate,
        &session,
        form(&[("csrf_token", &csrf), ("code", &next_code(&totp))]),
    )
    .await;

    assert!(!body.contains("New recovery codes generated"), "{body}");
}

#[tokio::test]
async fn password_change_stops_checking_the_current_password_after_repeated_failures() {
    let (_pool, state, app) = harness().await;
    let (member_id, _email, _) = active_member(&state, PASSWORD).await;
    let (session, csrf) = session_and_csrf(&state, member_id).await;
    let new_password = "Brand-New-Passw0rd";
    let attempt = |current: &str| {
        form(&[
            ("csrf_token", &csrf),
            ("current_password", current),
            ("new_password", new_password),
            ("confirm_password", new_password),
        ])
    };

    for _ in 0..5 {
        post_portal_form(
            &app,
            "/portal/profile/password",
            &session,
            attempt("Not-The-Password-1"),
        )
        .await;
    }
    let (_, _, body) = post_portal_form(
        &app,
        "/portal/profile/password",
        &session,
        attempt(PASSWORD),
    )
    .await;

    assert!(!body.contains("Password updated successfully"), "{body}");
}

#[tokio::test]
async fn a_six_digit_code_is_never_compared_against_the_recovery_codes() {
    use coterie::auth::recovery_codes;
    let (pool, state, _app) = harness().await;
    let (member_id, _email, _) = active_member(&state, PASSWORD).await;
    let codes = recovery_codes::issue_for_member(&pool, member_id)
        .await
        .unwrap();

    // The comparison needs the stored hashes. With the pool closed, an
    // input that gets as far as comparing is an error; one refused on
    // its shape is a plain "no".
    let closed = fresh_pool().await;
    closed.close().await;
    for not_a_recovery_code in [
        "123456",
        "123 456",
        "",
        "ABCD-EFGH-JKM",
        "ABCD-EFGH-JKMN-PQRS",
    ] {
        assert!(
            matches!(
                recovery_codes::try_consume(&closed, member_id, not_a_recovery_code).await,
                Ok(false)
            ),
            "{not_a_recovery_code:?} must be refused before any lookup"
        );
    }
    assert!(recovery_codes::try_consume(&closed, member_id, &codes[0])
        .await
        .is_err());

    let typed = codes[0].to_lowercase().replace('-', " ");
    assert!(recovery_codes::try_consume(&pool, member_id, &typed)
        .await
        .unwrap());
}

// ---------------------------------------------------------------------
// A6: the login second factor is budgeted per member and used once
// ---------------------------------------------------------------------

/// Pass the password step for an enrolled member and return the
/// `pending_login` cookie value that carries them to the second step.
async fn pending_login(app: &Router, identifier: &str, password: &str) -> String {
    let (_, headers, body) = post_json(
        app,
        "/login",
        serde_json::json!({ "username": identifier, "password": password }),
    )
    .await;
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|v| {
            let value = v.strip_prefix("pending_login=")?.split(';').next()?;
            (!value.is_empty()).then(|| value.to_string())
        })
        .unwrap_or_else(|| panic!("no pending_login cookie: {body}"))
}

async fn post_login_totp(app: &Router, pending: &str, code: &str) -> StatusCode {
    send(
        app,
        Request::builder()
            .method("POST")
            .uri("/login/totp")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, format!("pending_login={pending}"))
            .body(Body::from(serde_json::json!({ "code": code }).to_string()))
            .unwrap(),
    )
    .await
    .0
}

#[tokio::test]
async fn a_totp_code_that_was_accepted_is_not_accepted_again() {
    let (_pool, state, app) = harness().await;
    let (member_id, email, _) = active_member(&state, PASSWORD).await;
    let totp = enrol(&state, member_id, &email).await;
    let code = next_code(&totp);

    let first = pending_login(&app, &email, PASSWORD).await;
    assert_eq!(post_login_totp(&app, &first, &code).await, StatusCode::OK);

    let second = pending_login(&app, &email, PASSWORD).await;
    assert_eq!(
        post_login_totp(&app, &second, &code).await,
        StatusCode::UNAUTHORIZED,
        "the same code must not complete a second login"
    );
}

#[tokio::test]
async fn the_code_that_confirmed_enrolment_cannot_be_replayed_at_login() {
    let (_pool, state, app) = harness().await;
    let (member_id, email, _) = active_member(&state, PASSWORD).await;
    let totp_service = &state.service_context.totp_service;
    let init = totp_service.begin_enrollment(&email).expect("begin");
    let enrolment_code = totp_for(&init.secret_base32, &email)
        .generate_current()
        .unwrap();
    assert!(totp_service
        .confirm_enrollment(member_id, &init.secret_base32, &enrolment_code, &email)
        .await
        .unwrap());

    let pending = pending_login(&app, &email, PASSWORD).await;
    assert_eq!(
        post_login_totp(&app, &pending, &enrolment_code).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn signing_in_under_another_identifier_does_not_refill_the_second_factor_budget() {
    let (_pool, state, app) = harness().await;
    let (member_id, email, username) = active_member(&state, PASSWORD).await;
    let totp = enrol(&state, member_id, &email).await;

    let by_username = pending_login(&app, &username, PASSWORD).await;
    for _ in 0..5 {
        assert_eq!(
            post_login_totp(&app, &by_username, "000000").await,
            StatusCode::UNAUTHORIZED
        );
    }

    let by_email = pending_login(&app, &email, PASSWORD).await;
    assert_eq!(
        post_login_totp(&app, &by_email, &next_code(&totp)).await,
        StatusCode::TOO_MANY_REQUESTS,
        "five wrong codes close the second factor for the member, however they sign in"
    );
}

// ---------------------------------------------------------------------
// A8: forgot-password does not wait on the mail, and keeps one live link
// ---------------------------------------------------------------------

/// Records what it is asked to send, after waiting for a permit when
/// `gate` is set — a stand-in for a slow SMTP server.
#[derive(Default)]
struct RecordingSender {
    bodies: std::sync::Mutex<Vec<String>>,
    gate: Option<tokio::sync::Semaphore>,
}

#[async_trait::async_trait]
impl coterie::email::EmailSender for RecordingSender {
    async fn send(&self, message: &coterie::email::EmailMessage) -> coterie::error::Result<()> {
        if let Some(gate) = &self.gate {
            gate.acquire().await.expect("gate open").forget();
        }
        self.bodies.lock().unwrap().push(message.text_body.clone());
        Ok(())
    }
}

async fn harness_with_sender(
    sender: std::sync::Arc<RecordingSender>,
) -> (SqlitePool, AppState, Router) {
    let pool = fresh_pool().await;
    let state = common::build_app_state_with_email_sender(pool.clone(), None, sender).await;
    state
        .admin_exists_observed
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let app = merged_router(state.clone());
    (pool, state, app)
}

async fn post_form(app: &Router, uri: &str, body: String) -> (StatusCode, HeaderMap, String) {
    send(
        app,
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap(),
    )
    .await
}

fn reset_token_in(body: &str) -> String {
    let start = body.find("token=").expect("reset link") + "token=".len();
    body[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect()
}

#[tokio::test]
async fn forgot_password_answers_without_waiting_for_the_email() {
    let sender = std::sync::Arc::new(RecordingSender {
        gate: Some(tokio::sync::Semaphore::new(0)),
        ..Default::default()
    });
    let (_pool, state, app) = harness_with_sender(sender.clone()).await;
    let (_, email, _) = active_member(&state, PASSWORD).await;

    let answered = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        post_form(&app, "/forgot-password", form(&[("email", &email)])),
    )
    .await;
    let (status, _, _) = answered.expect("the response must not wait on the mail server");
    assert_eq!(status, StatusCode::OK);
    assert!(sender.bodies.lock().unwrap().is_empty());

    sender.gate.as_ref().unwrap().add_permits(1);
    state.service_context.integration_manager.flush().await;
    assert_eq!(
        sender.bodies.lock().unwrap().len(),
        1,
        "the email still goes out"
    );
}

#[tokio::test]
async fn requesting_a_new_reset_link_retires_the_earlier_one() {
    let sender = std::sync::Arc::new(RecordingSender::default());
    let (_pool, state, app) = harness_with_sender(sender.clone()).await;
    let (_, email, _) = active_member(&state, PASSWORD).await;

    for _ in 0..2 {
        post_form(&app, "/forgot-password", form(&[("email", &email)])).await;
        state.service_context.integration_manager.flush().await;
    }
    let tokens: Vec<String> = sender
        .bodies
        .lock()
        .unwrap()
        .iter()
        .map(|body| reset_token_in(body))
        .collect();
    assert_eq!(tokens.len(), 2);

    let reset = |token: &str| {
        form(&[
            ("token", token),
            ("new_password", "Brand-New-Passw0rd"),
            ("confirm_password", "Brand-New-Passw0rd"),
        ])
    };
    let (status, _, _) = post_form(&app, "/reset-password", reset(&tokens[0])).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the first link must stop working once a second is issued"
    );
    let (status, _, _) = post_form(&app, "/reset-password", reset(&tokens[1])).await;
    assert_eq!(status, StatusCode::OK);
}

// ---------------------------------------------------------------------
// A10 / I7: the first admin is created before first start, with a
// password that meets the policy
// ---------------------------------------------------------------------

#[tokio::test]
async fn create_admin_applies_the_password_policy() {
    for weak in [
        "short1A",
        "alllowercase123",
        "ALLUPPERCASE123",
        "NoDigitsAtAll",
    ] {
        let pool = fresh_pool().await;
        let result =
            coterie::admin_cli::run_with_pool(&admin_cli_args("founder", weak), &pool).await;
        assert!(result.is_err(), "{weak:?} must be refused");
        assert_eq!(member_count(&pool).await, 0);
    }

    let pool = fresh_pool().await;
    coterie::admin_cli::run_with_pool(&admin_cli_args("founder", "BootstrapPass1"), &pool)
        .await
        .expect("a password that meets the policy is accepted");
    assert_eq!(member_count(&pool).await, 1);
}

#[test]
fn manual_install_instructions_create_the_admin_before_the_first_start() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for (file, start) in [
        ("deploy/release-deploy.sh", "systemctl start coterie"),
        ("deploy/install.sh", "systemctl enable --now coterie"),
        (
            "docs/deploy/DEPLOY-DIGITALOCEAN.md",
            "\nsystemctl enable --now coterie",
        ),
        (
            "docs/deploy/DEPLOY-AWS.md",
            "systemctl enable --now coterie",
        ),
        ("docs/deploy/DEPLOY-ALPINE.md", "rc-service coterie start"),
    ] {
        let text = std::fs::read_to_string(root.join(file)).expect("read instructions");
        let create = text
            .find("create_admin --email")
            .unwrap_or_else(|| panic!("{file} never runs create_admin"));
        let first_start = text
            .find(start)
            .unwrap_or_else(|| panic!("{file} no longer starts the service with {start:?}"));
        assert!(
            create < first_start,
            "{file} must create the admin before it starts the service"
        );
    }
}

// ---------------------------------------------------------------------
// I2: the login handlers refuse a request from another origin
// ---------------------------------------------------------------------

async fn post_json_with(
    app: &Router,
    uri: &str,
    extra: &[(header::HeaderName, &str)],
    body: serde_json::Value,
) -> (StatusCode, HeaderMap, String) {
    let mut request = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    for (name, value) in extra {
        request = request.header(name, *value);
    }
    send(app, request.body(Body::from(body.to_string())).unwrap()).await
}

#[tokio::test]
async fn password_login_refuses_a_foreign_origin_on_both_surfaces() {
    let (_pool, state, app) = harness().await;
    let (_, email, _) = active_member(&state, PASSWORD).await;
    let foreign = [(header::ORIGIN, "https://evil.example")];
    let web = serde_json::json!({ "username": email, "password": PASSWORD });
    let api = serde_json::json!({ "email": email, "password": PASSWORD });

    let (status, headers, _) = post_json_with(&app, "/login", &foreign, web.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(session_cookie(&headers).is_none());

    let (status, headers, _) = post_json_with(&app, "/auth/login", &foreign, api.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(session_cookie(&headers).is_none());

    // `Origin: null` (sandboxed frame, some redirects) is not this site.
    let (status, _, _) =
        post_json_with(&app, "/login", &[(header::ORIGIN, "null")], web.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // No Origin, but a Referer that gives the page away.
    let (status, _, _) = post_json_with(
        &app,
        "/login",
        &[(header::REFERER, "https://evil.example/landing")],
        web.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The site's own origin (the test configuration's base_url), and a
    // request addressed to the host its Origin names, are both fine.
    let (status, _, body) = post_json_with(
        &app,
        "/login",
        &[(header::ORIGIN, "http://127.0.0.1")],
        web.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, body) = post_json_with(
        &app,
        "/auth/login",
        &[
            (header::ORIGIN, "http://localhost:8080"),
            (header::HOST, "localhost:8080"),
        ],
        api,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn the_second_factor_step_refuses_a_foreign_origin_on_both_surfaces() {
    let (pool, state, app) = harness().await;
    let (member_id, email, _) = active_member(&state, PASSWORD).await;
    let totp = enrol(&state, member_id, &email).await;
    let code = next_code(&totp);

    for uri in ["/login/totp", "/auth/login/totp"] {
        let pending = pending_login(&app, &email, PASSWORD).await;
        let cookie = format!("pending_login={pending}");
        let (status, headers, _) = post_json_with(
            &app,
            uri,
            &[
                (header::ORIGIN, "https://evil.example"),
                (header::COOKIE, &cookie),
            ],
            serde_json::json!({ "code": code }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
        assert!(session_cookie(&headers).is_none(), "{uri}");
    }

    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE member_id = ?")
        .bind(member_id.to_string())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sessions, 0);
}

// ---------------------------------------------------------------------
// I3: per-member and token-bearing responses are not cacheable
// ---------------------------------------------------------------------

fn cache_control(headers: &HeaderMap) -> &str {
    headers
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

#[tokio::test]
async fn authenticated_portal_responses_are_marked_no_store() {
    let (_pool, state, app) = harness().await;
    let (member_id, email, _) = active_member(&state, PASSWORD).await;
    let totp = enrol(&state, member_id, &email).await;
    let (session, csrf) = session_and_csrf(&state, member_id).await;

    for uri in [
        "/portal/dashboard",
        "/portal/profile",
        "/portal/profile/security",
        "/portal/payments/methods",
    ] {
        let (status, headers, _) = get_with_session(&app, uri, &session).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(cache_control(&headers), "no-store", "{uri}");
    }

    // The fragment that shows the recovery codes, once.
    let (_, headers, body) = post_portal_form(
        &app,
        "/portal/profile/security/totp/recovery-codes/regenerate",
        &session,
        form(&[("csrf_token", &csrf), ("code", &next_code(&totp))]),
    )
    .await;
    assert!(body.contains("New recovery codes generated"), "{body}");
    assert_eq!(cache_control(&headers), "no-store");
}

#[tokio::test]
async fn the_reset_password_form_is_marked_no_store() {
    let (_pool, _state, app) = harness().await;

    let (status, headers, _) = send(
        &app,
        Request::builder()
            .uri("/reset-password?token=RESET-TOKEN-PLAINTEXT")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cache_control(&headers), "no-store");

    // Re-rendered with an error, the form still carries the token.
    let (status, headers, body) = post_form(
        &app,
        "/reset-password",
        form(&[
            ("token", "RESET-TOKEN-PLAINTEXT"),
            ("new_password", "Brand-New-Passw0rd"),
            ("confirm_password", "Different-Passw0rd"),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("RESET-TOKEN-PLAINTEXT"));
    assert_eq!(cache_control(&headers), "no-store");
}

// ---------------------------------------------------------------------
// I10: a half-finished login does not outlive the password it used
// ---------------------------------------------------------------------

#[tokio::test]
async fn a_password_change_cancels_a_login_waiting_on_its_second_factor() {
    let (_pool, state, app) = harness().await;
    let (member_id, email, _) = active_member(&state, PASSWORD).await;
    let totp = enrol(&state, member_id, &email).await;
    let pending = pending_login(&app, &email, PASSWORD).await;

    let (session, csrf) = session_and_csrf(&state, member_id).await;
    let (_, _, body) = post_portal_form(
        &app,
        "/portal/profile/password",
        &session,
        form(&[
            ("csrf_token", &csrf),
            ("current_password", PASSWORD),
            ("new_password", "Brand-New-Passw0rd"),
            ("confirm_password", "Brand-New-Passw0rd"),
        ]),
    )
    .await;
    assert!(body.contains("Password updated successfully"), "{body}");

    assert_eq!(
        post_login_totp(&app, &pending, &next_code(&totp)).await,
        StatusCode::UNAUTHORIZED,
        "a login begun with the old password must not be completable"
    );
}

#[tokio::test]
async fn a_password_reset_cancels_a_login_waiting_on_its_second_factor() {
    let (pool, state, app) = harness().await;
    let (member_id, email, _) = active_member(&state, PASSWORD).await;
    let totp = enrol(&state, member_id, &email).await;
    let pending = pending_login(&app, &email, PASSWORD).await;

    let token = coterie::auth::email_tokens::create_password_reset_token(
        &pool,
        member_id,
        chrono::Duration::hours(1),
    )
    .await
    .unwrap()
    .token;
    let (status, _, _) = post_form(
        &app,
        "/reset-password",
        form(&[
            ("token", &token),
            ("new_password", "Brand-New-Passw0rd"),
            ("confirm_password", "Brand-New-Passw0rd"),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    assert_eq!(
        post_login_totp(&app, &pending, &next_code(&totp)).await,
        StatusCode::UNAUTHORIZED
    );
}
