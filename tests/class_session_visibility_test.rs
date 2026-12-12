//! A class read through each person's own view of its sessions.
//!
//! Visibility lives on each occurrence, not on the series, so the
//! sessions of one class can differ: an admin editing "this and future"
//! leaves a class whose first night is `Public` and whose later nights
//! are `AdminOnly`. What a person is shown, sold and seated on is the
//! sessions they may see — a guest the `Public` ones, a member all but
//! the `AdminOnly` ones, an admin every one — on the class page, in the
//! confirmation email, on the Checkout line item, at the completion
//! webhook, and when the horizon rolls forward.
//!
//! Run with: cargo test --features test-utils --test class_session_visibility_test

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    Router,
};
use chrono::{DateTime, Duration, Utc};
use coterie::{
    api::state::AppState,
    domain::{
        AttendanceStatus, Attendee, CreateMemberRequest, Event, EventSeries, EventType,
        EventVisibility, Member, MemberStatus, Payer, Payment, Recurrence, SeriesPassPricing,
        StripeRef, UpdateMemberRequest, WeekdayCode,
    },
    email::{EmailMessage, EmailSender},
    error::Result as CoterieResult,
    payments::{
        fake_gateway::{FakeCall, FakeStripeGateway},
        gateway::{CreateCheckoutInput, StripeGateway},
        StripeClient, StripeHandle, WebhookDispatcher,
    },
    repository::{
        EventRepository, MemberRepository, PaymentRepository, SeriesEnrollmentRepository,
        SqliteMemberRepository, SqlitePaymentRepository,
    },
    service::recurring_event_service::DEFAULT_HORIZON,
};
use serde_json::json;
use sqlx::SqlitePool;
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{build_app_state_with, build_checkout_session, fresh_pool};

const PUBLIC_TITLE: &str = "Intro to Lockpicking";
const HIDDEN_TITLE: &str = "Board Revocation Rehearsal";
const HIDDEN_DESCRIPTION: &str = "Keyholder audit, closed session";
const HIDDEN_LOCATION: &str = "The Back Office";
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
    pool: SqlitePool,
    state: AppState,
    app: Router,
    mailbox: Arc<Mailbox>,
    stripe: Arc<FakeStripeGateway>,
    dispatcher: WebhookDispatcher,
    /// The admin every class here is created by. Also what keeps the
    /// setup middleware from redirecting every request to `/setup`.
    creator: Member,
}

/// One session of a class under test.
struct Session {
    day_offset: i64,
    visibility: EventVisibility,
    hidden: bool,
}

fn public(day_offset: i64) -> Session {
    Session {
        day_offset,
        visibility: EventVisibility::Public,
        hidden: false,
    }
}

fn members_only(day_offset: i64) -> Session {
    Session {
        day_offset,
        visibility: EventVisibility::MembersOnly,
        hidden: false,
    }
}

/// An `AdminOnly` session carrying the title, description and location
/// nobody but an admin may read.
fn admin_only(day_offset: i64) -> Session {
    Session {
        day_offset,
        visibility: EventVisibility::AdminOnly,
        hidden: true,
    }
}

fn free_for_all() -> SeriesPassPricing {
    SeriesPassPricing {
        member_price_cents: 0,
        guest_price_cents: 0,
        guest_registration_enabled: true,
        max_enrollments: None,
    }
}

fn priced(member_price_cents: i64, guest_price_cents: i64) -> SeriesPassPricing {
    SeriesPassPricing {
        member_price_cents,
        guest_price_cents,
        guest_registration_enabled: true,
        max_enrollments: None,
    }
}

/// The api ∪ web app with the setup check, a fake Stripe gateway and a
/// readable mailbox. The top-level CSRF layer is left off: the member
/// and admin posts here would each need a token, and CSRF is not what
/// is under test.
async fn harness() -> Harness {
    let pool = fresh_pool().await;
    let payment_repo: Arc<dyn PaymentRepository> =
        Arc::new(SqlitePaymentRepository::new(pool.clone()));
    let member_repo: Arc<dyn MemberRepository> =
        Arc::new(SqliteMemberRepository::new(pool.clone()));
    let stripe = Arc::new(FakeStripeGateway::new());
    let gw: Arc<dyn StripeGateway> = stripe.clone();
    let client = Arc::new(StripeClient::with_gateway(
        gw.clone(),
        payment_repo,
        member_repo,
    ));
    let handle = Arc::new(StripeHandle::preloaded(Some(client), None));

    let mailbox = Arc::new(Mailbox::default());
    let state = build_app_state_with(pool.clone(), Some(handle), None, None, mailbox.clone()).await;

    let ctx = &state.service_context;
    let dispatcher = WebhookDispatcher::new(
        gw,
        "whsec_test_dummy".to_string(),
        ctx.payment_repo.clone(),
        ctx.member_repo.clone(),
        ctx.event_repo.clone(),
        ctx.series_enrollment_repo.clone(),
        ctx.processed_events_repo.clone(),
        ctx.membership_type_service.clone(),
        ctx.integration_manager.clone(),
        ctx.audit_service.clone(),
    );

    let app = coterie::api::create_app(state.clone())
        .merge(coterie::web::create_web_routes(state.clone()))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            coterie::api::middleware::setup::require_setup,
        ));

    let creator = new_member(&state, "creator", true).await.0;
    Harness {
        pool,
        state,
        app,
        mailbox,
        stripe,
        dispatcher,
        creator,
    }
}

/// An Active member (optionally an admin) plus a live session token.
async fn new_member(state: &AppState, tag: &str, is_admin: bool) -> (Member, String) {
    let suffix = Uuid::new_v4();
    let members = &state.service_context.member_repo;
    let member = members
        .create(CreateMemberRequest {
            email: format!("{tag}-{suffix}@example.com"),
            username: format!("u_{}", suffix.simple()),
            full_name: format!("Member {tag}"),
            password: "p4ssword_long_enough".into(),
            membership_type_id: None,
            ..Default::default()
        })
        .await
        .expect("create member");
    let member = members
        .update(
            member.id,
            UpdateMemberRequest {
                status: Some(MemberStatus::Active),
                ..Default::default()
            },
        )
        .await
        .expect("activate member");
    let member = if is_admin {
        members.set_admin(member.id, true).await.expect("set admin")
    } else {
        member
    };
    let (_, token) = state
        .service_context
        .auth_service
        .create_session(member.id, 24)
        .await
        .expect("create session");
    (member, token)
}

impl Harness {
    fn events(&self) -> &Arc<dyn EventRepository> {
        &self.state.service_context.event_repo
    }

    fn enrollments(&self) -> &Arc<dyn SeriesEnrollmentRepository> {
        &self.state.service_context.series_enrollment_repo
    }

    async fn member(&self, tag: &str, is_admin: bool) -> (Member, String) {
        new_member(&self.state, tag, is_admin).await
    }

    /// A bounded class with one occurrence per entry of `sessions`, in
    /// order.
    async fn class(
        &self,
        pricing: SeriesPassPricing,
        sessions: &[Session],
    ) -> (EventSeries, Vec<Event>) {
        let now = Utc::now();
        let last = sessions.iter().map(|s| s.day_offset).max().unwrap_or(0);
        let series = self
            .state
            .service_context
            .event_series_repo
            .create(EventSeries {
                id: Uuid::new_v4(),
                rule_kind: "weekly_by_day".to_string(),
                rule_json: r#"{"kind":"weekly_by_day","interval":1,"weekdays":["tue"]}"#
                    .to_string(),
                until_date: Some(now + Duration::days(last + 1)),
                materialized_through: now + Duration::days(last),
                member_price_cents: pricing.member_price_cents,
                guest_price_cents: pricing.guest_price_cents,
                guest_registration_enabled: pricing.guest_registration_enabled,
                max_enrollments: pricing.max_enrollments,
                created_by: self.creator.id,
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("create series");

        let mut occurrences = Vec::new();
        for (idx, session) in sessions.iter().enumerate() {
            let (title, description, location) = if session.hidden {
                (HIDDEN_TITLE, HIDDEN_DESCRIPTION, Some(HIDDEN_LOCATION))
            } else {
                (PUBLIC_TITLE, "Six Tuesdays", Some("The Shop"))
            };
            occurrences.push(
                self.events()
                    .create(Event {
                        id: Uuid::new_v4(),
                        title: title.to_string(),
                        description: description.to_string(),
                        event_type: EventType::Workshop,
                        event_type_id: None,
                        visibility: session.visibility.clone(),
                        start_time: now + Duration::days(session.day_offset),
                        end_time: None,
                        timezone: "UTC".to_string(),
                        location: location.map(str::to_string),
                        max_attendees: None,
                        rsvp_required: true,
                        member_price_cents: 0,
                        guest_price_cents: 0,
                        guest_registration_enabled: false,
                        image_url: None,
                        created_by: self.creator.id,
                        created_at: now,
                        updated_at: now,
                        series_id: Some(series.id),
                        occurrence_index: Some((idx + 1) as i32),
                    })
                    .await
                    .expect("create occurrence"),
            );
        }
        (series, occurrences)
    }

    async fn get(&self, uri: &str, session: Option<&str>) -> (StatusCode, String) {
        let mut request = Request::builder().uri(uri);
        if let Some(session) = session {
            request = request.header(header::COOKIE, format!("session={session}"));
        }
        let reply = self.send(request.body(Body::empty()).unwrap()).await;
        (reply.status, reply.body)
    }

    async fn send(&self, request: Request<Body>) -> Reply {
        let resp = self.app.clone().oneshot(request).await.unwrap();
        let status = resp.status();
        let header_of = |name: &str| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let location = header_of("location");
        let hx_redirect = header_of("HX-Redirect");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        Reply {
            status,
            location,
            hx_redirect,
            body: String::from_utf8_lossy(&body).to_string(),
        }
    }

    async fn class_page(&self, series_id: Uuid, session: Option<&str>) -> (StatusCode, String) {
        self.get(&format!("/classes/{series_id}/register"), session)
            .await
    }

    /// `POST /portal/api/series/:id/enroll` as the member `session` belongs to.
    async fn member_enroll(&self, series_id: Uuid, session: &str) -> Reply {
        self.send(
            Request::builder()
                .method("POST")
                .uri(format!("/portal/api/series/{series_id}/enroll"))
                .header(header::COOKIE, format!("session={session}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// The public enroll form, as the class page posts it.
    async fn guest_request(&self, series_id: Uuid, email: &str) -> Reply {
        self.send(form_request(
            &format!("/public/series/{series_id}/enroll"),
            &format!("name=Ada+Lovelace&email={}", urlencoding::encode(email)),
            None,
        ))
        .await
    }

    /// Request a guest enrollment and press Confirm on the emailed link.
    async fn guest_enroll(&self, series_id: Uuid, email: &str) -> Reply {
        let reply = self.guest_request(series_id, email).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        let token = token_in(&self.confirmation_mail(email).await.text_body);
        self.send(form_request(CONFIRM_PATH, &format!("token={token}"), None))
            .await
    }

    /// The most recent confirmation email sent to `to`.
    async fn confirmation_mail(&self, to: &str) -> EmailMessage {
        self.state.service_context.integration_manager.flush().await;
        self.mailbox
            .0
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m.to == to && m.text_body.contains(CONFIRM_PATH))
            .cloned()
            .unwrap_or_else(|| panic!("a confirmation email to {to}"))
    }

    async fn seat(&self, occurrence: &Event, attendee: &Attendee) -> Option<AttendanceStatus> {
        self.events()
            .attendance_status(occurrence.id, attendee)
            .await
            .unwrap()
    }

    async fn member_seat(&self, occurrence: &Event, member: &Member) -> Option<AttendanceStatus> {
        self.seat(occurrence, &Attendee::Member(member.id)).await
    }

    async fn guest_seat(&self, occurrence: &Event, email: &str) -> Option<AttendanceStatus> {
        self.seat(occurrence, &guest(email)).await
    }

    async fn enrollment_status(
        &self,
        series_id: Uuid,
        enrollee: &Attendee,
    ) -> Option<AttendanceStatus> {
        self.enrollments()
            .find(series_id, enrollee)
            .await
            .unwrap()
            .map(|e| e.status)
    }

    fn checkout_sessions(&self) -> Vec<CreateCheckoutInput> {
        self.stripe
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                FakeCall::CreateCheckoutSession(input) => Some(input),
                _ => None,
            })
            .collect()
    }

    async fn pass_payment(&self, series_id: Uuid, payer: &Payer) -> Payment {
        self.state
            .service_context
            .payment_repo
            .find_series_pass_payment(series_id, payer)
            .await
            .unwrap()
            .expect("a series-pass payment")
    }

    /// Drive the completion webhook for the pass `payer` is checking out.
    async fn complete_pass(&self, series_id: Uuid, payer: &Payer) -> Payment {
        let payment = self.pass_payment(series_id, payer).await;
        let session_id = match payment.external_id.as_ref() {
            Some(StripeRef::CheckoutSession(id)) => id.clone(),
            other => panic!("expected a checkout session ref, got {other:?}"),
        };
        let billing = self
            .state
            .service_context
            .billing_service("http://localhost:3000".to_string());
        self.dispatcher
            .dispatch_checkout_session_completed(
                build_checkout_session(
                    &session_id,
                    Some(&format!("pi_{}", payment.id.simple())),
                    json!({
                        "payment_type": "series_pass",
                        "series_id": series_id.to_string(),
                    }),
                    payment.amount_cents,
                ),
                &billing,
            )
            .await
            .expect("completion webhook");
        payment
    }

    async fn set_visibility(&self, occurrence: &Event, visibility: &str) {
        sqlx::query("UPDATE events SET visibility = ? WHERE id = ?")
            .bind(visibility)
            .bind(occurrence.id.to_string())
            .execute(&self.pool)
            .await
            .unwrap();
    }
}

struct Reply {
    status: StatusCode,
    location: Option<String>,
    hx_redirect: Option<String>,
    body: String,
}

fn form_request(uri: &str, body: &str, session: Option<&str>) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded");
    if let Some(session) = session {
        request = request.header(header::COOKIE, format!("session={session}"));
    }
    request.body(Body::from(body.to_string())).unwrap()
}

fn token_in(body: &str) -> String {
    let marker = format!("{CONFIRM_PATH}?token=");
    let start = body.find(&marker).expect("a confirmation link") + marker.len();
    body[start..]
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .collect()
}

fn guest(email: &str) -> Attendee {
    Attendee::Guest {
        name: "Ada Lovelace".to_string(),
        email: email.to_string(),
    }
}

fn guest_payer(email: &str) -> Payer {
    Payer::PublicDonor {
        name: "Ada Lovelace".to_string(),
        email: email.to_string(),
    }
}

/// The session's date as the class page lists it.
fn listed_date(occurrence: &Event) -> String {
    occurrence.start_time.format("%b %-d, %Y").to_string()
}

/// The session's date as the "starting …" line and the emails phrase it.
fn long_date(occurrence: &Event) -> String {
    occurrence.start_time.format("%B %-d, %Y").to_string()
}

/// Nothing of the hidden session — what it is called, what it is about,
/// where or when it is — appears in `text`.
fn assert_nothing_hidden(text: &str, hidden: &Event, context: &str) {
    for (what, needle) in [
        ("title", HIDDEN_TITLE.to_string()),
        ("description", HIDDEN_DESCRIPTION.to_string()),
        ("location", HIDDEN_LOCATION.to_string()),
        ("date", listed_date(hidden)),
        ("date", long_date(hidden)),
    ] {
        assert!(
            !text.contains(&needle),
            "{context}: the hidden session's {what} ({needle}) must not appear in: {text}",
        );
    }
}

fn without_id(body: &str, id: Uuid) -> String {
    body.replace(&id.to_string(), "<series-id>")
}

// ---------------------------------------------------------------------
// First session public, a later one admin-only
// ---------------------------------------------------------------------

#[tokio::test]
async fn class_page_lists_only_the_sessions_a_visitor_may_see() {
    let h = harness().await;
    let (series, occ) = h.class(free_for_all(), &[public(7), admin_only(14)]).await;

    let (status, body) = h.class_page(series.id, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(PUBLIC_TITLE));
    assert!(
        body.contains(&listed_date(&occ[0])),
        "the public session's date is listed: {body}",
    );
    assert!(
        body.contains("1 session remaining"),
        "the count is the sessions a guest would be enrolled in: {body}",
    );
    assert_nothing_hidden(&body, &occ[1], "anonymous class page");
}

#[tokio::test]
async fn guest_is_enrolled_in_public_sessions_only() {
    let h = harness().await;
    let (series, occ) = h.class(free_for_all(), &[public(7), admin_only(14)]).await;
    let email = "ada@example.com";

    let reply = h.guest_enroll(series.id, email).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_nothing_hidden(&reply.body, &occ[1], "confirmation page");

    let mail = h.confirmation_mail(email).await;
    assert!(mail.text_body.contains("1 session remaining"));
    for part in [&mail.subject, &mail.text_body, &mail.html_body] {
        assert_nothing_hidden(part, &occ[1], "confirmation email");
    }

    assert_eq!(
        h.enrollment_status(series.id, &guest(email)).await,
        Some(AttendanceStatus::Registered),
    );
    assert_eq!(
        h.guest_seat(&occ[0], email).await,
        Some(AttendanceStatus::Registered),
    );
    assert_eq!(
        h.guest_seat(&occ[1], email).await,
        None,
        "a guest holds no seat on a session they may not see",
    );
}

#[tokio::test]
async fn member_is_enrolled_in_the_sessions_they_may_see() {
    let h = harness().await;
    let (series, occ) = h
        .class(
            free_for_all(),
            &[public(7), members_only(14), admin_only(21)],
        )
        .await;
    let (member, member_session) = h.member("m", false).await;
    let (admin, admin_session) = h.member("a", true).await;
    let email = "ada@example.com";

    let reply = h.member_enroll(series.id, &member_session).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(
        reply.body.contains("You're enrolled"),
        "the member is enrolled: {}",
        reply.body,
    );
    assert_nothing_hidden(&reply.body, &occ[2], "member enroll fragment");
    assert_eq!(
        h.member_seat(&occ[0], &member).await,
        Some(AttendanceStatus::Registered),
    );
    assert_eq!(
        h.member_seat(&occ[1], &member).await,
        Some(AttendanceStatus::Registered),
        "a member is seated on a members-only session",
    );
    assert_eq!(
        h.member_seat(&occ[2], &member).await,
        None,
        "a member holds no seat on an admin-only session",
    );

    let reply = h.member_enroll(series.id, &admin_session).await;
    assert_eq!(reply.status, StatusCode::OK);
    for occurrence in &occ {
        assert_eq!(
            h.member_seat(occurrence, &admin).await,
            Some(AttendanceStatus::Registered),
            "an admin is seated on every session",
        );
    }

    let reply = h.guest_enroll(series.id, email).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        h.guest_seat(&occ[0], email).await,
        Some(AttendanceStatus::Registered),
    );
    for hidden in &occ[1..] {
        assert_eq!(
            h.guest_seat(hidden, email).await,
            None,
            "a guest is seated on public sessions only",
        );
    }
}

#[tokio::test]
async fn signed_in_member_sees_their_own_sessions_on_the_class_page() {
    let h = harness().await;
    let (series, occ) = h
        .class(
            free_for_all(),
            &[public(7), members_only(14), admin_only(21)],
        )
        .await;
    let (_, member_session) = h.member("m", false).await;

    let (status, body) = h.class_page(series.id, Some(&member_session)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("2 sessions remaining"),
        "a member is told how many sessions enrolling covers for them: {body}",
    );
    assert!(body.contains(&listed_date(&occ[1])));
    assert_nothing_hidden(&body, &occ[2], "member class page");

    let (_, body) = h.class_page(series.id, None).await;
    assert!(body.contains("1 session remaining"), "{body}");
    assert!(
        !body.contains(&listed_date(&occ[1])),
        "a members-only session's date is not listed to a visitor: {body}",
    );
}

// ---------------------------------------------------------------------
// First session admin-only, a later one public
// ---------------------------------------------------------------------

#[tokio::test]
async fn class_with_a_hidden_first_session_is_offered_by_its_public_ones() {
    let h = harness().await;
    let (series, occ) = h.class(free_for_all(), &[admin_only(7), public(14)]).await;
    let email = "ada@example.com";

    let (status, body) = h.class_page(series.id, None).await;
    assert_eq!(status, StatusCode::OK, "the class has a public session");
    assert!(body.contains(PUBLIC_TITLE));
    assert!(body.contains(&listed_date(&occ[1])));
    assert!(body.contains("1 session remaining"));
    assert_nothing_hidden(&body, &occ[0], "anonymous class page");

    let reply = h.guest_enroll(series.id, email).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_nothing_hidden(&reply.body, &occ[0], "confirmation page");
    let mail = h.confirmation_mail(email).await;
    assert!(mail.subject.contains(PUBLIC_TITLE));
    for part in [&mail.subject, &mail.text_body, &mail.html_body] {
        assert_nothing_hidden(part, &occ[0], "confirmation email");
    }
    assert_eq!(h.guest_seat(&occ[0], email).await, None);
    assert_eq!(
        h.guest_seat(&occ[1], email).await,
        Some(AttendanceStatus::Registered),
    );
}

#[tokio::test]
async fn checkout_names_the_class_from_a_session_the_buyer_may_see() {
    let h = harness().await;
    let (series, occ) = h
        .class(priced(12_000, 4_000), &[admin_only(7), public(14)])
        .await;
    let (member, member_session) = h.member("m", false).await;
    let email = "ada@example.com";

    let reply = h.member_enroll(series.id, &member_session).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(
        reply.hx_redirect.is_some(),
        "the member is sent to Checkout: {}",
        reply.body,
    );
    assert_nothing_hidden(&reply.body, &occ[0], "member enroll fragment");

    let reply = h.guest_enroll(series.id, email).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert!(reply.location.is_some());

    let sessions = h.checkout_sessions();
    assert_eq!(sessions.len(), 2);
    for session in &sessions {
        let item = &session.line_items[0];
        assert_eq!(item.product_name, PUBLIC_TITLE);
        assert_nothing_hidden(
            item.product_description.as_deref().unwrap_or_default(),
            &occ[0],
            "Checkout line item",
        );
    }
    for payer in [Payer::Member(member.id), guest_payer(email)] {
        let payment = h.pass_payment(series.id, &payer).await;
        assert_nothing_hidden(&payment.description, &occ[0], "payment description");
    }
}

// ---------------------------------------------------------------------
// Every session admin-only: the class is unknown to everyone else
// ---------------------------------------------------------------------

#[tokio::test]
async fn class_with_no_visible_session_answers_as_an_unknown_one() {
    let h = harness().await;
    let (series, occ) = h
        .class(free_for_all(), &[admin_only(7), admin_only(14)])
        .await;
    let (member, member_session) = h.member("m", false).await;
    let unknown = Uuid::new_v4();

    let (status, body) = h.class_page(series.id, None).await;
    let (unknown_status, unknown_body) = h.class_page(unknown, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!((status, &body), (unknown_status, &unknown_body));

    let reply = h.guest_request(series.id, "ada@example.com").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        h.guest_request(unknown, "ada@example.com").await.status,
        StatusCode::NOT_FOUND,
    );

    let reply = h.member_enroll(series.id, &member_session).await;
    let unknown_reply = h.member_enroll(unknown, &member_session).await;
    assert!(reply.body.contains("Class not found"), "{}", reply.body);
    assert_eq!(
        without_id(&reply.body, series.id),
        without_id(&unknown_reply.body, unknown),
    );
    assert!(reply.hx_redirect.is_none());
    assert_eq!(
        h.enrollment_status(series.id, &Attendee::Member(member.id))
            .await,
        None,
    );
    for occurrence in &occ {
        assert_eq!(h.member_seat(occurrence, &member).await, None);
    }
}

/// A class whose only session a visitor may see has already started is
/// still served — with nothing left to sell — exactly as a finished
/// class is, whatever is still to come for other people.
#[tokio::test]
async fn class_whose_public_sessions_have_started_has_nothing_left_to_sell() {
    let h = harness().await;
    let (series, occ) = h.class(free_for_all(), &[public(-7), admin_only(7)]).await;
    let (member, member_session) = h.member("m", false).await;

    let (status, body) = h.class_page(series.id, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("This class has finished"),
        "nothing remains for a visitor: {body}",
    );
    assert_nothing_hidden(&body, &occ[1], "anonymous class page");

    let reply = h.guest_request(series.id, "ada@example.com").await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);

    let reply = h.member_enroll(series.id, &member_session).await;
    assert!(
        reply.body.contains("This class has finished"),
        "nothing remains for a member either: {}",
        reply.body,
    );
    assert_eq!(h.member_seat(&occ[1], &member).await, None);
    assert_eq!(
        h.enrollment_status(series.id, &Attendee::Member(member.id))
            .await,
        None,
    );
}

// ---------------------------------------------------------------------
// The paid path: seats are written by the completion webhook
// ---------------------------------------------------------------------

#[tokio::test]
async fn paid_pass_seats_the_buyer_on_the_sessions_they_may_see() {
    let h = harness().await;
    let (series, occ) = h
        .class(
            priced(12_000, 4_000),
            &[public(7), members_only(14), admin_only(21)],
        )
        .await;
    let (member, member_session) = h.member("m", false).await;
    let (admin, admin_session) = h.member("a", true).await;
    let email = "ada@example.com";

    for session in [&member_session, &admin_session] {
        let reply = h.member_enroll(series.id, session).await;
        assert!(reply.hx_redirect.is_some(), "{}", reply.body);
    }
    let reply = h.guest_enroll(series.id, email).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);

    for occurrence in &occ {
        assert_eq!(h.member_seat(occurrence, &member).await, None);
        assert_eq!(h.guest_seat(occurrence, email).await, None);
    }

    h.complete_pass(series.id, &Payer::Member(member.id)).await;
    h.complete_pass(series.id, &Payer::Member(admin.id)).await;
    h.complete_pass(series.id, &guest_payer(email)).await;

    let registered = Some(AttendanceStatus::Registered);
    assert_eq!(h.member_seat(&occ[0], &member).await, registered);
    assert_eq!(h.member_seat(&occ[1], &member).await, registered);
    assert_eq!(
        h.member_seat(&occ[2], &member).await,
        None,
        "a paid pass does not seat a member on an admin-only session",
    );
    for occurrence in &occ {
        assert_eq!(h.member_seat(occurrence, &admin).await, registered);
    }
    assert_eq!(h.guest_seat(&occ[0], email).await, registered);
    assert_eq!(
        h.guest_seat(&occ[1], email).await,
        None,
        "a paid pass does not seat a guest on a members-only session",
    );
    assert_eq!(h.guest_seat(&occ[2], email).await, None);
}

// ---------------------------------------------------------------------
// The admin at-the-door / comp path
// ---------------------------------------------------------------------

#[tokio::test]
async fn comped_enrollee_is_seated_on_the_sessions_they_may_see() {
    let h = harness().await;
    let (series, occ) = h
        .class(priced(12_000, 4_000), &[admin_only(7), public(14)])
        .await;
    let (member, _) = h.member("m", false).await;
    let (_, admin_session) = h.member("a", true).await;

    let reply = h
        .send(form_request(
            &format!("/portal/admin/events/series/{}/enrollments/comp", series.id),
            &format!("member_id={}", member.id),
            Some(&admin_session),
        ))
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(reply.body.contains("Enrollment comped"), "{}", reply.body);

    assert_eq!(
        h.enrollment_status(series.id, &Attendee::Member(member.id))
            .await,
        Some(AttendanceStatus::Registered),
    );
    assert_eq!(h.member_seat(&occ[0], &member).await, None);
    assert_eq!(
        h.member_seat(&occ[1], &member).await,
        Some(AttendanceStatus::Registered),
    );
    let payment = h.pass_payment(series.id, &Payer::Member(member.id)).await;
    assert!(payment.description.contains(PUBLIC_TITLE));
    assert_nothing_hidden(&payment.description, &occ[0], "payment description");
}

// ---------------------------------------------------------------------
// Roll-forward: a newly materialized session
// ---------------------------------------------------------------------

fn next_tuesday(from: DateTime<Utc>) -> DateTime<Utc> {
    use chrono::{Datelike, Weekday};
    let days = (Weekday::Tue.num_days_from_monday() as i64
        - from.weekday().num_days_from_monday() as i64)
        .rem_euclid(7);
    from + Duration::days(days)
}

#[tokio::test]
async fn roll_forward_seats_only_enrollees_who_may_see_the_new_session() {
    let h = harness().await;
    let recurring = &h.state.service_context.recurring_event_service;
    let start = next_tuesday(Utc::now() + Duration::days(7));
    let created = recurring
        .create_series_with_initial_materialization(
            Recurrence::WeeklyByDay {
                interval: 1,
                weekdays: vec![WeekdayCode::Tue],
            },
            Event {
                id: Uuid::new_v4(),
                title: PUBLIC_TITLE.to_string(),
                description: "Six Tuesdays".to_string(),
                event_type: EventType::Workshop,
                event_type_id: None,
                visibility: EventVisibility::Public,
                start_time: start,
                end_time: None,
                timezone: "UTC".to_string(),
                location: None,
                max_attendees: None,
                rsvp_required: true,
                member_price_cents: 0,
                guest_price_cents: 0,
                guest_registration_enabled: false,
                image_url: None,
                created_by: h.creator.id,
                created_at: Utc::now(),
                updated_at: Utc::now(),
                series_id: None,
                occurrence_index: None,
            },
            // Well past the initial horizon, so the roll-forward below
            // always has Tuesdays left to materialize.
            Some(Utc::now() + DEFAULT_HORIZON + Duration::days(90)),
            free_for_all(),
            h.creator.id,
        )
        .await
        .unwrap();
    let series = created.series;
    let before: Vec<Uuid> = created.occurrences.iter().map(|e| e.id).collect();

    let (member, member_session) = h.member("m", false).await;
    let (admin, admin_session) = h.member("a", true).await;
    let email = "ada@example.com";
    for session in [&member_session, &admin_session] {
        let reply = h.member_enroll(series.id, session).await;
        assert!(reply.body.contains("You're enrolled"), "{}", reply.body);
    }
    let reply = h.guest_enroll(series.id, email).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

    // The class goes admin-only from here on, as a "this and future"
    // edit leaves it. New sessions copy the existing ones.
    sqlx::query("UPDATE events SET visibility = 'AdminOnly' WHERE series_id = ?")
        .bind(series.id.to_string())
        .execute(&h.pool)
        .await
        .unwrap();

    let series = h
        .state
        .service_context
        .event_series_repo
        .find_by_id(series.id)
        .await
        .unwrap()
        .unwrap();
    let added = recurring
        .extend_horizon(&series, Utc::now() + DEFAULT_HORIZON + Duration::days(60))
        .await
        .unwrap();
    assert!(added > 0, "the roll-forward materializes new sessions");

    let new_sessions: Vec<Event> = h
        .events()
        .list_series_occurrences(series.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| !before.contains(&e.id))
        .collect();
    assert_eq!(new_sessions.len() as u64, added);
    for occurrence in &new_sessions {
        assert_eq!(occurrence.visibility, EventVisibility::AdminOnly);
        assert_eq!(
            h.member_seat(occurrence, &admin).await,
            Some(AttendanceStatus::Registered),
            "an enrolled admin is seated on the new session",
        );
        assert_eq!(
            h.member_seat(occurrence, &member).await,
            None,
            "an enrolled member is not seated on a new admin-only session",
        );
        assert_eq!(
            h.guest_seat(occurrence, email).await,
            None,
            "an enrolled guest is not seated on a new admin-only session",
        );
    }
}

// ---------------------------------------------------------------------
// Cancelling still removes every seat the enrollee holds
// ---------------------------------------------------------------------

#[tokio::test]
async fn refund_releases_seats_on_sessions_hidden_after_enrollment() {
    let h = harness().await;
    let (series, occ) = h
        .class(priced(12_000, 4_000), &[public(7), public(14)])
        .await;
    let (member, member_session) = h.member("m", false).await;

    let reply = h.member_enroll(series.id, &member_session).await;
    assert!(reply.hx_redirect.is_some(), "{}", reply.body);
    let payment = h.complete_pass(series.id, &Payer::Member(member.id)).await;
    for occurrence in &occ {
        assert_eq!(
            h.member_seat(occurrence, &member).await,
            Some(AttendanceStatus::Registered),
        );
    }

    h.set_visibility(&occ[1], "AdminOnly").await;
    assert_eq!(
        h.member_seat(&occ[1], &member).await,
        Some(AttendanceStatus::Registered),
        "hiding a session leaves the seats already held on it alone",
    );

    coterie::service::series_enrollment_service::cancel_enrollment_for_payment(
        &**h.enrollments(),
        &**h.events(),
        payment.id,
    )
    .await
    .unwrap();

    assert_eq!(
        h.enrollment_status(series.id, &Attendee::Member(member.id))
            .await,
        Some(AttendanceStatus::Cancelled),
    );
    for occurrence in &occ {
        assert_eq!(
            h.member_seat(occurrence, &member).await,
            Some(AttendanceStatus::Cancelled),
            "a refund releases every seat the enrollee holds, hidden or not",
        );
    }
}
