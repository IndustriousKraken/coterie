//! Integration tests for the pay-at-signup funnel (see the `pay-at-signup`
//! and `signup-verify-email-before-checkout` OpenSpec changes). In
//! `membership.signup_mode=payment`, `/public/signup` creates the Pending
//! member and queues the verification email but does NOT reach Stripe; the
//! Checkout session is initiated only when the member verifies their email
//! (or, for an already-verified member, via the abandoned-checkout retry).
//! A completed membership payment then activates the Pending member.

use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::Response,
    Router,
};
use chrono::Duration;
use coterie::{
    api::middleware::bot_challenge::{BotChallengeVerifier, VerifyError},
    integrations::{Integration, IntegrationEvent},
    payments::{fake_gateway::FakeStripeGateway, StripeClient, StripeHandle},
    repository::{SqliteMemberRepository, SqlitePaymentRepository},
};
use sqlx::SqlitePool;
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{build_app_state_custom, fresh_pool};

// ---------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------

const PAID_SLUG: &str = "paid-tier";
const FREE_SLUG: &str = "free-tier";

async fn set_signup_mode(pool: &SqlitePool, mode: &str) {
    let updated =
        sqlx::query("UPDATE app_settings SET value = ? WHERE key = 'membership.signup_mode'")
            .bind(mode)
            .execute(pool)
            .await
            .expect("update signup_mode")
            .rows_affected();
    assert_eq!(
        updated, 1,
        "membership.signup_mode row must be seeded by migration 037"
    );
}

async fn insert_membership_type(pool: &SqlitePool, slug: &str, fee_cents: i32) {
    sqlx::query(
        "INSERT INTO membership_types \
           (id, name, slug, description, sort_order, is_active, fee_cents, billing_period, \
            created_at, updated_at) \
         VALUES (?, ?, ?, 'test tier', 50, 1, ?, 'monthly', datetime('now'), datetime('now'))",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(slug)
    .bind(slug)
    .bind(fee_cents)
    .execute(pool)
    .await
    .expect("insert membership type");
}

/// AppState wired with a FakeStripeGateway-backed StripeClient, so the
/// handler's `Option<Arc<StripeClient>>` extractor sees a configured
/// Stripe surface without network access.
async fn state_with_fake_stripe(
    pool: &SqlitePool,
    verifier: Option<Arc<dyn BotChallengeVerifier>>,
) -> (coterie::api::state::AppState, Arc<FakeStripeGateway>) {
    let fake = Arc::new(FakeStripeGateway::new());
    let gw: Arc<dyn coterie::payments::gateway::StripeGateway> = fake.clone();
    let client = StripeClient::with_gateway(
        gw,
        Arc::new(SqlitePaymentRepository::new(pool.clone())),
        Arc::new(SqliteMemberRepository::new(pool.clone())),
    );
    let handle = Arc::new(StripeHandle::preloaded(Some(Arc::new(client)), None));
    let state = build_app_state_custom(pool.clone(), Some(handle), verifier).await;
    (state, fake)
}

fn signup_body(email: &str, username: &str, slug: &str) -> serde_json::Value {
    serde_json::json!({
        "email": email,
        "username": username,
        "full_name": "Pay AtSignup",
        "password": "Sup3rSecretPw!",
        "membership_type_slug": slug,
    })
}

async fn post_signup(app: Router, body: &serde_json::Value) -> (StatusCode, serde_json::Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/public/signup")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

/// Like `post_signup` but returns the raw response body so callers can
/// assert two 409s are byte-identical.
async fn post_signup_raw(app: Router, body: &serde_json::Value) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri("/public/signup")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn member_status(pool: &SqlitePool, email: &str) -> String {
    sqlx::query_scalar("SELECT status FROM members WHERE email = ?")
        .bind(email)
        .fetch_one(pool)
        .await
        .expect("member status")
}

async fn member_id_of(pool: &SqlitePool, email: &str) -> Uuid {
    let id: String = sqlx::query_scalar("SELECT id FROM members WHERE email = ?")
        .bind(email)
        .fetch_one(pool)
        .await
        .expect("member id");
    Uuid::parse_str(&id).unwrap()
}

/// Flip a member's email to verified without going through the /verify
/// endpoint — retry-path tests need a verified member but don't exercise
/// the verify handler itself.
async fn mark_verified(pool: &SqlitePool, email: &str) {
    let updated =
        sqlx::query("UPDATE members SET email_verified_at = datetime('now') WHERE email = ?")
            .bind(email)
            .execute(pool)
            .await
            .expect("mark verified")
            .rows_affected();
    assert_eq!(updated, 1, "exactly one member row marked verified");
}

/// Mint a real verification token for a member and return the plaintext —
/// the /verify endpoint only accepts the plaintext the email would carry,
/// which the DB (hashes only) can't reconstruct.
async fn verification_token(pool: &SqlitePool, member_id: Uuid) -> String {
    coterie::auth::email_tokens::create_verification_token(pool, member_id, Duration::hours(24))
        .await
        .expect("create verification token")
        .token
}

async fn verification_token_count(pool: &SqlitePool, member_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM email_verification_tokens WHERE member_id = ?")
        .bind(member_id.to_string())
        .fetch_one(pool)
        .await
        .expect("token count")
}

/// GET /verify?token=… against the web routes (which share `state`'s pool).
async fn get_verify(web: Router, token: &str) -> Response {
    let req = Request::builder()
        .method("GET")
        .uri(format!("/verify?token={token}"))
        .body(Body::empty())
        .unwrap();
    web.oneshot(req).await.unwrap()
}

fn create_checkout_sessions(fake: &FakeStripeGateway) -> usize {
    fake.count_where(|c| {
        matches!(
            c,
            coterie::payments::fake_gateway::FakeCall::CreateCheckoutSession(_)
        )
    })
}

// ---------------------------------------------------------------------
// 4.1 Approval mode (default) — regression: unchanged, no checkout
// ---------------------------------------------------------------------

#[tokio::test]
async fn approval_mode_default_creates_pending_without_checkout() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    let (state, fake) = state_with_fake_stripe(&pool, None).await;
    let app = coterie::api::create_app(state);

    let (status, json) = post_signup(app, &signup_body("a@x.com", "alpha", PAID_SLUG)).await;

    assert_eq!(status, StatusCode::CREATED);
    assert!(
        json.get("checkout_url").is_none(),
        "approval mode must not return a checkout URL (got {json})"
    );
    assert_eq!(member_status(&pool, "a@x.com").await, "Pending");
    assert!(
        fake.calls().is_empty(),
        "approval mode must not touch Stripe"
    );
}

// ---------------------------------------------------------------------
// 4.1 Payment mode — signup DEFERS checkout: no URL, no Stripe, no
//     pending payment row. The Stripe surface waits for email verification.
// ---------------------------------------------------------------------

#[tokio::test]
async fn payment_mode_signup_defers_checkout_no_stripe() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    set_signup_mode(&pool, "payment").await;
    let (state, fake) = state_with_fake_stripe(&pool, None).await;
    let app = coterie::api::create_app(state);

    let (status, json) = post_signup(app, &signup_body("b@x.com", "bravo", PAID_SLUG)).await;

    assert_eq!(status, StatusCode::CREATED, "body: {json}");
    assert!(
        json.get("checkout_url").is_none(),
        "payment-mode signup must NOT return a checkout URL (got {json})"
    );
    assert!(
        json["message"]
            .as_str()
            .unwrap_or_default()
            .to_lowercase()
            .contains("verify"),
        "the success message tells the caller to verify their email: {json}"
    );
    assert_eq!(member_status(&pool, "b@x.com").await, "Pending");

    // The whole point: no Stripe customer and no Checkout session are
    // created at signup time, and there is no pending payment row yet.
    assert!(
        fake.calls().is_empty(),
        "signup must not touch Stripe before the email is verified"
    );
    let payments: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM payments")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(payments, 0, "no pending payment row is written at signup");
}

// ---------------------------------------------------------------------
// 4.2 Verifying a Pending, unpaid, payment-mode, fee>0 member initiates
//     the Checkout session (portal metadata contract) and redirects to it.
// ---------------------------------------------------------------------

#[tokio::test]
async fn verifying_paid_signup_opens_checkout_with_contract_metadata() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    set_signup_mode(&pool, "payment").await;
    let (state, fake) = state_with_fake_stripe(&pool, None).await;
    let app = coterie::api::create_app(state.clone());
    let web = coterie::web::create_web_routes(state);

    let (status, _json) = post_signup(app, &signup_body("v@x.com", "victor", PAID_SLUG)).await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(fake.calls().is_empty(), "signup created no Stripe session");

    let member_id = member_id_of(&pool, "v@x.com").await;
    let token = verification_token(&pool, member_id).await;
    let resp = get_verify(web, &token).await;

    // Verification redirects the member into the Stripe Checkout session.
    assert_eq!(
        resp.status(),
        StatusCode::SEE_OTHER,
        "verifying a paid signup redirects to checkout"
    );
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .expect("redirect Location header");
    assert!(!location.is_empty(), "redirect target is the checkout URL");

    // Email is marked verified; the member is still Pending (payment pending).
    let verified: Option<String> =
        sqlx::query_scalar("SELECT email_verified_at FROM members WHERE email = 'v@x.com'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(verified.is_some(), "email is marked verified");
    assert_eq!(member_status(&pool, "v@x.com").await, "Pending");

    // The Checkout session carries the portal metadata contract, and a
    // pending payment row now exists for the webhook to complete.
    let calls = fake.calls();
    let session = calls
        .iter()
        .find_map(|c| match c {
            coterie::payments::fake_gateway::FakeCall::CreateCheckoutSession(input) => Some(input),
            _ => None,
        })
        .expect("a checkout session was created at verification");
    assert_eq!(
        session.metadata.get("payment_type").map(String::as_str),
        Some("membership"),
    );
    assert_eq!(
        session
            .metadata
            .get("membership_type_slug")
            .map(String::as_str),
        Some(PAID_SLUG),
    );
    assert_eq!(
        session.metadata.get("member_id").map(String::as_str),
        Some(member_id.to_string().as_str()),
    );
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM payments WHERE member_id = ? AND status = 'Pending'",
    )
    .bind(member_id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending, 1);
}

/// The return addresses handed to Stripe for a signup checkout, after
/// `success` and `cancel` are stored as the operator's settings.
async fn signup_checkout_return_urls(success: &str, cancel: &str) -> (String, String) {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    set_signup_mode(&pool, "payment").await;
    for (key, value) in [
        ("stripe.success_url", success),
        ("stripe.cancel_url", cancel),
    ] {
        sqlx::query("UPDATE app_settings SET value = ? WHERE key = ?")
            .bind(value)
            .bind(key)
            .execute(&pool)
            .await
            .expect("store return address");
    }
    let (state, fake) = state_with_fake_stripe(&pool, None).await;
    let app = coterie::api::create_app(state.clone());
    let web = coterie::web::create_web_routes(state);

    post_signup(app, &signup_body("v@x.com", "victor", PAID_SLUG)).await;
    let token = verification_token(&pool, member_id_of(&pool, "v@x.com").await).await;
    get_verify(web, &token).await;

    fake.calls()
        .into_iter()
        .find_map(|c| match c {
            coterie::payments::fake_gateway::FakeCall::CreateCheckoutSession(input) => {
                Some((input.success_url, input.cancel_url))
            }
            _ => None,
        })
        .expect("a checkout session was created at verification")
}

/// Stripe refuses a session whose return address is not a full URL, and
/// the address the migrations once seeded was a path.
#[tokio::test]
async fn a_fresh_install_has_no_return_address_set() {
    let pool = fresh_pool().await;
    let seeded: Vec<String> = sqlx::query_scalar(
        "SELECT value FROM app_settings WHERE key IN ('stripe.success_url', 'stripe.cancel_url')",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(seeded, ["", ""], "no return address is set out of the box");
}

#[tokio::test]
async fn a_relative_return_address_falls_back_to_the_portal_pages() {
    let (success, cancel) = signup_checkout_return_urls("/payment/success", "welcome").await;

    assert!(success.starts_with("http"), "{success}");
    assert!(success.ends_with("/portal/payments/success"), "{success}");
    assert!(cancel.starts_with("http"), "{cancel}");
    assert!(cancel.ends_with("/portal/payments/cancel"), "{cancel}");
}

#[tokio::test]
async fn an_absolute_return_address_is_used_as_set() {
    let (success, cancel) =
        signup_checkout_return_urls("https://example.org/welcome", "https://example.org/join")
            .await;

    assert_eq!(success, "https://example.org/welcome");
    assert_eq!(cancel, "https://example.org/join");
}

// ---------------------------------------------------------------------
// 4.3 Approval-mode / fee-0 verification stays in the approval funnel:
//     verified + awaiting-review, no checkout.
// ---------------------------------------------------------------------

#[tokio::test]
async fn approval_mode_verification_awaits_review_no_checkout() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    // Default signup mode is approval.
    let (state, fake) = state_with_fake_stripe(&pool, None).await;
    let app = coterie::api::create_app(state.clone());
    let web = coterie::web::create_web_routes(state);

    let (status, _json) = post_signup(app, &signup_body("ar@x.com", "arthur", PAID_SLUG)).await;
    assert_eq!(status, StatusCode::CREATED);

    let member_id = member_id_of(&pool, "ar@x.com").await;
    let token = verification_token(&pool, member_id).await;
    let resp = get_verify(web, &token).await;

    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "approval-mode verification renders the awaiting-review page, not a redirect"
    );
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&body);
    assert!(
        html.contains("review your account"),
        "awaiting-review copy is shown: {html}"
    );

    let verified: Option<String> =
        sqlx::query_scalar("SELECT email_verified_at FROM members WHERE email = 'ar@x.com'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(verified.is_some(), "email is marked verified");
    assert!(
        fake.calls().is_empty(),
        "approval-mode verification must not create a checkout session"
    );
}

#[tokio::test]
async fn payment_mode_fee0_verification_awaits_review_no_checkout() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, FREE_SLUG, 0).await;
    set_signup_mode(&pool, "payment").await;
    let (state, fake) = state_with_fake_stripe(&pool, None).await;
    let app = coterie::api::create_app(state.clone());
    let web = coterie::web::create_web_routes(state);

    let (status, _json) = post_signup(app, &signup_body("fz@x.com", "franz", FREE_SLUG)).await;
    assert_eq!(status, StatusCode::CREATED);

    let member_id = member_id_of(&pool, "fz@x.com").await;
    let token = verification_token(&pool, member_id).await;
    let resp = get_verify(web, &token).await;

    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "a fee-0 type in payment mode stays in the approval funnel"
    );
    assert!(
        fake.calls().is_empty(),
        "fee-0 verification must not create a checkout session"
    );
    assert_eq!(member_status(&pool, "fz@x.com").await, "Pending");
}

// ---------------------------------------------------------------------
// 4.3 Completed membership payment activates the Pending member and
//     dispatches the member-activated integration event
// ---------------------------------------------------------------------

struct RecordingIntegration {
    events: Mutex<Vec<String>>,
}

#[async_trait]
impl Integration for RecordingIntegration {
    fn name(&self) -> &str {
        "recording"
    }
    fn is_enabled(&self) -> bool {
        true
    }
    async fn health_check(&self) -> coterie::error::Result<()> {
        Ok(())
    }
    async fn handle_event(&self, event: &IntegrationEvent) -> coterie::error::Result<()> {
        let tag = match event {
            IntegrationEvent::MemberActivated(m) => format!("activated:{}", m.email),
            _ => "other".to_string(),
        };
        self.events.lock().unwrap().push(tag);
        Ok(())
    }
}

#[tokio::test]
async fn completed_payment_activates_pending_member_and_dispatches_event() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    set_signup_mode(&pool, "payment").await;
    let (state, _fake) = state_with_fake_stripe(&pool, None).await;

    let recorder = Arc::new(RecordingIntegration {
        events: Mutex::new(Vec::new()),
    });
    state
        .service_context
        .integration_manager
        .register(recorder.clone())
        .await;

    let app = coterie::api::create_app(state.clone());
    let web = coterie::web::create_web_routes(state.clone());
    let (status, _json) = post_signup(app, &signup_body("c@x.com", "charlie", PAID_SLUG)).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(member_status(&pool, "c@x.com").await, "Pending");

    // The Pending payment row is now created when the member verifies
    // their email (the initial checkout moved there). Drive verification
    // to reach the same pre-webhook state as before.
    let member_id = member_id_of(&pool, "c@x.com").await;
    let token = verification_token(&pool, member_id).await;
    let resp = get_verify(web, &token).await;
    assert_eq!(
        resp.status(),
        StatusCode::SEE_OTHER,
        "verify opens checkout"
    );

    // Drive the dues extension exactly as the checkout webhook does
    // (extend_member_dues_by_slug is the shared choke point for the
    // webhook, admin manual-record, and auto-renew paths). This activation
    // is unchanged by this change.
    let payment_id: String = sqlx::query_scalar("SELECT id FROM payments WHERE member_id = ?")
        .bind(member_id.to_string())
        .fetch_one(&pool)
        .await
        .unwrap();
    state
        .billing_service
        .auto_renew
        .extend_member_dues_by_slug(
            uuid::Uuid::parse_str(&payment_id).unwrap(),
            member_id,
            PAID_SLUG,
        )
        .await
        .expect("dues extension succeeds");

    assert_eq!(
        member_status(&pool, "c@x.com").await,
        "Active",
        "completed membership payment must activate the Pending member"
    );
    let dues: Option<String> =
        sqlx::query_scalar("SELECT dues_paid_until FROM members WHERE email = 'c@x.com'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(dues.is_some(), "dues_paid_until must be extended");
    assert_eq!(
        recorder.events.lock().unwrap().as_slice(),
        ["activated:c@x.com"],
        "the member-activated integration event must be dispatched once"
    );

    // Idempotency: a webhook retry re-running the extension must not
    // re-dispatch the activation event.
    state
        .billing_service
        .auto_renew
        .extend_member_dues_by_slug(
            uuid::Uuid::parse_str(&payment_id).unwrap(),
            member_id,
            PAID_SLUG,
        )
        .await
        .expect("retry is a no-op");
    assert_eq!(recorder.events.lock().unwrap().len(), 1);
}

// ---------------------------------------------------------------------
// 4.4 Fee-0 type in payment mode stays in the approval funnel
// ---------------------------------------------------------------------

#[tokio::test]
async fn payment_mode_free_type_stays_pending_without_checkout() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, FREE_SLUG, 0).await;
    set_signup_mode(&pool, "payment").await;
    let (state, fake) = state_with_fake_stripe(&pool, None).await;
    let app = coterie::api::create_app(state);

    let (status, json) = post_signup(app, &signup_body("d@x.com", "delta", FREE_SLUG)).await;

    assert_eq!(status, StatusCode::CREATED);
    assert!(json.get("checkout_url").is_none());
    assert_eq!(member_status(&pool, "d@x.com").await, "Pending");
    assert!(fake.calls().is_empty());
}

// ---------------------------------------------------------------------
// 4.5 Gate order: money limiter precedes the bot challenge
// ---------------------------------------------------------------------

/// Denies every request and counts how many times the provider was
/// consulted — the ordering probe.
struct CountingDenyVerifier {
    calls: AtomicUsize,
}

#[async_trait]
impl BotChallengeVerifier for CountingDenyVerifier {
    async fn verify(
        &self,
        _route: &'static str,
        _token: Option<&str>,
        _client_ip: Option<IpAddr>,
    ) -> Result<(), VerifyError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(VerifyError::Missing)
    }
}

#[tokio::test]
async fn payment_mode_rate_limit_precedes_bot_challenge() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    set_signup_mode(&pool, "payment").await;

    let verifier = Arc::new(CountingDenyVerifier {
        calls: AtomicUsize::new(0),
    });
    let (state, _fake) = state_with_fake_stripe(&pool, Some(verifier.clone())).await;
    let app = coterie::api::create_app(state);

    // The common harness money limiter allows 10/min per IP. The first
    // 10 requests reach (and fail) the bot challenge; the 11th must be
    // rate-limited WITHOUT consulting the challenge provider.
    let body = signup_body("e@x.com", "echo", PAID_SLUG);
    for i in 0..10 {
        let (status, _) = post_signup(app.clone(), &body).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "request {i} fails the challenge"
        );
    }
    assert_eq!(verifier.calls.load(Ordering::SeqCst), 10);

    let (status, _) = post_signup(app, &body).await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "11th request is rate-limited"
    );
    assert_eq!(
        verifier.calls.load(Ordering::SeqCst),
        10,
        "the rate-limited request must not consult the bot-challenge provider"
    );
}

// Approval mode (the default) moves no money, but the money limiter now
// applies there too — the same gate order (limiter before bot challenge)
// must hold. Mirrors the payment-mode probe above.
#[tokio::test]
async fn approval_mode_rate_limit_precedes_bot_challenge() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, FREE_SLUG, 0).await;
    set_signup_mode(&pool, "approval").await;

    let verifier = Arc::new(CountingDenyVerifier {
        calls: AtomicUsize::new(0),
    });
    let (state, _fake) = state_with_fake_stripe(&pool, Some(verifier.clone())).await;
    let app = coterie::api::create_app(state);

    let body = signup_body("g@x.com", "golf", FREE_SLUG);
    for i in 0..10 {
        let (status, _) = post_signup(app.clone(), &body).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "request {i} fails the challenge"
        );
    }
    assert_eq!(verifier.calls.load(Ordering::SeqCst), 10);

    let (status, _) = post_signup(app, &body).await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "11th request is rate-limited"
    );
    assert_eq!(
        verifier.calls.load(Ordering::SeqCst),
        10,
        "the rate-limited request must not consult the bot-challenge provider"
    );
}

// ---------------------------------------------------------------------
// 4.6 Abandoned-checkout retry
// ---------------------------------------------------------------------

#[tokio::test]
async fn duplicate_signup_retry_rules() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    set_signup_mode(&pool, "payment").await;
    let (state, fake) = state_with_fake_stripe(&pool, None).await;
    let app = coterie::api::create_app(state);

    let body = signup_body("f@x.com", "foxtrot", PAID_SLUG);
    let (status, first) = post_signup(app.clone(), &body).await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(
        first.get("checkout_url").is_none(),
        "fresh signup no longer returns a checkout URL"
    );

    // The retry path now requires a verified email (see the unverified-retry
    // test); mark it verified so this exercises the verified-retry checkout.
    mark_verified(&pool, "f@x.com").await;

    // Correct password + verified + still Pending + no completed payment →
    // fresh checkout, no second member.
    let (status, retry) = post_signup(app.clone(), &body).await;
    assert_eq!(status, StatusCode::OK, "body: {retry}");
    assert!(retry["checkout_url"].as_str().is_some());
    let members: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM members")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(members, 1, "retry must not create a second member");
    assert_eq!(
        create_checkout_sessions(&fake),
        1,
        "the verified retry mints the (first) checkout session"
    );

    // Wrong password → the generic duplicate outcome, no new session.
    let mut wrong = body.clone();
    wrong["password"] = serde_json::json!("WrongPassw0rd!");
    let (status, _) = post_signup(app.clone(), &wrong).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        create_checkout_sessions(&fake),
        1,
        "wrong password must not mint a session"
    );

    // Completed payment on record → duplicate outcome even with the
    // right password.
    sqlx::query("UPDATE payments SET status = 'Completed' WHERE member_id = (SELECT id FROM members WHERE email = 'f@x.com')")
        .execute(&pool)
        .await
        .unwrap();
    let (status, _) = post_signup(app, &body).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

// Password guesses through the retry spend the same per-account budget
// as failed logins: once it is gone, even the right password gets the
// generic duplicate outcome until the window passes.
#[tokio::test]
async fn wrong_retry_passwords_spend_the_login_failure_budget() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    set_signup_mode(&pool, "payment").await;
    let (state, fake) = state_with_fake_stripe(&pool, None).await;
    let login_limiter = state.login_limiter.clone();
    let app = coterie::api::create_app(state);

    let body = signup_body("guess@x.com", "guessed", PAID_SLUG);
    let (status, _) = post_signup(app.clone(), &body).await;
    assert_eq!(status, StatusCode::CREATED);
    mark_verified(&pool, "guess@x.com").await;

    let mut wrong = body.clone();
    wrong["password"] = serde_json::json!("WrongPassw0rd!");
    for _ in 0..5 {
        let (status, _) = post_signup(app.clone(), &wrong).await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    let loopback = std::net::IpAddr::from([127, 0, 0, 1]);
    assert!(
        !login_limiter.check(loopback, "guess@x.com", "auth.login"),
        "five wrong retry passwords exhaust the account's login budget"
    );

    let (status, retry) = post_signup(app, &body).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an exhausted budget answers as any duplicate does: {retry}"
    );
    assert_eq!(create_checkout_sessions(&fake), 0);
}

// ---------------------------------------------------------------------
// 4.4 Unverified retry (correct password) re-queues verification and
//     mints no session — the retry path is not an unverified back door.
// ---------------------------------------------------------------------

#[tokio::test]
async fn unverified_retry_requeues_verification_no_checkout() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    set_signup_mode(&pool, "payment").await;
    let (state, fake) = state_with_fake_stripe(&pool, None).await;
    let background = state.service_context.integration_manager.clone();
    let app = coterie::api::create_app(state);

    let body = signup_body("un@x.com", "unis", PAID_SLUG);
    let (status, first) = post_signup(app.clone(), &body).await;
    assert_eq!(status, StatusCode::CREATED);
    let member_id = member_id_of(&pool, "un@x.com").await;
    background.flush().await;
    assert_eq!(
        verification_token_count(&pool, member_id).await,
        1,
        "signup queued one verification email"
    );

    // Retry with the correct password while STILL unverified → the
    // verification email is re-queued and NO checkout session is created.
    // The answer is the one the first signup got: an unverified account
    // is one anybody could have made for this address, so answering it
    // differently would say the address was taken.
    let (status, retry) = post_signup(app, &body).await;
    assert_eq!(status, StatusCode::CREATED, "body: {retry}");
    assert_eq!(retry, first);
    assert!(
        retry.get("checkout_url").is_none(),
        "an unverified retry must not return a checkout URL: {retry}"
    );
    assert!(
        fake.calls().is_empty(),
        "an unverified retry must not reach Stripe"
    );
    background.flush().await;
    assert_eq!(
        verification_token_count(&pool, member_id).await,
        2,
        "the verification email is re-queued (a second token is minted)"
    );
}

// ---------------------------------------------------------------------
// 4.6b Retry anti-enumeration: a duplicate that does not resume a
// checkout is answered by the username alone, never by the email. A
// username held by an established account is the same 409 whether the
// email is unknown or belongs to that account; a wrong password against
// an unverified signup is the same 201 a new signup gets. Every branch
// does one Argon2 operation (`AuthService::verify_dummy` where there is
// no hash to check), so latency does not separate them either. Timing
// is too flaky to assert; this locks the status and body.
// ---------------------------------------------------------------------

#[tokio::test]
async fn duplicate_signups_are_answered_by_username_not_by_email() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    set_signup_mode(&pool, "payment").await;
    let (state, _fake) = state_with_fake_stripe(&pool, None).await;
    let app = coterie::api::create_app(state);

    // Seed a Pending member (alpha) and a to-be-Active member (bravo).
    let (status, _) = post_signup(app.clone(), &signup_body("a@x.com", "alpha", PAID_SLUG)).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = post_signup(app.clone(), &signup_body("b@x.com", "bravo", PAID_SLUG)).await;
    assert_eq!(status, StatusCode::CREATED);
    sqlx::query("UPDATE members SET status = 'Active' WHERE email = 'b@x.com'")
        .execute(&pool)
        .await
        .unwrap();

    let (s_new, b_new) =
        post_signup_raw(app.clone(), &signup_body("c@x.com", "charlie", PAID_SLUG)).await;
    assert_eq!(s_new, StatusCode::CREATED);

    // (c) Wrong password on the Pending, unverified member, under its
    // own username: what a new signup gets.
    let mut wrong_pw = signup_body("a@x.com", "alpha", PAID_SLUG);
    wrong_pw["password"] = serde_json::json!("WrongPassw0rd!");
    let (s_wrong, b_wrong) = post_signup_raw(app.clone(), &wrong_pw).await;

    // (a) Unknown email but a username an established account holds.
    let (s_unknown, b_unknown) = post_signup_raw(
        app.clone(),
        &signup_body("nobody@x.com", "bravo", PAID_SLUG),
    )
    .await;

    // (b) Email matches a non-Pending (Active) member, under its own
    // username.
    let (s_active, b_active) =
        post_signup_raw(app.clone(), &signup_body("b@x.com", "bravo", PAID_SLUG)).await;

    // (d) The Active member's email with a username nobody holds.
    let (s_free, b_free) =
        post_signup_raw(app.clone(), &signup_body("b@x.com", "delta", PAID_SLUG)).await;

    assert_eq!(s_wrong, StatusCode::CREATED);
    assert_eq!(b_wrong, b_new, "a wrong password reads as a new signup");
    assert_eq!(s_free, StatusCode::CREATED);
    assert_eq!(b_free, b_new, "a registered email reads as a new signup");
    assert_eq!(s_unknown, StatusCode::CONFLICT);
    assert_eq!(s_active, StatusCode::CONFLICT);
    assert_eq!(
        b_unknown, b_active,
        "a taken username is the same 409 whether or not the email is registered"
    );
}

// ---------------------------------------------------------------------
// 5.3 Retry reuses the open session / supersedes the stale one
// ---------------------------------------------------------------------

#[tokio::test]
async fn retry_reuses_open_session_without_new_payment_row() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    set_signup_mode(&pool, "payment").await;
    let (state, fake) = state_with_fake_stripe(&pool, None).await;
    let app = coterie::api::create_app(state);

    let body = signup_body("g@x.com", "golf", PAID_SLUG);
    let (status, _) = post_signup(app.clone(), &body).await;
    assert_eq!(status, StatusCode::CREATED);
    mark_verified(&pool, "g@x.com").await;

    // The first verified retry mints the initial checkout session + the
    // pending payment row (signup no longer creates one).
    let (status, _) = post_signup(app.clone(), &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(create_checkout_sessions(&fake), 1);

    // The previous session is still open on Stripe → the next retry resumes it.
    fake.next_retrieve_checkout_session(coterie::payments::gateway::RetrievedCheckoutSession {
        payment_intent_id: None,
        is_open: true,
        url: Some("https://stripe.test/still-open".to_string()),
    });

    let (status, retry) = post_signup(app, &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        retry["checkout_url"].as_str(),
        Some("https://stripe.test/still-open"),
        "the open session's URL is reused"
    );

    let payments: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM payments")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(payments, 1, "no duplicate pending payment row");
    assert_eq!(
        create_checkout_sessions(&fake),
        1,
        "no second session minted"
    );
}

#[tokio::test]
async fn retry_supersedes_stale_session_with_failed_row() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    set_signup_mode(&pool, "payment").await;
    let (state, _fake) = state_with_fake_stripe(&pool, None).await;
    let app = coterie::api::create_app(state);

    let body = signup_body("h@x.com", "hotel", PAID_SLUG);
    let (status, _) = post_signup(app.clone(), &body).await;
    assert_eq!(status, StatusCode::CREATED);
    mark_verified(&pool, "h@x.com").await;

    // First verified retry mints session #1 + its pending payment row.
    let (status, _) = post_signup(app.clone(), &body).await;
    assert_eq!(status, StatusCode::OK);

    // Previous session expired (fake default retrieve: is_open=false) → the
    // next retry supersedes the stale row and mints a fresh session.
    let (status, retry) = post_signup(app, &body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(retry["checkout_url"].as_str().is_some(), "fresh session");

    let (failed, pending): (i64, i64) = (
        sqlx::query_scalar("SELECT COUNT(*) FROM payments WHERE status = 'Failed'")
            .fetch_one(&pool)
            .await
            .unwrap(),
        sqlx::query_scalar("SELECT COUNT(*) FROM payments WHERE status = 'Pending'")
            .fetch_one(&pool)
            .await
            .unwrap(),
    );
    assert_eq!(failed, 1, "stale row superseded to Failed");
    assert_eq!(pending, 1, "exactly one live pending row");
}

// ---------------------------------------------------------------------
// 6.5 Auto-renew enrollment flag on the session
// ---------------------------------------------------------------------

#[tokio::test]
async fn verify_checkout_carries_customer_and_save_card_by_default() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    set_signup_mode(&pool, "payment").await;
    let (state, fake) = state_with_fake_stripe(&pool, None).await;
    let app = coterie::api::create_app(state.clone());
    let web = coterie::web::create_web_routes(state);

    let (status, _) = post_signup(app, &signup_body("i@x.com", "india", PAID_SLUG)).await;
    assert_eq!(status, StatusCode::CREATED);
    let member_id = member_id_of(&pool, "i@x.com").await;
    let token = verification_token(&pool, member_id).await;
    let resp = get_verify(web, &token).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);

    let calls = fake.calls();
    assert!(
        calls.iter().any(|c| matches!(
            c,
            coterie::payments::fake_gateway::FakeCall::CreateCustomer(_)
        )),
        "a Stripe customer is created for the member"
    );
    let session = calls
        .iter()
        .find_map(|c| match c {
            coterie::payments::fake_gateway::FakeCall::CreateCheckoutSession(input) => Some(input),
            _ => None,
        })
        .expect("session created");
    assert!(
        session.customer_id.is_some(),
        "session bound to the customer"
    );
    assert!(session.save_card_for_offsession, "card saved off-session");
    assert_eq!(
        session.metadata.get("save_card").map(String::as_str),
        Some("true"),
        "webhook enrollment keys on this stamp"
    );
}

#[tokio::test]
async fn verify_checkout_auto_renew_off_keeps_one_off_checkout() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    set_signup_mode(&pool, "payment").await;
    sqlx::query(
        "UPDATE app_settings SET value = 'false' WHERE key = 'membership.signup_auto_renew'",
    )
    .execute(&pool)
    .await
    .expect("signup_auto_renew row seeded by migration 038");
    let (state, fake) = state_with_fake_stripe(&pool, None).await;
    let app = coterie::api::create_app(state.clone());
    let web = coterie::web::create_web_routes(state);

    let (status, _) = post_signup(app, &signup_body("j@x.com", "juliet", PAID_SLUG)).await;
    assert_eq!(status, StatusCode::CREATED);
    let member_id = member_id_of(&pool, "j@x.com").await;
    let token = verification_token(&pool, member_id).await;
    let resp = get_verify(web, &token).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);

    let calls = fake.calls();
    assert!(
        !calls.iter().any(|c| matches!(
            c,
            coterie::payments::fake_gateway::FakeCall::CreateCustomer(_)
        )),
        "no customer creation when the setting is off"
    );
    let session = calls
        .iter()
        .find_map(|c| match c {
            coterie::payments::fake_gateway::FakeCall::CreateCheckoutSession(input) => Some(input),
            _ => None,
        })
        .expect("session created");
    assert!(session.customer_id.is_none());
    assert!(!session.save_card_for_offsession);
    assert!(!session.metadata.contains_key("save_card"));
}

// ---------------------------------------------------------------------
// The sign-in refusal for a Pending signup says what is actually missing.
// ---------------------------------------------------------------------

async fn sign_in_refusal(web: Router, username: &str) -> (StatusCode, String) {
    let body = serde_json::json!({ "username": username, "password": "Sup3rSecretPw!" });
    let resp = web
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/login")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    (
        status,
        json["error"].as_str().unwrap_or_default().to_string(),
    )
}

#[tokio::test]
async fn a_pending_signup_is_told_at_sign_in_what_it_is_waiting_on() {
    let pool = fresh_pool().await;
    insert_membership_type(&pool, PAID_SLUG, 4500).await;
    insert_membership_type(&pool, "free-tier", 0).await;
    set_signup_mode(&pool, "payment").await;
    let (state, _fake) = state_with_fake_stripe(&pool, None).await;
    let app = coterie::api::create_app(state.clone());
    let web = coterie::web::create_web_routes(state);

    post_signup(
        app.clone(),
        &signup_body("u@x.com", "unverified", PAID_SLUG),
    )
    .await;
    post_signup(app.clone(), &signup_body("p@x.com", "unpaid", PAID_SLUG)).await;
    mark_verified(&pool, "p@x.com").await;
    post_signup(app, &signup_body("f@x.com", "freebie", "free-tier")).await;
    mark_verified(&pool, "f@x.com").await;

    let (status, unverified) = sign_in_refusal(web.clone(), "unverified").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(unverified.contains("hasn't been verified"), "{unverified}");

    let (status, unpaid) = sign_in_refusal(web.clone(), "unpaid").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(unpaid.contains("payment hasn't been completed"), "{unpaid}");
    assert!(!unpaid.contains("approval"), "{unpaid}");

    // Nothing to pay for: this one really is waiting on an administrator.
    let (_, free) = sign_in_refusal(web.clone(), "freebie").await;
    assert!(free.contains("awaiting admin approval"), "{free}");

    set_signup_mode(&pool, "approval").await;
    let (_, approval) = sign_in_refusal(web, "unpaid").await;
    assert!(approval.contains("awaiting admin approval"), "{approval}");
}
