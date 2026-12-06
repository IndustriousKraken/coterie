//! The guest registration confirmation page, `GET` and `POST
//! /register/confirm`.
//!
//! The link mailed by `POST /public/events/:id/register` and `POST
//! /public/series/:id/enroll` opens the `GET`: it shows what is being
//! registered for and a Confirm button, and changes nothing — mail
//! scanners and link previews fetch URLs. The button `POST`s, and that
//! is what claims the seat: a free registration is confirmed on the
//! spot, a paid one is sent to Stripe Checkout.
//!
//! Both are anonymous. The emailed token is the authorization, which is
//! why the `POST` is in `CSRF_EXEMPT_PATHS`. Every response is
//! `no-store`: the page carries the token.

use std::sync::Arc;

use askama::Template;
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    Form,
};
use axum_extra::extract::CookieJar;
use serde::Deserialize;

use crate::{
    api::{
        middleware::auth::{no_store, optional_member},
        state::MoneyLimiter,
    },
    auth::{AuthService, CsrfService},
    config::Settings,
    domain::PendingRegistration,
    error::AppError,
    repository::MemberRepository,
    service::{
        event_registration_service::RegistrationOutcome,
        guest_registration_service::{
            GuestRegistrationService, RegistrationSubject, CONFIRMATION_TTL_MINUTES,
        },
    },
    web::templates::{BaseContext, HtmlTemplate},
};

#[derive(Debug, Deserialize)]
pub struct ConfirmToken {
    pub token: String,
}

/// What is being confirmed, as the page shows it.
pub struct ConfirmSubject {
    pub title: String,
    pub when: String,
    pub location: Option<String>,
    /// `"Free"` rather than `"$0.00"`, as on the registration pages.
    pub price_display: String,
    pub is_class: bool,
    pub guest_name: String,
    pub guest_email: String,
    pub register_path: String,
}

impl ConfirmSubject {
    fn new(pending: &PendingRegistration, subject: &RegistrationSubject) -> Self {
        let price_cents = subject.guest_price_cents();
        Self {
            title: subject.title().to_string(),
            when: subject.when(),
            location: subject.location().map(str::to_string),
            price_display: if price_cents > 0 {
                format!("${:.2}", price_cents as f64 / 100.0)
            } else {
                "Free".to_string()
            },
            is_class: matches!(subject, RegistrationSubject::Class { .. }),
            guest_name: pending.guest_name.clone(),
            guest_email: pending.guest_email.clone(),
            register_path: subject.register_path(),
        }
    }
}

#[derive(Template)]
#[template(path = "events/register_confirm.html")]
pub struct RegisterConfirmTemplate {
    pub base: BaseContext,
    /// `None` renders the "this link can't be used" page.
    pub subject: Option<ConfirmSubject>,
    pub token: String,
    pub registered: bool,
    /// Why the registration did not go through, when it did not.
    pub refusal: Option<String>,
    pub ttl_minutes: i64,
}

/// The layout context: a signed-in member keeps their navigation, and
/// anyone else gets the anonymous page.
async fn base_context(
    auth_service: &AuthService,
    member_repo: &dyn MemberRepository,
    csrf_service: &CsrfService,
    jar: &CookieJar,
) -> BaseContext {
    match optional_member(auth_service, member_repo, jar).await {
        Some((user, session)) => BaseContext::for_member(csrf_service, &user, &session).await,
        None => BaseContext::for_anon(),
    }
}

fn page(status: StatusCode, template: RegisterConfirmTemplate) -> Response {
    no_store((status, HtmlTemplate(template)).into_response())
}

fn unusable_link(base: BaseContext) -> Response {
    page(
        StatusCode::BAD_REQUEST,
        RegisterConfirmTemplate {
            base,
            subject: None,
            token: String::new(),
            registered: false,
            refusal: None,
            ttl_minutes: CONFIRMATION_TTL_MINUTES,
        },
    )
}

pub async fn register_confirm_page(
    State(guest_registration): State<Arc<GuestRegistrationService>>,
    State(auth_service): State<Arc<AuthService>>,
    State(member_repo): State<Arc<dyn MemberRepository>>,
    State(csrf_service): State<Arc<CsrfService>>,
    jar: CookieJar,
    Query(query): Query<ConfirmToken>,
) -> Response {
    let base = base_context(&auth_service, &*member_repo, &csrf_service, &jar).await;
    let found = guest_registration
        .find(&query.token)
        .await
        .unwrap_or_else(|e| {
            tracing::error!("Registration confirmation lookup failed: {}", e);
            None
        });
    let Some((pending, subject)) = found else {
        return unusable_link(base);
    };
    page(
        StatusCode::OK,
        RegisterConfirmTemplate {
            base,
            subject: Some(ConfirmSubject::new(&pending, &subject)),
            token: query.token,
            registered: false,
            refusal: None,
            ttl_minutes: CONFIRMATION_TTL_MINUTES,
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub async fn register_confirm_handler(
    State(guest_registration): State<Arc<GuestRegistrationService>>,
    State(auth_service): State<Arc<AuthService>>,
    State(member_repo): State<Arc<dyn MemberRepository>>,
    State(csrf_service): State<Arc<CsrfService>>,
    State(settings): State<Arc<Settings>>,
    State(money_limiter): State<MoneyLimiter>,
    headers: HeaderMap,
    jar: CookieJar,
    Form(form): Form<ConfirmToken>,
) -> Response {
    // This is where a seat is claimed and a Checkout session opened, so
    // it sits behind the money limiter like every other such endpoint.
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());
    if !money_limiter
        .0
        .check_and_record(ip, "public.registration_confirm")
    {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests. Please try again later.",
        )
            .into_response();
    }

    let base = base_context(&auth_service, &*member_repo, &csrf_service, &jar).await;

    // Looked up before the token is used, so that a refusal can still
    // be shown beside what was being registered for.
    let found = guest_registration
        .find(&form.token)
        .await
        .unwrap_or_else(|e| {
            tracing::error!("Registration confirmation lookup failed: {}", e);
            None
        });
    let Some((pending, subject)) = found else {
        return unusable_link(base);
    };
    let shown = ConfirmSubject::new(&pending, &subject);

    let (status, registered, refusal) = match guest_registration.confirm(&form.token).await {
        Ok(Some(RegistrationOutcome::Checkout { url })) => {
            return no_store(Redirect::to(&url).into_response());
        }
        Ok(Some(RegistrationOutcome::Registered)) => (StatusCode::OK, true, None),
        // Used by another request between the lookup and here.
        Ok(None) => return unusable_link(base),
        Err(AppError::BadRequest(reason)) => (StatusCode::BAD_REQUEST, false, Some(reason)),
        Err(e) => {
            tracing::error!(
                "Guest registration confirmation {} failed: {}",
                pending.id,
                e
            );
            (
                StatusCode::SERVICE_UNAVAILABLE,
                false,
                Some(
                    "We couldn't complete your registration just now. Please try this link \
                     again in a few minutes."
                        .to_string(),
                ),
            )
        }
    };
    page(
        status,
        RegisterConfirmTemplate {
            base,
            subject: Some(shown),
            token: String::new(),
            registered,
            refusal,
            ttl_minutes: CONFIRMATION_TTL_MINUTES,
        },
    )
}
