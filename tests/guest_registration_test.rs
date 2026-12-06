//! The public surface of guest event registration: the Coterie-hosted
//! page, the request endpoint, the protections in front of it, and the
//! email confirmation that stands between a request and a seat.
//!
//! A request claims nothing. It mails the address a link and answers the
//! same whatever the state of that address; the seat is claimed, and a
//! paid registration reaches Stripe, only from the page that link opens.
//!
//! These run against the FULL merged app the way `main.rs` builds it
//! (api ∪ web, setup check, top-level CSRF), because the things under
//! test here are routing-and-middleware properties: a 404 that must be
//! indistinguishable from another 404, a CSRF exemption on a
//! parameterized path, a rate limit that must fire before a provider is
//! consulted. A handler-level test would pass with any of those broken.
//!
//! Run with: cargo test --features test-utils --test guest_registration_test

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use chrono::{Duration, Utc};
use coterie::{
    api::{
        middleware::bot_challenge::{test_utils::FakeVerifier, BotChallengeVerifier, VerifyError},
        state::AppState,
    },
    auth::tokens::hash_token,
    domain::{AttendanceStatus, Attendee, Event, EventSeries, EventType, EventVisibility},
    email::{EmailMessage, EmailSender},
    error::Result as CoterieResult,
    payments::{
        fake_gateway::{FakeCall, FakeStripeGateway},
        gateway::StripeGateway,
        StripeClient, StripeHandle,
    },
    repository::{
        EventRepository, EventSeriesRepository, MemberRepository, PaymentRepository,
        SeriesEnrollmentRepository, SqliteEventRepository, SqliteEventSeriesRepository,
        SqliteMemberRepository, SqlitePaymentRepository, SqliteSeriesEnrollmentRepository,
    },
    service::event_registration_service::RegistrationOutcome,
};
use sqlx::SqlitePool;
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{build_app_state_with, fresh_pool, make_member};

const GUEST_FORM: &str = "name=Ada+Lovelace&email=ada%40example.com";
const GUEST_EMAIL: &str = "ada@example.com";
const CONFIRM_PATH: &str = "/register/confirm";

#[derive(Default)]
struct Mailbox(Mutex<Vec<EmailMessage>>);

#[async_trait]
impl EmailSender for Mailbox {
    async fn send(&self, message: &EmailMessage) -> CoterieResult<()> {
        self.0.lock().unwrap().push(message.clone());
        Ok(())
    }
}

struct Harness {
    app: Router,
    state: AppState,
    mailbox: Arc<Mailbox>,
    stripe: Arc<FakeStripeGateway>,
}

impl Harness {
    /// Everything mailed so far, once the background queue has drained.
    async fn mail(&self) -> Vec<EmailMessage> {
        self.state.service_context.integration_manager.flush().await;
        self.mailbox.0.lock().unwrap().clone()
    }

    /// The token in the most recent confirmation email sent to `to`.
    async fn token_for(&self, to: &str) -> String {
        let mail = self.mail().await;
        let message = mail
            .iter()
            .rev()
            .find(|m| m.to == to && m.text_body.contains(CONFIRM_PATH))
            .unwrap_or_else(|| panic!("a confirmation email to {to}"));
        token_in(&message.text_body)
    }

    fn checkout_sessions(&self) -> usize {
        self.stripe
            .count_where(|c| matches!(c, FakeCall::CreateCheckoutSession(_)))
    }
}

fn token_in(body: &str) -> String {
    let marker = format!("{CONFIRM_PATH}?token=");
    let start = body.find(&marker).expect("a confirmation link") + marker.len();
    body[start..]
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .collect()
}

/// Build the merged app exactly as `main.rs` does, with a fake Stripe
/// gateway so the paid path can mint a session, and a mailbox the test
/// can read.
async fn harness(
    pool: &SqlitePool,
    verifier: Option<Arc<dyn BotChallengeVerifier>>,
    cors_origins: Option<String>,
) -> Harness {
    // An admin has to exist or the setup middleware redirects every
    // request to /setup — including this public page.
    let admin = make_member(pool).await;
    sqlx::query("UPDATE members SET is_admin = 1 WHERE id = ?")
        .bind(admin.to_string())
        .execute(pool)
        .await
        .unwrap();

    let payment_repo: Arc<dyn PaymentRepository> =
        Arc::new(SqlitePaymentRepository::new(pool.clone()));
    let member_repo: Arc<dyn MemberRepository> =
        Arc::new(SqliteMemberRepository::new(pool.clone()));
    let stripe = Arc::new(FakeStripeGateway::new());
    let gw: Arc<dyn StripeGateway> = stripe.clone();
    let client = Arc::new(StripeClient::with_gateway(gw, payment_repo, member_repo));
    let handle = Arc::new(StripeHandle::preloaded(Some(client), None));

    let mailbox = Arc::new(Mailbox::default());
    let state = build_app_state_with(
        pool.clone(),
        Some(handle),
        verifier,
        cors_origins,
        mailbox.clone(),
    )
    .await;

    let app = coterie::api::create_app(state.clone())
        .merge(coterie::web::create_web_routes(state.clone()))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            coterie::api::middleware::setup::require_setup,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            coterie::api::middleware::security::csrf_protect_unless_exempt,
        ));
    Harness {
        app,
        state,
        mailbox,
        stripe,
    }
}

async fn make_event(
    pool: &SqlitePool,
    visibility: EventVisibility,
    member_price_cents: i64,
    guest_price_cents: i64,
    guest_registration_enabled: bool,
    max_attendees: Option<i32>,
) -> Event {
    let repo = SqliteEventRepository::new(pool.clone());
    let creator = make_member(pool).await;
    let now = Utc::now();
    repo.create(Event {
        id: Uuid::new_v4(),
        title: "Lockpicking 101".to_string(),
        description: "Bring a padlock".to_string(),
        event_type: EventType::Workshop,
        event_type_id: None,
        visibility,
        start_time: now + Duration::days(7),
        end_time: None,
        timezone: "UTC".to_string(),
        location: Some("The Shop".to_string()),
        max_attendees,
        rsvp_required: true,
        member_price_cents,
        guest_price_cents,
        guest_registration_enabled,
        image_url: None,
        created_by: creator,
        created_at: now,
        updated_at: now,
        series_id: None,
        occurrence_index: None,
    })
    .await
    .unwrap()
}

/// A publicly enrollable class: a series with one `Public` occurrence a
/// week out.
async fn make_class(pool: &SqlitePool, guest_price_cents: i64) -> EventSeries {
    let series_repo = SqliteEventSeriesRepository::new(pool.clone());
    let event_repo = SqliteEventRepository::new(pool.clone());
    let creator = make_member(pool).await;
    let now = Utc::now();
    let series = series_repo
        .create(EventSeries {
            id: Uuid::new_v4(),
            rule_kind: "weekly_by_day".to_string(),
            rule_json: r#"{"kind":"weekly_by_day","interval":1,"weekdays":["tue"]}"#.to_string(),
            until_date: Some(now + Duration::days(30)),
            materialized_through: now + Duration::days(30),
            member_price_cents: 0,
            guest_price_cents,
            guest_registration_enabled: true,
            max_enrollments: Some(12),
            created_by: creator,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    event_repo
        .create(Event {
            id: Uuid::new_v4(),
            title: "Intro to Lockpicking".to_string(),
            description: "Six Tuesdays".to_string(),
            event_type: EventType::Workshop,
            event_type_id: None,
            visibility: EventVisibility::Public,
            start_time: now + Duration::days(7),
            end_time: None,
            timezone: "UTC".to_string(),
            location: None,
            max_attendees: None,
            rsvp_required: true,
            member_price_cents: 0,
            guest_price_cents: 0,
            guest_registration_enabled: false,
            image_url: None,
            created_by: creator,
            created_at: now,
            updated_at: now,
            series_id: Some(series.id),
            occurrence_index: Some(1),
        })
        .await
        .unwrap();
    series
}

struct Reply {
    status: StatusCode,
    location: Option<String>,
    body: String,
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let resp = app.clone().oneshot(request).await.unwrap();
    let status = resp.status();
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    Reply {
        status,
        location,
        body: String::from_utf8_lossy(&body).to_string(),
    }
}

async fn get(app: &Router, uri: &str) -> (StatusCode, String) {
    let reply = send(
        app,
        Request::builder().uri(uri).body(Body::empty()).unwrap(),
    )
    .await;
    (reply.status, reply.body)
}

fn form_request(uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// POST the registration form the way Coterie's own page does
/// (urlencoded, no session, no CSRF token).
async fn post_form(app: &Router, event_id: Uuid, body: &str) -> (StatusCode, Option<String>) {
    let reply = send(
        app,
        form_request(&format!("/public/events/{}/register", event_id), body),
    )
    .await;
    (reply.status, reply.location)
}

/// Press Confirm on the page the emailed link opens: an anonymous form
/// post carrying nothing but the token.
async fn confirm(app: &Router, token: &str) -> Reply {
    send(app, form_request(CONFIRM_PATH, &format!("token={token}"))).await
}

/// Request a registration by form post and return the token mailed for it.
async fn request_and_read_token(h: &Harness, event_id: Uuid, name: &str, email: &str) -> String {
    let form = format!(
        "name={}&email={}",
        urlencoding::encode(name),
        urlencoding::encode(email)
    );
    let (status, _) = post_form(&h.app, event_id, &form).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    h.token_for(email).await
}

async fn guest_status(pool: &SqlitePool, event_id: Uuid, email: &str) -> Option<AttendanceStatus> {
    SqliteEventRepository::new(pool.clone())
        .attendance_status(
            event_id,
            &Attendee::Guest {
                name: "ignored".to_string(),
                email: email.to_string(),
            },
        )
        .await
        .unwrap()
}

async fn count(pool: &SqlitePool, table: &str) -> i64 {
    let (n,): (i64,) = sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
        .fetch_one(pool)
        .await
        .unwrap();
    n
}

async fn payment_count(pool: &SqlitePool) -> i64 {
    count(pool, "payments").await
}

async fn seat_count(pool: &SqlitePool) -> i64 {
    count(pool, "event_attendance").await
}

async fn pending_count(pool: &SqlitePool) -> i64 {
    count(pool, "pending_guest_registrations").await
}

// ---------------------------------------------------------------------
// 7.1 — enumeration: private and absent must look the same
// ---------------------------------------------------------------------

#[tokio::test]
async fn members_only_and_nonexistent_events_produce_identical_404s() {
    let pool = fresh_pool().await;
    let app = harness(&pool, None, None).await.app;
    // Guest registration is even ENABLED on the members-only event, to
    // prove visibility alone closes the public door.
    let private = make_event(&pool, EventVisibility::MembersOnly, 0, 3000, true, None).await;
    let missing = Uuid::new_v4();

    let (private_status, private_body) =
        get(&app, &format!("/events/{}/register", private.id)).await;
    let (missing_status, missing_body) = get(&app, &format!("/events/{}/register", missing)).await;

    assert_eq!(private_status, StatusCode::NOT_FOUND);
    assert_eq!(missing_status, StatusCode::NOT_FOUND);
    assert_eq!(
        private_body, missing_body,
        "a members-only id must be indistinguishable from a nonexistent one",
    );
    assert!(
        !private_body.contains("Lockpicking"),
        "the 404 discloses nothing about the event: {private_body}",
    );

    // The request endpoint applies the same rule.
    let (status, _) = post_form(&app, private.id, GUEST_FORM).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = post_form(&app, missing, GUEST_FORM).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(seat_count(&pool).await, 0);
    assert_eq!(payment_count(&pool).await, 0);
    assert_eq!(pending_count(&pool).await, 0);
}

// ---------------------------------------------------------------------
// 7.2 — a zero price does not open a public door
// ---------------------------------------------------------------------

#[tokio::test]
async fn a_public_event_without_guest_registration_is_not_registerable() {
    let pool = fresh_pool().await;
    let app = harness(&pool, None, None).await.app;
    // The common case: a free public talk anyone walks into.
    let show_up = make_event(&pool, EventVisibility::Public, 0, 0, false, None).await;

    let (status, _) = get(&app, &format!("/events/{}/register", show_up.id)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = post_form(&app, show_up.id, GUEST_FORM).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(seat_count(&pool).await, 0);
    assert_eq!(pending_count(&pool).await, 0);
}

// ---------------------------------------------------------------------
// 7.2b — free registerable event: page, request, confirmation, seat
// ---------------------------------------------------------------------

#[tokio::test]
async fn a_free_registration_is_requested_confirmed_by_email_and_then_seated() {
    let pool = fresh_pool().await;
    let h = harness(&pool, None, None).await;
    let event = make_event(&pool, EventVisibility::Public, 0, 0, true, Some(20)).await;
    let page = format!("/events/{}/register", event.id);

    let (status, body) = get(&h.app, &page).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Lockpicking 101"));
    assert!(
        body.contains("Free"),
        "a zero price renders as free: {body}"
    );
    assert!(body.contains("20 seats remaining"));
    assert!(
        body.contains(&format!("/public/events/{}/register", event.id)),
        "the page posts to the request endpoint",
    );
    assert!(
        !body.contains("Check your email"),
        "no notice before anything was asked for"
    );
    // The roster is not public information.
    assert!(!body.to_lowercase().contains("roster"));

    // The request: back to the page, which now says to check email.
    let (status, location) = post_form(&h.app, event.id, GUEST_FORM).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        location.as_deref(),
        Some(format!("http://127.0.0.1{page}?check_email=1").as_str()),
    );
    let (status, body) = get(&h.app, &format!("{page}?check_email=1")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("Check your email") && body.contains("bg-green-50"),
        "the check-your-email notice, in the page's own notice style: {body}"
    );
    assert_eq!(
        guest_status(&pool, event.id, GUEST_EMAIL).await,
        None,
        "a request seats nobody"
    );
    assert_eq!(seat_count(&pool).await, 0);

    // The email: a link, and none of what the requester typed.
    let mail = h.mail().await;
    assert_eq!(mail.len(), 1);
    assert_eq!(mail[0].to, GUEST_EMAIL);
    for body in [&mail[0].html_body, &mail[0].text_body] {
        assert!(body.contains("http://127.0.0.1/register/confirm?token="));
        assert!(body.contains("Lockpicking 101"));
        assert!(body.contains("60 minutes"));
        assert!(
            !body.contains("Ada") && !body.contains("Lovelace"),
            "the requester's text is not mailed to an unverified address"
        );
    }
    let token = token_in(&mail[0].text_body);

    // Opening the link shows the event and a Confirm button. It is a GET,
    // so it must change nothing: mail scanners open links.
    let (status, body) = get(&h.app, &format!("{CONFIRM_PATH}?token={token}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Lockpicking 101") && body.contains("The Shop"));
    assert!(body.contains(r#"<form method="post" action="/register/confirm""#));
    assert!(body.contains(&format!(r#"name="token" value="{token}""#)));
    assert!(body.contains("Confirm"));
    assert!(body.contains("Ada Lovelace") && body.contains(GUEST_EMAIL));
    assert_eq!(seat_count(&pool).await, 0, "looking is not confirming");

    // Confirm: now, and only now, the seat exists.
    let reply = confirm(&h.app, &token).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(
        reply.body.contains("You&#x27;re registered") || reply.body.contains("You're registered")
    );
    assert_eq!(
        guest_status(&pool, event.id, GUEST_EMAIL).await,
        Some(AttendanceStatus::Registered),
    );
    assert_eq!(
        payment_count(&pool).await,
        0,
        "a free registration creates no payment row",
    );
    assert_eq!(h.checkout_sessions(), 0);
}

// ---------------------------------------------------------------------
// The token: stored hashed, single-use, short-lived
// ---------------------------------------------------------------------

#[tokio::test]
async fn the_confirmation_token_is_stored_only_as_a_hash_and_expires_in_an_hour() {
    let pool = fresh_pool().await;
    let h = harness(&pool, None, None).await;
    let event = make_event(&pool, EventVisibility::Public, 0, 0, true, None).await;

    let token = request_and_read_token(&h, event.id, "Ada Lovelace", GUEST_EMAIL).await;
    assert_eq!(token.len(), 64, "256 bits, hex");

    let (stored_hash, minutes_left): (String, f64) = sqlx::query_as(
        "SELECT token_hash, (julianday(expires_at) - julianday('now')) * 24 * 60 \
         FROM pending_guest_registrations",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored_hash, hash_token(&token));
    assert_ne!(stored_hash, token);
    assert!(
        (59.0..=60.1).contains(&minutes_left),
        "expires 60 minutes out, got {minutes_left}"
    );
}

#[tokio::test]
async fn a_confirmation_link_works_once() {
    let pool = fresh_pool().await;
    let h = harness(&pool, None, None).await;
    let event = make_event(&pool, EventVisibility::Public, 0, 0, true, None).await;
    let token = request_and_read_token(&h, event.id, "Ada Lovelace", GUEST_EMAIL).await;

    assert_eq!(confirm(&h.app, &token).await.status, StatusCode::OK);

    let again = confirm(&h.app, &token).await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST);
    assert!(again.body.contains("has already been used"));
    assert!(
        !again.body.contains("Lockpicking") && !again.body.contains(GUEST_EMAIL),
        "a spent link shows nothing about what it was for: {}",
        again.body
    );
    let (status, body) = get(&h.app, &format!("{CONFIRM_PATH}?token={token}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!body.contains("<form"));
    assert_eq!(seat_count(&pool).await, 1);
}

#[tokio::test]
async fn an_expired_or_unknown_link_confirms_nothing() {
    let pool = fresh_pool().await;
    let h = harness(&pool, None, None).await;
    let event = make_event(&pool, EventVisibility::Public, 0, 3000, true, None).await;
    let token = request_and_read_token(&h, event.id, "Ada Lovelace", GUEST_EMAIL).await;

    sqlx::query("UPDATE pending_guest_registrations SET expires_at = datetime('now', '-1 minute')")
        .execute(&pool)
        .await
        .unwrap();

    for candidate in [token.as_str(), &"0".repeat(64), "not-a-token"] {
        let (status, body) = get(&h.app, &format!("{CONFIRM_PATH}?token={candidate}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "GET {candidate}");
        assert!(!body.contains("<form") && !body.contains("Lockpicking"));

        let reply = confirm(&h.app, candidate).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "POST {candidate}");
        assert!(reply.location.is_none());
    }
    assert_eq!(seat_count(&pool).await, 0);
    assert_eq!(payment_count(&pool).await, 0);
    assert_eq!(h.checkout_sessions(), 0);
}

// ---------------------------------------------------------------------
// The answer to a request is the same whatever the address's state
// ---------------------------------------------------------------------

/// POST `body` to the event's register endpoint with `content_type`
/// (omitted when `None`). Returns the status and the response body.
async fn post_as(
    app: &Router,
    event_id: Uuid,
    content_type: Option<&str>,
    body: &str,
) -> (StatusCode, String) {
    let mut req = Request::builder()
        .method("POST")
        .uri(format!("/public/events/{}/register", event_id));
    if let Some(ct) = content_type {
        req = req.header("content-type", ct);
    }
    let reply = send(app, req.body(Body::from(body.to_string())).unwrap()).await;
    (reply.status, reply.body)
}

async fn request_json(app: &Router, event_id: Uuid, email: &str) -> (StatusCode, String) {
    let json = serde_json::json!({ "name": "Somebody", "email": email }).to_string();
    post_as(app, event_id, Some("application/json"), &json).await
}

#[tokio::test]
async fn a_request_is_answered_alike_for_new_registered_and_paid_addresses() {
    let pool = fresh_pool().await;
    let h = harness(&pool, None, None).await;
    let registration = h.state.service_context.event_registration_service.clone();

    // A free event with one address already seated.
    let free = make_event(&pool, EventVisibility::Public, 0, 0, true, None).await;
    registration
        .register_guest(&free, "Ada", "seated@example.com")
        .await
        .unwrap();

    // A paid event with one address mid-checkout and one fully paid.
    let paid = make_event(&pool, EventVisibility::Public, 0, 3000, true, None).await;
    for email in ["checkout@example.com", "paid@example.com"] {
        let outcome = registration
            .register_guest(&paid, "Ada", email)
            .await
            .unwrap();
        assert!(matches!(outcome, RegistrationOutcome::Checkout { .. }));
    }
    sqlx::query("UPDATE payments SET status = 'Completed' WHERE donor_email = 'paid@example.com'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE event_attendance SET status = 'Registered' WHERE guest_email = 'paid@example.com'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let seats = seat_count(&pool).await;
    let payments = payment_count(&pool).await;
    let sessions = h.checkout_sessions();

    let new_free = request_json(&h.app, free.id, "new@example.com").await;
    let seated_free = request_json(&h.app, free.id, "seated@example.com").await;
    let new_paid = request_json(&h.app, paid.id, "new@example.com").await;
    let checkout_paid = request_json(&h.app, paid.id, "checkout@example.com").await;
    let paid_paid = request_json(&h.app, paid.id, "paid@example.com").await;

    assert_eq!(new_free.0, StatusCode::OK, "{}", new_free.1);
    for (label, answer) in [
        ("already seated", &seated_free),
        ("new, paid event", &new_paid),
        ("mid-checkout", &checkout_paid),
        ("already paid", &paid_paid),
    ] {
        assert_eq!(answer, &new_free, "{label}");
    }
    let json: serde_json::Value = serde_json::from_str(&new_free.1).unwrap();
    assert_eq!(json["status"], "check_email");
    assert!(
        json.get("checkout_url").is_none(),
        "no Checkout session is opened by a request: {json}"
    );

    assert_eq!(seat_count(&pool).await, seats, "no seat claimed or changed");
    assert_eq!(payment_count(&pool).await, payments, "no payment row");
    assert_eq!(h.checkout_sessions(), sessions, "Stripe untouched");
    assert_eq!(h.mail().await.len(), 5, "each address is mailed its link");
}

/// Only the confirm step says a registration already exists, and it
/// takes the emailed token to get there.
#[tokio::test]
async fn confirming_for_an_address_already_seated_says_so_and_changes_nothing() {
    let pool = fresh_pool().await;
    let h = harness(&pool, None, None).await;
    let event = make_event(&pool, EventVisibility::Public, 0, 0, true, None).await;
    h.state
        .service_context
        .event_registration_service
        .register_guest(&event, "Ada", GUEST_EMAIL)
        .await
        .unwrap();

    let token = request_and_read_token(&h, event.id, "Somebody Else", GUEST_EMAIL).await;
    let reply = confirm(&h.app, &token).await;

    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(seat_count(&pool).await, 1);
    let (name,): (String,) = sqlx::query_as("SELECT guest_name FROM event_attendance")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(name, "Ada", "the seat keeps the name it was taken under");
}

// ---------------------------------------------------------------------
// Capacity is checked where the seat is claimed
// ---------------------------------------------------------------------

#[tokio::test]
async fn the_last_seat_goes_to_whoever_confirms_first() {
    let pool = fresh_pool().await;
    let h = harness(&pool, None, None).await;
    let event = make_event(&pool, EventVisibility::Public, 0, 0, true, Some(1)).await;

    let ada = request_and_read_token(&h, event.id, "Ada", "ada@example.com").await;
    let bob = request_and_read_token(&h, event.id, "Bob", "bob@example.com").await;
    assert_eq!(seat_count(&pool).await, 0, "two requests, no seat held");

    assert_eq!(confirm(&h.app, &bob).await.status, StatusCode::OK);
    let refused = confirm(&h.app, &ada).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert!(refused.body.contains("This event is full"));
    assert!(
        refused.body.contains("bg-amber-50"),
        "in the page's refusal style"
    );

    assert_eq!(
        guest_status(&pool, event.id, "bob@example.com").await,
        Some(AttendanceStatus::Registered)
    );
    assert_eq!(guest_status(&pool, event.id, "ada@example.com").await, None);

    // The refused link was not used up: if a seat frees, it still works.
    sqlx::query("DELETE FROM event_attendance")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(confirm(&h.app, &ada).await.status, StatusCode::OK);
}

// ---------------------------------------------------------------------
// Mail is capped per address, on top of the per-IP limit
// ---------------------------------------------------------------------

#[tokio::test]
async fn an_address_is_mailed_at_most_five_confirmations_an_hour() {
    let pool = fresh_pool().await;
    let h = harness(&pool, None, None).await;
    let event = make_event(&pool, EventVisibility::Public, 0, 0, true, None).await;
    let class = make_class(&pool, 0).await;

    let mut answers = Vec::new();
    for _ in 0..6 {
        answers.push(request_json(&h.app, event.id, "Victim@Example.com").await);
    }
    assert!(
        answers.iter().all(|a| a == &answers[0]),
        "the answer does not change when the mail is withheld: {answers:?}"
    );
    assert_eq!(answers[0].0, StatusCode::OK);

    // The cap is per address across events and classes, and ignores case.
    let reply = send(
        &h.app,
        form_request(
            &format!("/public/series/{}/enroll", class.id),
            "name=Somebody&email=victim%40example.com",
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);

    assert_eq!(h.mail().await.len(), 5);
    assert_eq!(pending_count(&pool).await, 5);

    // Another address is unaffected.
    let (status, _) = request_json(&h.app, event.id, "other@example.com").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h.mail().await.len(), 6);
}

// ---------------------------------------------------------------------
// 7.2b / 7.2c — the feed's one field decides the marketing site's UI
// ---------------------------------------------------------------------

#[tokio::test]
async fn public_events_feed_carries_registration_url_only_when_registerable() {
    let pool = fresh_pool().await;
    let app = harness(&pool, None, None).await.app;

    let free = make_event(&pool, EventVisibility::Public, 0, 0, true, Some(20)).await;
    let paid = make_event(&pool, EventVisibility::Public, 1000, 3000, true, None).await;
    let show_up = make_event(&pool, EventVisibility::Public, 0, 0, false, None).await;
    // Guest registration enabled but members-only: still never advertised.
    let private = make_event(&pool, EventVisibility::MembersOnly, 0, 3000, true, None).await;

    let (status, body) = get(&app, "/public/events").await;
    assert_eq!(status, StatusCode::OK);
    let feed: serde_json::Value = serde_json::from_str(&body).unwrap();
    let entry = |id: Uuid| {
        feed.as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"].as_str() == Some(&id.to_string()))
            .cloned()
            .unwrap_or_else(|| panic!("event {id} is in the feed"))
    };

    let free_entry = entry(free.id);
    assert_eq!(
        free_entry["registration_url"].as_str(),
        Some(format!("http://127.0.0.1/events/{}/register", free.id).as_str()),
        "a zero price must not suppress the URL",
    );
    assert_eq!(free_entry["guest_price_cents"].as_i64(), Some(0));

    let paid_entry = entry(paid.id);
    assert_eq!(
        paid_entry["registration_url"].as_str(),
        Some(format!("http://127.0.0.1/events/{}/register", paid.id).as_str()),
    );
    assert_eq!(paid_entry["guest_price_cents"].as_i64(), Some(3000));

    // The common case: no registration affordance at all.
    let show_up_entry = entry(show_up.id);
    assert!(show_up_entry["registration_url"].is_null());
    assert!(show_up_entry["guest_price_cents"].is_null());

    let private_entry = entry(private.id);
    assert!(
        private_entry["registration_url"].is_null(),
        "a members-only event never advertises registration",
    );
    assert!(private_entry["guest_price_cents"].is_null());
    assert_eq!(private_entry["title"].as_str(), Some("Members-Only Event"));
}

// ---------------------------------------------------------------------
// 4.2 / 4.3 — the page's two other jobs
// ---------------------------------------------------------------------

#[tokio::test]
async fn the_page_offers_member_pricing_and_hides_the_form_when_full() {
    let pool = fresh_pool().await;
    let h = harness(&pool, None, None).await;

    // Members attend free, guests pay — the case where an unknowing
    // member overpays the most.
    let event = make_event(&pool, EventVisibility::Public, 0, 3000, true, Some(1)).await;
    let (status, body) = get(&h.app, &format!("/events/{}/register", event.id)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("$30.00"));
    assert!(
        body.contains("Members pay free") && body.contains("/login"),
        "a member is told before paying, with a way to log in: {body}",
    );

    // A request alone does not fill the only seat.
    let token = request_and_read_token(&h, event.id, "Ada Lovelace", GUEST_EMAIL).await;
    let (_, body) = get(&h.app, &format!("/events/{}/register", event.id)).await;
    assert!(body.contains("1 seat remaining") && body.contains("<form"));

    // Confirming does; then the page says so and offers no form.
    assert_eq!(confirm(&h.app, &token).await.status, StatusCode::SEE_OTHER);
    let (status, body) = get(&h.app, &format!("/events/{}/register", event.id)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("This event is full"));
    assert!(
        !body.contains("<form"),
        "a sold-out page renders no registration form: {body}",
    );
}

// ---------------------------------------------------------------------
// 5.3 / 5.5 — CSRF exemption reaches the parameterized path
// ---------------------------------------------------------------------

#[tokio::test]
async fn the_register_endpoint_is_csrf_exempt_with_no_session() {
    let pool = fresh_pool().await;
    let app = harness(&pool, None, None).await.app;
    let event = make_event(&pool, EventVisibility::Public, 0, 0, true, None).await;

    // No session cookie, no token, no header. If the exempt list matched
    // paths by string equality, the `:id` entry would never match and
    // this would be a 403 the caller can do nothing about.
    let (status, _) = post_form(&app, event.id, GUEST_FORM).await;
    assert_ne!(
        status,
        StatusCode::FORBIDDEN,
        "the anonymous caller has no session to bind a token to",
    );
    assert_eq!(status, StatusCode::SEE_OTHER);

    // A neighbouring path is NOT exempted by the same entry.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/public/events/{}/register/extra", event.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// The confirm POST is anonymous too: the emailed token is all the
/// authorization there is, so the CSRF layer must let it through to be
/// judged on that token.
#[tokio::test]
async fn the_confirm_endpoint_is_csrf_exempt_and_judged_on_its_token() {
    let pool = fresh_pool().await;
    let app = harness(&pool, None, None).await.app;

    let reply = confirm(&app, &"0".repeat(64)).await;
    assert_eq!(
        reply.status,
        StatusCode::BAD_REQUEST,
        "reached the handler, which refused the token"
    );

    let neighbour = send(&app, form_request("/register/confirm/extra", "token=x")).await;
    assert_eq!(neighbour.status, StatusCode::FORBIDDEN);
    let neighbour = send(&app, form_request("/register", "token=x")).await;
    assert_eq!(neighbour.status, StatusCode::FORBIDDEN);
}

// ---------------------------------------------------------------------
// 7.8 — the protections, in order, writing nothing when they fire
// ---------------------------------------------------------------------

#[tokio::test]
async fn a_rate_limited_request_never_reaches_the_provider_or_sends_mail() {
    let pool = fresh_pool().await;
    // Counting verifier: the assertion is that it is NOT consulted by
    // the request the limiter rejects.
    let verifier = Arc::new(FakeVerifier::new(|_t| Ok(())));
    let h = harness(&pool, Some(verifier.clone()), None).await;
    let event = make_event(&pool, EventVisibility::Public, 0, 0, true, None).await;

    // The money limiter's budget in tests is 10 per 60s.
    for i in 0..10 {
        let (status, _) = post_form(
            &h.app,
            event.id,
            &format!("name=Guest+{i}&email=g{i}%40example.com&captcha_token=tok"),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::SEE_OTHER,
            "request {i} should be served"
        );
    }
    assert_eq!(verifier.call_count(), 10);

    let (status, _) = post_form(
        &h.app,
        event.id,
        "name=Over&email=over%40example.com&captcha_token=tok",
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        verifier.call_count(),
        10,
        "the limiter runs BEFORE the provider, so a bursting IP can't burn the quota",
    );
    assert_eq!(pending_count(&pool).await, 10);
    assert!(
        h.mail().await.iter().all(|m| m.to != "over@example.com"),
        "a rate-limited request sends nothing",
    );
    assert_eq!(seat_count(&pool).await, 0);
}

#[tokio::test]
async fn a_failed_bot_challenge_writes_nothing() {
    let pool = fresh_pool().await;
    let verifier = Arc::new(FakeVerifier::new(|_t| {
        Err(VerifyError::Invalid {
            provider_codes: vec!["bad-token".to_string()],
        })
    }));
    let h = harness(&pool, Some(verifier), None).await;
    let event = make_event(&pool, EventVisibility::Public, 0, 3000, true, None).await;

    let (status, _) = post_form(&h.app, event.id, &format!("{GUEST_FORM}&captcha_token=tok")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "fail closed");
    assert_eq!(pending_count(&pool).await, 0, "no pending registration");
    assert!(h.mail().await.is_empty(), "no mail");
    assert_eq!(seat_count(&pool).await, 0, "no seat claimed");
    assert_eq!(payment_count(&pool).await, 0, "no payment row created");
}

// ---------------------------------------------------------------------
// 5.4 — the CORS allowlist covers the endpoint for the marketing origin
// ---------------------------------------------------------------------

#[tokio::test]
async fn the_marketing_origin_is_allowed_to_call_the_register_endpoint() {
    let pool = fresh_pool().await;
    let origin = "https://neontemple.example";
    let app = harness(&pool, None, Some(origin.to_string())).await.app;
    let event = make_event(&pool, EventVisibility::Public, 0, 0, true, None).await;

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/public/events/{}/register", event.id))
                .header("origin", origin)
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "name": "Ada", "email": GUEST_EMAIL }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some(origin),
        "the same allowlist that covers /public/signup covers this endpoint",
    );
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "and the JSON caller is served"
    );

    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"].as_str(), Some("check_email"));
    assert!(json["message"].as_str().unwrap().contains("email"));
    assert!(json.get("checkout_url").is_none(), "{json}");
}

// ---------------------------------------------------------------------
// The paid path: nothing until confirmed, then a held seat and Stripe
// ---------------------------------------------------------------------

#[tokio::test]
async fn a_paid_registration_reaches_checkout_only_after_confirmation() {
    let pool = fresh_pool().await;
    let h = harness(&pool, None, None).await;
    let event = make_event(&pool, EventVisibility::Public, 0, 3000, true, Some(2)).await;

    let (status, location) = post_form(&h.app, event.id, GUEST_FORM).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(
        location
            .as_deref()
            .unwrap_or_default()
            .contains("check_email=1"),
        "the request goes back to the page, not to a payment provider: {location:?}",
    );
    assert_eq!(guest_status(&pool, event.id, GUEST_EMAIL).await, None);
    assert_eq!(payment_count(&pool).await, 0);
    assert_eq!(h.checkout_sessions(), 0, "no Checkout session yet");

    let token = h.token_for(GUEST_EMAIL).await;
    let (status, body) = get(&h.app, &format!("{CONFIRM_PATH}?token={token}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("$30.00"), "the price is on the confirm page");
    assert_eq!(h.checkout_sessions(), 0, "opening the link charges nothing");

    let reply = confirm(&h.app, &token).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    let location = reply.location.unwrap_or_default();
    assert!(
        location.contains("checkout.example.test") || location.contains("stripe"),
        "the browser is sent to the payment provider: {location:?}",
    );
    assert_eq!(
        guest_status(&pool, event.id, GUEST_EMAIL).await,
        Some(AttendanceStatus::PendingPayment),
        "the seat is held, not confirmed — only the webhook confirms it",
    );
    assert_eq!(payment_count(&pool).await, 1, "one Pending placeholder");
    assert_eq!(h.checkout_sessions(), 1);
}

// ---------------------------------------------------------------------
// Classes: the same flow at series scope
// ---------------------------------------------------------------------

async fn enrollment_status(
    pool: &SqlitePool,
    series_id: Uuid,
    email: &str,
) -> Option<AttendanceStatus> {
    SqliteSeriesEnrollmentRepository::new(pool.clone())
        .find(
            series_id,
            &Attendee::Guest {
                name: "ignored".to_string(),
                email: email.to_string(),
            },
        )
        .await
        .unwrap()
        .map(|enrollment| enrollment.status)
}

#[tokio::test]
async fn a_class_enrollment_is_confirmed_by_email_free_and_paid() {
    let pool = fresh_pool().await;
    let h = harness(&pool, None, None).await;

    for (price, email) in [(0, "free@example.com"), (4000, "paid@example.com")] {
        let class = make_class(&pool, price).await;
        let page = format!("/classes/{}/register", class.id);
        let form = format!("name=Ada+Lovelace&email={}", urlencoding::encode(email));

        let reply = send(
            &h.app,
            form_request(&format!("/public/series/{}/enroll", class.id), &form),
        )
        .await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER);
        assert_eq!(
            reply.location.as_deref(),
            Some(format!("http://127.0.0.1{page}?check_email=1").as_str()),
        );
        let (_, body) = get(&h.app, &format!("{page}?check_email=1")).await;
        assert!(body.contains("Check your email") && body.contains("bg-green-50"));
        assert_eq!(
            enrollment_status(&pool, class.id, email).await,
            None,
            "a request holds no place"
        );

        let token = h.token_for(email).await;
        let (status, body) = get(&h.app, &format!("{CONFIRM_PATH}?token={token}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Intro to Lockpicking"));
        assert!(body.contains("1 session remaining"));
        assert_eq!(enrollment_status(&pool, class.id, email).await, None);

        let reply = confirm(&h.app, &token).await;
        if price == 0 {
            assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
            assert!(reply.body.contains("enrolled"));
            assert_eq!(
                enrollment_status(&pool, class.id, email).await,
                Some(AttendanceStatus::Registered)
            );
            assert_eq!(h.checkout_sessions(), 0);
        } else {
            assert_eq!(reply.status, StatusCode::SEE_OTHER);
            assert_eq!(
                enrollment_status(&pool, class.id, email).await,
                Some(AttendanceStatus::PendingPayment)
            );
            assert_eq!(h.checkout_sessions(), 1);
        }
    }
}

// ---------------------------------------------------------------------
// Only a declared form or JSON body is read
// ---------------------------------------------------------------------

// JSON under any label a browser will send cross-origin without a
// preflight is refused, so the CORS allowlist is what admits a `fetch`.
#[tokio::test]
async fn json_under_another_content_type_is_refused() {
    let pool = fresh_pool().await;
    let app = harness(&pool, None, None).await.app;
    let event = make_event(&pool, EventVisibility::Public, 0, 0, true, None).await;
    let json = serde_json::json!({ "name": "Ada", "email": GUEST_EMAIL }).to_string();

    for content_type in [
        Some("text/plain"),
        Some("text/plain;charset=UTF-8"),
        Some("multipart/form-data"),
        Some("application/jsonp"),
        None,
    ] {
        let (status, _) = post_as(&app, event.id, content_type, &json).await;
        assert_eq!(
            status,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "content type {content_type:?}",
        );
    }
    assert_eq!(
        pending_count(&pool).await,
        0,
        "a refused body requests nothing"
    );

    let class_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/public/series/{}/enroll", Uuid::new_v4()))
                .header("content-type", "text/plain")
                .body(Body::from(json.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(class_resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let (status, _) = post_as(
        &app,
        event.id,
        Some("application/json; charset=utf-8"),
        &json,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pending_count(&pool).await, 1);
    assert_eq!(seat_count(&pool).await, 0);
}
