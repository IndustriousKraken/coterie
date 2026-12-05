use std::sync::Arc;

use askama::Template;
use axum::{extract::State, response::IntoResponse, Extension};
use serde::Serialize;

use super::{events::ClassOffers, partials, MemberInfo};
use crate::{
    api::middleware::auth::{CurrentUser, SessionInfo},
    auth::CsrfService,
    domain::Attendee,
    repository::{
        EventRepository, EventSeriesRepository, PaymentRepository, SeriesEnrollmentRepository,
    },
    service::membership_type_service::MembershipTypeService,
    service::settings_service::SettingsService,
    web::templates::{filters, BaseContext, HtmlTemplate},
};

#[derive(Template)]
#[template(path = "dashboard/member.html")]
pub struct MemberDashboardTemplate {
    pub base: BaseContext,
    pub member: MemberInfo,
    /// Whether the member-proposal-submissions capability is enabled.
    /// The dashboard is the entry point to submissions; when off, no
    /// link is shown (and the routes 404), so an org that hasn't opted
    /// in has no submission surface at all.
    pub submissions_enabled: bool,
}

/// Async-loaded banner on every portal page. Shows a warning when dues
/// are past due but the member is still within grace period (status is
/// still Active). Returns empty HTML when dues are current or the
/// member is already Expired (their dedicated /portal/restore page
/// already tells them).
pub async fn dues_warning(Extension(current_user): Extension<CurrentUser>) -> impl IntoResponse {
    use crate::domain::MemberStatus;

    let member = &current_user.member;

    // Nothing to warn about for Honorary members or bypass-dues accounts.
    if member.status != MemberStatus::Active || member.bypass_dues {
        return axum::response::Html(String::new());
    }

    let now = chrono::Utc::now();
    let Some(due) = member.dues_paid_until else {
        return axum::response::Html(String::new());
    };

    if due > now {
        // Dues are current.
        return axum::response::Html(String::new());
    }

    // Past due but still Active — within grace period. Nudge them.
    let days_overdue = (now - due).num_days();
    let overdue_text = match days_overdue {
        0 => "today".to_string(),
        1 => "1 day ago".to_string(),
        n => format!("{} days ago", n),
    };

    let html = format!(
        r#"<div id="dues-banner" class="bg-amber-50 border-l-4 border-amber-500 px-4 py-3">
            <div class="max-w-7xl mx-auto flex items-center justify-between">
                <p class="text-sm text-amber-900">
                    <strong>Dues overdue.</strong>
                    Your membership dues lapsed {}. Please pay soon to avoid losing access.
                </p>
                <a href="/portal/payments/new"
                   class="ml-4 flex-shrink-0 text-sm font-medium text-amber-900 underline hover:text-amber-700">
                    Pay now
                </a>
            </div>
        </div>"#,
        crate::web::escape_html(&overdue_text),
    );
    axum::response::Html(html)
}

pub async fn member_dashboard(
    State(membership_type_service): State<Arc<MembershipTypeService>>,
    State(settings_service): State<Arc<SettingsService>>,
    State(csrf_service): State<Arc<CsrfService>>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session): Extension<SessionInfo>,
) -> impl IntoResponse {
    let membership_type_name = membership_type_service
        .get(current_user.member.membership_type_id)
        .await
        .ok()
        .flatten()
        .map(|mt| mt.name)
        .unwrap_or_else(|| "(unknown)".to_string());

    let member_info = MemberInfo {
        id: current_user.member.id,
        username: current_user.member.username.clone(),
        full_name: current_user.member.full_name.clone(),
        email: current_user.member.email.clone(),
        status: current_user.member.status,
        membership_type: membership_type_name,
        joined_at: current_user.member.joined_at,
        dues_paid_until: current_user.member.dues_paid_until,
    };

    let submissions_enabled = settings_service
        .get_bool("submissions.enabled")
        .await
        .unwrap_or(false);

    let template = MemberDashboardTemplate {
        base: BaseContext::for_member(&csrf_service, &current_user, &session).await,
        member: member_info,
        submissions_enabled,
    };

    HtmlTemplate(template)
}

// API endpoint for upcoming events
#[derive(Serialize)]
struct EventSummary {
    title: String,
    date: String,
    time: String,
    location: Option<String>,
    image_url: Option<String>,
    /// The shared register/cancel/enroll control from the Events page, so
    /// a member registered elsewhere can cancel from here after a reload
    /// and a paid class offers its pass rather than a per-session RSVP.
    control: String,
}

pub async fn upcoming_events(
    State(event_repo): State<Arc<dyn EventRepository>>,
    State(series_repo): State<Arc<dyn EventSeriesRepository>>,
    State(enrollment_repo): State<Arc<dyn SeriesEnrollmentRepository>>,
    Extension(current_user): Extension<CurrentUser>,
) -> impl IntoResponse {
    // Authenticated members see both public and members-only events;
    // AdminOnly ones are dropped here for non-admins (the repo methods
    // don't filter — the admin surfaces share them). Over-fetch and
    // take(5) after the filter so a hidden event near the top doesn't
    // shrink a member's widget.
    let events: Vec<_> = event_repo
        .list_upcoming(25)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e.visible_to_member(&current_user.member))
        .take(5)
        .collect();

    // Transform to our summary format, checking attendance for each event
    let member_id = current_user.member.id;
    let mut event_summaries: Vec<EventSummary> = Vec::new();
    let mut class_offers = ClassOffers::new(series_repo, enrollment_repo);

    for event in events {
        let rsvp = event_repo
            .attendance_status(event.id, &Attendee::Member(member_id))
            .await
            .ok()
            .flatten();

        // Wall-clock + zone abbr, so a remote member reads the right
        // local time (server-rendered; no browser conversion).
        let time = format!(
            "{} {}",
            event.start_time.format("%l:%M %p"),
            event.zone_abbr()
        );

        let control = class_offers.control(&event, member_id, rsvp.as_ref()).await;

        event_summaries.push(EventSummary {
            title: event.title,
            date: event.start_time.format("%B %d, %Y").to_string(),
            time,
            location: event.location,
            image_url: event.image_url,
            control,
        });
    }

    // Return HTML fragment for HTMX
    let html = if event_summaries.is_empty() {
        r#"<p class="text-gray-500">No upcoming events</p>"#.to_string()
    } else {
        let mut html = String::from(r#"<div class="space-y-3">"#);
        for event in event_summaries {
            let image_html = event.image_url.as_ref().map(|url| {
                format!(r#"<img src="/{}" alt="" class="w-16 h-16 object-cover rounded flex-shrink-0">"#, crate::web::escape_html(url))
            }).unwrap_or_default();

            html.push_str(&format!(
                r#"
                <div class="border-l-4 border-blue-500 pl-3 flex gap-3">
                    {}
                    <div class="flex-1 min-w-0">
                        <h3 class="font-medium">{}</h3>
                        <p class="text-sm text-gray-600">{} at {}</p>
                        {}
                        <div class="mt-1">
                            {}
                        </div>
                    </div>
                </div>
                "#,
                image_html,
                crate::web::escape_html(&event.title),
                event.date,
                event.time,
                event
                    .location
                    .map(|l| format!(
                        r#"<p class="text-sm text-gray-600">📍 {}</p>"#,
                        crate::web::escape_html(&l)
                    ))
                    .unwrap_or_default(),
                event.control,
            ));
        }
        html.push_str("</div>");
        html
    };

    axum::response::Html(html)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
        routing::get,
        Router,
    };
    use chrono::Utc;
    use tower::ServiceExt;
    use uuid::Uuid;

    use crate::{
        domain::{CreateMemberRequest, Event, EventType, EventVisibility, Member},
        repository::{
            EventSeriesRepository, MemberRepository, SeriesEnrollmentRepository,
            SqliteEventRepository, SqliteMemberRepository,
        },
    };

    async fn migrated_pool() -> sqlx::SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    // Regression for #110: a member already registered for an event (e.g. from
    // the Events page) must be able to cancel it from the dashboard's Upcoming
    // Events widget after a reload. The attending state must render the shared
    // cancel control rooted in div.text-right — not a dead <span>Attending</span>.
    #[tokio::test]
    async fn dashboard_attending_fragment_has_cancel_control() {
        let pool = migrated_pool().await;

        let member_repo: Arc<dyn MemberRepository> =
            Arc::new(SqliteMemberRepository::new(pool.clone()));
        let member: Member = member_repo
            .create(CreateMemberRequest {
                email: "member@example.com".to_string(),
                username: "member".to_string(),
                full_name: "Member".to_string(),
                password: "p4ssword_long_enough".to_string(),
                membership_type_id: None,
                ..Default::default()
            })
            .await
            .unwrap();

        let event_repo: Arc<dyn EventRepository> =
            Arc::new(SqliteEventRepository::new(pool.clone()));
        let now = Utc::now();
        let event_id = Uuid::new_v4();
        event_repo
            .create(Event {
                id: event_id,
                title: "Upcoming Meetup".to_string(),
                description: "Body".to_string(),
                event_type: EventType::Social,
                event_type_id: None,
                visibility: EventVisibility::Public,
                start_time: now + chrono::Duration::days(7),
                end_time: None,
                timezone: "UTC".to_string(),
                location: None,
                max_attendees: None,
                rsvp_required: false,
                member_price_cents: 0,
                guest_price_cents: 0,
                guest_registration_enabled: false,
                image_url: None,
                created_by: member.id,
                created_at: now,
                updated_at: now,
                series_id: None,
                occurrence_index: None,
            })
            .await
            .unwrap();

        // Member registered elsewhere; now they load the dashboard.
        event_repo
            .register_attendance(event_id, &Attendee::Member(member.id))
            .await
            .unwrap();

        let body = upcoming_body(&pool, event_repo, member).await;

        assert!(
            body.contains("Cancel RSVP"),
            "attending fragment must offer a working Cancel RSVP control, got: {body}"
        );
        assert!(
            body.contains(r#"hx-target="closest div.text-right""#),
            "cancel control must target div.text-right so the toggle survives swaps, got: {body}"
        );
        assert!(
            !body.contains("Attending</span>"),
            "attending state must not be a dead <span>Attending</span>, got: {body}"
        );
    }

    /// What `upcoming_events` extracts.
    #[derive(Clone)]
    struct WidgetState {
        event_repo: Arc<dyn EventRepository>,
        series_repo: Arc<dyn EventSeriesRepository>,
        enrollment_repo: Arc<dyn SeriesEnrollmentRepository>,
    }

    impl axum::extract::FromRef<WidgetState> for Arc<dyn EventRepository> {
        fn from_ref(s: &WidgetState) -> Self {
            s.event_repo.clone()
        }
    }
    impl axum::extract::FromRef<WidgetState> for Arc<dyn EventSeriesRepository> {
        fn from_ref(s: &WidgetState) -> Self {
            s.series_repo.clone()
        }
    }
    impl axum::extract::FromRef<WidgetState> for Arc<dyn SeriesEnrollmentRepository> {
        fn from_ref(s: &WidgetState) -> Self {
            s.enrollment_repo.clone()
        }
    }

    /// Body of `GET /portal/api/events/upcoming` as `member`.
    async fn upcoming_body(
        pool: &sqlx::SqlitePool,
        event_repo: Arc<dyn EventRepository>,
        member: Member,
    ) -> String {
        let app = Router::new()
            .route("/portal/api/events/upcoming", get(upcoming_events))
            .layer(Extension(CurrentUser { member }))
            .with_state(WidgetState {
                event_repo,
                series_repo: Arc::new(crate::repository::SqliteEventSeriesRepository::new(
                    pool.clone(),
                )),
                enrollment_repo: Arc::new(
                    crate::repository::SqliteSeriesEnrollmentRepository::new(pool.clone()),
                ),
            });

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/portal/api/events/upcoming")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(body.to_vec()).unwrap()
    }

    // The dashboard widget is a member surface like any other: an
    // AdminOnly event's title must not reach a non-admin, and an admin
    // must still see it.
    #[tokio::test]
    async fn admin_only_event_absent_from_dashboard_upcoming() {
        let pool = migrated_pool().await;

        let member_repo: Arc<dyn MemberRepository> =
            Arc::new(SqliteMemberRepository::new(pool.clone()));
        let member: Member = member_repo
            .create(CreateMemberRequest {
                email: "member@example.com".to_string(),
                username: "member".to_string(),
                full_name: "Member".to_string(),
                password: "p4ssword_long_enough".to_string(),
                membership_type_id: None,
                ..Default::default()
            })
            .await
            .unwrap();

        let event_repo: Arc<dyn EventRepository> =
            Arc::new(SqliteEventRepository::new(pool.clone()));
        let now = Utc::now();
        for (title, visibility) in [
            ("Open Social", EventVisibility::Public),
            ("Board Revocation Hearing", EventVisibility::AdminOnly),
        ] {
            event_repo
                .create(Event {
                    id: Uuid::new_v4(),
                    title: title.to_string(),
                    description: "Body".to_string(),
                    event_type: EventType::Social,
                    event_type_id: None,
                    visibility,
                    start_time: now + chrono::Duration::days(7),
                    end_time: None,
                    timezone: "UTC".to_string(),
                    location: None,
                    max_attendees: None,
                    rsvp_required: false,
                    member_price_cents: 0,
                    guest_price_cents: 0,
                    guest_registration_enabled: false,
                    image_url: None,
                    created_by: member.id,
                    created_at: now,
                    updated_at: now,
                    series_id: None,
                    occurrence_index: None,
                })
                .await
                .unwrap();
        }

        let body = upcoming_body(&pool, event_repo.clone(), member.clone()).await;
        assert!(body.contains("Open Social"), "got: {body}");
        assert!(
            !body.contains("Board Revocation Hearing"),
            "admin-only event leaked to a non-admin member: {body}"
        );

        let admin = Member {
            is_admin: true,
            ..member
        };
        let body = upcoming_body(&pool, event_repo, admin).await;
        assert!(body.contains("Open Social"), "got: {body}");
        assert!(
            body.contains("Board Revocation Hearing"),
            "an admin must still see admin-only events: {body}"
        );
    }

    // A session of a paid class is bought with the class pass, so the
    // widget must offer the enroll control the Events page offers, never
    // a per-session RSVP.
    #[tokio::test]
    async fn paid_class_session_offers_the_pass_not_an_rsvp() {
        let pool = migrated_pool().await;

        let member_repo: Arc<dyn MemberRepository> =
            Arc::new(SqliteMemberRepository::new(pool.clone()));
        let member: Member = member_repo
            .create(CreateMemberRequest {
                email: "member@example.com".to_string(),
                username: "member".to_string(),
                full_name: "Member".to_string(),
                password: "p4ssword_long_enough".to_string(),
                membership_type_id: None,
                ..Default::default()
            })
            .await
            .unwrap();

        let now = Utc::now();
        let series_repo = crate::repository::SqliteEventSeriesRepository::new(pool.clone());
        let series = series_repo
            .create(crate::domain::EventSeries {
                id: Uuid::new_v4(),
                rule_kind: "weekly_by_day".to_string(),
                rule_json: r#"{"kind":"weekly_by_day","interval":1,"weekdays":["tue"]}"#
                    .to_string(),
                until_date: Some(now + chrono::Duration::days(30)),
                materialized_through: now + chrono::Duration::days(30),
                member_price_cents: 4000,
                guest_price_cents: 0,
                guest_registration_enabled: false,
                max_enrollments: None,
                created_by: member.id,
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        let event_repo: Arc<dyn EventRepository> =
            Arc::new(SqliteEventRepository::new(pool.clone()));
        let event_id = Uuid::new_v4();
        event_repo
            .create(Event {
                id: event_id,
                title: "Intro to Lockpicking".to_string(),
                description: "Body".to_string(),
                event_type: EventType::Workshop,
                event_type_id: None,
                visibility: EventVisibility::MembersOnly,
                start_time: now + chrono::Duration::days(7),
                end_time: None,
                timezone: "UTC".to_string(),
                location: None,
                max_attendees: None,
                rsvp_required: false,
                member_price_cents: 0,
                guest_price_cents: 0,
                guest_registration_enabled: false,
                image_url: None,
                created_by: member.id,
                created_at: now,
                updated_at: now,
                series_id: Some(series.id),
                occurrence_index: Some(1),
            })
            .await
            .unwrap();

        let body = upcoming_body(&pool, event_repo, member).await;
        assert!(
            body.contains(&format!("/portal/api/series/{}/enroll", series.id)),
            "a paid class session must offer the class pass, got: {body}"
        );
        assert!(
            !body.contains(&format!("/portal/api/events/{event_id}/rsvp")),
            "a paid class session must not offer a per-session RSVP, got: {body}"
        );
    }
}

// API endpoint for recent payments
#[derive(Serialize)]
struct PaymentSummary {
    id: String,
    amount: String,
    status: String,
    date: String,
    description: String,
}

pub async fn recent_payments(
    State(payment_repo): State<Arc<dyn PaymentRepository>>,
    Extension(current_user): Extension<CurrentUser>,
) -> impl IntoResponse {
    // The member's five most recent *settled* payments. The filter is
    // inside the shared read, so it runs before this truncate: five
    // abandoned checkouts must not push settled payments out of the
    // widget, and this fragment must agree with the Payments page it
    // links to (issue #120).
    let mut payments =
        partials::member_visible_payments(payment_repo.as_ref(), current_user.member.id).await;
    payments.truncate(5);

    // Transform to our summary format
    let recent_payments: Vec<PaymentSummary> = payments
        .into_iter()
        .map(|p| PaymentSummary {
            id: p.id.to_string(),
            amount: format!("${:.2}", p.amount_cents as f64 / 100.0),
            status: format!("{:?}", p.status),
            // paid_at is when the money moved (correct for imported/backdated
            // rows); created_at is just row insertion. Same convention as the
            // payments-page list and receipts.
            date: p
                .paid_at
                .unwrap_or(p.created_at)
                .format("%B %d, %Y")
                .to_string(),
            description: if p.description.is_empty() {
                "Membership dues".to_string()
            } else {
                crate::web::escape_html(&p.description)
            },
        })
        .collect();

    // Return HTML fragment for HTMX
    let html = if recent_payments.is_empty() {
        r#"<p class="text-gray-500">No payment history</p>"#.to_string()
    } else {
        let mut html = String::from(r#"<div class="space-y-2">"#);
        for payment in recent_payments {
            let status_class = match payment.status.as_str() {
                "Completed" => "text-green-600",
                "Pending" => "text-yellow-600",
                "Failed" => "text-red-600",
                _ => "text-gray-600",
            };

            html.push_str(&format!(
                r#"
                <div class="flex justify-between items-center py-2 border-b">
                    <div>
                        <p class="text-sm font-medium">{}</p>
                        <p class="text-xs text-gray-500">{}</p>
                    </div>
                    <div class="text-right">
                        <p class="text-sm font-medium">{}</p>
                        <p class="text-xs {}">{}</p>
                    </div>
                </div>
                "#,
                payment.description, payment.date, payment.amount, status_class, payment.status
            ));
        }
        html.push_str("</div>");
        html
    };

    axum::response::Html(html)
}

// Both member-facing payment lists — this fragment and the Payments
// page — must show the same thing: settled payments only. Issue #120
// filtered the page and left this fragment showing the abandoned
// checkouts the page hid.
#[cfg(test)]
mod payment_visibility_tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
        routing::get,
        Router,
    };
    use chrono::{Duration, Utc};
    use tower::ServiceExt;
    use uuid::Uuid;

    use crate::{
        domain::{
            CreateMemberRequest, Member, Payer, Payment, PaymentKind, PaymentMethod, PaymentStatus,
        },
        repository::{MemberRepository, SqliteMemberRepository, SqlitePaymentRepository},
    };

    /// A member plus a payment repo on a fresh migrated in-memory DB.
    async fn fixture() -> (Arc<dyn PaymentRepository>, Member) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();

        let member_repo: Arc<dyn MemberRepository> =
            Arc::new(SqliteMemberRepository::new(pool.clone()));
        let member = member_repo
            .create(CreateMemberRequest {
                email: "member@example.com".to_string(),
                username: "member".to_string(),
                full_name: "Member".to_string(),
                password: "p4ssword_long_enough".to_string(),
                membership_type_id: None,
                ..Default::default()
            })
            .await
            .unwrap();

        let payment_repo: Arc<dyn PaymentRepository> = Arc::new(SqlitePaymentRepository::new(pool));
        (payment_repo, member)
    }

    /// Seed one payment. `settled_days_ago` is `None` for unsettled rows
    /// (no `paid_at` — the money never moved), which makes them sort
    /// newest, since `find_by_member` orders by
    /// `COALESCE(paid_at, created_at) DESC` and `created_at` is stamped
    /// at insert.
    async fn seed(
        repo: &Arc<dyn PaymentRepository>,
        member_id: Uuid,
        description: &str,
        status: PaymentStatus,
        settled_days_ago: Option<i64>,
    ) {
        let now = Utc::now();
        repo.create(Payment {
            id: Uuid::new_v4(),
            payer: Payer::Member(member_id),
            amount_cents: 5000,
            currency: "USD".to_string(),
            status,
            payment_method: PaymentMethod::Stripe,
            kind: PaymentKind::Membership,
            external_id: None,
            description: description.to_string(),
            paid_at: settled_days_ago.map(|d| now - Duration::days(d)),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    }

    fn app(payment_repo: Arc<dyn PaymentRepository>, member: Member) -> Router {
        Router::new()
            .route("/portal/api/payments/recent", get(recent_payments))
            .route(
                "/portal/api/payments/list",
                get(crate::web::portal::payments::views::payments_list_api),
            )
            .route(
                "/portal/admin/members/:id/payments",
                get(crate::web::portal::admin::members::dues::admin_member_payments),
            )
            .layer(Extension(CurrentUser { member }))
            .with_state(payment_repo)
    }

    async fn body_of(app: Router, uri: &str) -> String {
        let resp = app
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// The subset of `names` present in `body`, in the order they appear.
    fn shown_in_order(body: &str, names: &[&str]) -> Vec<String> {
        let mut found: Vec<(usize, String)> = names
            .iter()
            .filter_map(|n| body.find(n).map(|at| (at, n.to_string())))
            .collect();
        found.sort_by_key(|(at, _)| *at);
        found.into_iter().map(|(_, n)| n).collect()
    }

    // 3.1 — the reported bug: an abandoned checkout showed on the
    // dashboard and vanished on the page the dashboard links to.
    #[tokio::test]
    async fn failed_payment_is_hidden_on_every_member_surface() {
        let (repo, member) = fixture().await;
        seed(
            &repo,
            member.id,
            "Abandoned checkout",
            PaymentStatus::Failed,
            None,
        )
        .await;
        seed(
            &repo,
            member.id,
            "Dues 2026",
            PaymentStatus::Completed,
            Some(1),
        )
        .await;

        for uri in ["/portal/api/payments/recent", "/portal/api/payments/list"] {
            let body = body_of(app(repo.clone(), member.clone()), uri).await;
            assert!(
                body.contains("Dues 2026"),
                "{uri} lost a settled payment: {body}"
            );
            assert!(
                !body.contains("Abandoned checkout"),
                "{uri} still shows an abandoned checkout: {body}"
            );
        }
    }

    // 3.2 — the two surfaces agree: the dashboard shows a prefix of the
    // payments page, never a different set.
    #[tokio::test]
    async fn dashboard_shows_a_prefix_of_the_payments_list() {
        let (repo, member) = fixture().await;
        let settled = [
            "Settled one",
            "Settled two",
            "Settled three",
            "Settled four",
            "Settled five",
            "Settled six",
        ];
        for (i, name) in settled.iter().enumerate() {
            let status = if i % 2 == 0 {
                PaymentStatus::Completed
            } else {
                PaymentStatus::Refunded
            };
            seed(&repo, member.id, name, status, Some(i as i64 + 1)).await;
        }
        seed(
            &repo,
            member.id,
            "Unsettled pending",
            PaymentStatus::Pending,
            None,
        )
        .await;
        seed(
            &repo,
            member.id,
            "Unsettled failed",
            PaymentStatus::Failed,
            None,
        )
        .await;

        let all: Vec<&str> = settled
            .iter()
            .copied()
            .chain(["Unsettled pending", "Unsettled failed"])
            .collect();

        let dashboard = shown_in_order(
            &body_of(
                app(repo.clone(), member.clone()),
                "/portal/api/payments/recent",
            )
            .await,
            &all,
        );
        let list = shown_in_order(
            &body_of(
                app(repo.clone(), member.clone()),
                "/portal/api/payments/list",
            )
            .await,
            &all,
        );

        assert_eq!(list, settled, "payments page: {list:?}");
        assert_eq!(dashboard.len(), 5, "dashboard shows five: {dashboard:?}");
        assert_eq!(
            dashboard,
            list[..dashboard.len()],
            "dashboard must be a prefix of the payments page"
        );
    }

    // 3.3 — the ordering guard for the filter-before-truncate rule.
    // Fails if the filter ever moves after `truncate(5)`.
    #[tokio::test]
    async fn settled_payments_survive_five_newer_abandoned_checkouts() {
        let (repo, member) = fixture().await;
        for i in 0..5 {
            seed(
                &repo,
                member.id,
                &format!("Abandoned {i}"),
                PaymentStatus::Failed,
                None,
            )
            .await;
        }
        seed(
            &repo,
            member.id,
            "Older dues",
            PaymentStatus::Completed,
            Some(30),
        )
        .await;
        seed(
            &repo,
            member.id,
            "Older refund",
            PaymentStatus::Refunded,
            Some(60),
        )
        .await;

        let body = body_of(app(repo, member), "/portal/api/payments/recent").await;
        assert!(
            body.contains("Older dues") && body.contains("Older refund"),
            "settled payments were truncated away by newer unsettled rows: {body}"
        );
        assert!(!body.contains("Abandoned "), "unsettled row leaked: {body}");
    }

    // 3.4 — admins keep seeing everything; that is how an abandoned
    // checkout gets diagnosed.
    #[tokio::test]
    async fn admin_still_sees_every_status() {
        let (repo, member) = fixture().await;
        for (name, status) in [
            ("Row completed", PaymentStatus::Completed),
            ("Row refunded", PaymentStatus::Refunded),
            ("Row pending", PaymentStatus::Pending),
            ("Row failed", PaymentStatus::Failed),
        ] {
            seed(&repo, member.id, name, status, Some(1)).await;
        }

        let admin = Member {
            is_admin: true,
            ..member.clone()
        };
        let body = body_of(
            app(repo, admin),
            &format!("/portal/admin/members/{}/payments", member.id),
        )
        .await;

        for name in ["Row completed", "Row refunded", "Row pending", "Row failed"] {
            assert!(body.contains(name), "admin view lost {name}: {body}");
        }
    }
}
