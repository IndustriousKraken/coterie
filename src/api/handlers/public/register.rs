//! Public event registration (guests) and class enrollment — the two
//! unauthenticated registration endpoints. Both keep the same fixed
//! protection order documented on [`register_for_event`].
//!
//! Neither claims a seat or reaches Stripe. They take a request, mail
//! the address a confirmation link, and answer the same for every
//! address; the seat is claimed from the page that link opens (see
//! `service::guest_registration_service` and
//! `web::templates::register_confirm`).

use std::sync::Arc;

use axum::{
    extract::State,
    http::{header, HeaderMap},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    api::{middleware::bot_challenge::BotChallengeVerifier, state::MoneyLimiter},
    config::Settings,
    error::{AppError, Result},
    repository::{EventRepository, EventSeriesRepository},
    service::{
        guest_registration_service::{GuestRegistrationService, RegistrationSubject},
        series_enrollment_service::load_enrollable,
    },
};

#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct PublicEventRegisterRequest {
    /// The guest's name, as they typed it. Bounded and validated at the
    /// service boundary; never matched against the member directory.
    pub name: String,
    pub email: String,
    /// Bot-challenge token from the registration form's CAPTCHA widget.
    /// Required when the org has configured a provider; ignored when
    /// `bot_challenge.provider = "disabled"`. Same contract as
    /// `/public/signup` and `/public/donate`.
    #[serde(default)]
    pub captcha_token: Option<String>,
}

/// The one answer to a well-formed registration request. It is the same
/// whether the address is new, already registered, or has already paid,
/// and whether or not a message was actually sent.
#[derive(Debug, Serialize, ToSchema)]
pub struct PublicEventRegisterResponse {
    /// Always `"check_email"`: a confirmation link has been requested
    /// for the address. Nothing is registered and no seat is held until
    /// the guest opens that link and confirms. There is no
    /// `checkout_url` — a paid registration reaches Stripe Checkout from
    /// the confirmation page, not from here.
    pub status: &'static str,
    pub message: String,
}

/// `POST /public/events/:id/register` — an anonymous visitor asks to
/// register for a publicly-registerable event.
///
/// This is an unauthenticated, publicly-reachable endpoint that causes
/// email to be sent — the same shape as `/public/signup` and
/// `/public/donate`, which are exactly the endpoints scripted abuse hit.
/// The protections are therefore in a fixed order and are not optional:
///
///   1. CORS allowlist (the router's global layer),
///   2. the per-IP `money_limiter` — BEFORE the provider, so a bursting
///      IP can't burn the org's Turnstile quota,
///   3. bot-challenge verification, fail-closed,
///   4. the registerability check (404, never 403 — a 403 on a
///      members-only id would confirm the event exists),
///   5. then, and only then, a pending registration and a confirmation
///      email, capped per address.
///
/// Nothing before step 5 writes state, and step 5 claims no seat and
/// creates no payment row: that happens when the emailed link is
/// confirmed.
///
/// Accepts JSON (the marketing site's `fetch`) or form-urlencoded (the
/// Coterie-hosted page's plain `<form>`, which works with no JavaScript);
/// a form post gets a redirect, a JSON post gets JSON.
#[utoipa::path(
    post,
    path = "/public/events/{id}/register",
    tag = "public",
    request_body = PublicEventRegisterRequest,
    responses(
        (status = 200, description = "Request accepted: a confirmation link is emailed to the \
            address (at most 5 per address per hour). The answer is identical whether the \
            address is new, already registered or already paid, so it reveals nothing about \
            who is attending. No seat is held and no `checkout_url` is returned; the guest \
            opens the link, presses Confirm, and is then registered (free event) or sent to \
            Stripe Checkout (paid event). Links expire after 60 minutes. A form-encoded \
            post gets a redirect back to the hosted registration page instead of \
            JSON", body = PublicEventRegisterResponse),
        (status = 400, description = "Invalid name or email, or the event is a session of a \
            class sold by pass"),
        (status = 403, description = "Bot-challenge verification failed (fail-closed)"),
        (status = 415, description = "Body is neither `application/json` nor form-encoded"),
        (status = 404, description = "No publicly registerable event with this id — the same \
            response a members-only event and a nonexistent id both get"),
        (status = 429, description = "Rate limited (per-IP money limiter)"),
        (status = 503, description = "The event has a guest price and payment processing is \
            not configured"),
    ),
)]
pub async fn register_for_event(
    State(settings): State<Arc<Settings>>,
    State(money_limiter): State<MoneyLimiter>,
    State(bot_challenge_verifier): State<Arc<dyn BotChallengeVerifier>>,
    State(event_repo): State<Arc<dyn EventRepository>>,
    State(guest_registration): State<Arc<GuestRegistrationService>>,
    axum::extract::Path(event_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response> {
    let wants_html = is_form_encoded(&headers);
    let request: PublicEventRegisterRequest = parse_body(&headers, &body)?;

    // Rate limit FIRST, before the bot-challenge provider is consulted:
    // a bursting IP must not be able to spend the org's provider quota.
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());
    if !money_limiter
        .0
        .check_and_record(ip, "public.event_register")
    {
        return Err(AppError::TooManyRequests);
    }

    // Fail closed: when the org has configured a provider, every request
    // must carry a token the provider verifies. A free registration gets
    // no relaxation.
    if bot_challenge_verifier
        .verify(
            "public/events/register",
            request.captcha_token.as_deref(),
            Some(ip),
        )
        .await
        .is_err()
    {
        return Err(AppError::Forbidden);
    }

    // 404, not 403: a members-only event id and a nonexistent one must be
    // indistinguishable, or the response leaks which private events exist.
    let event = event_repo
        .find_by_id(event_id)
        .await?
        .filter(|e| e.publicly_registerable())
        .ok_or_else(|| AppError::NotFound("Event not found".to_string()))?;

    let subject = RegistrationSubject::Event(event);
    guest_registration
        .request(&subject, &request.name, &request.email)
        .await?;

    Ok(check_email(
        wants_html,
        &settings,
        &subject,
        "Check your email for a link to confirm your registration. Your seat is not held \
         until you confirm.",
    ))
}

/// `POST /public/series/:id/enroll` — an anonymous visitor asks for a
/// pass to a publicly-enrollable class.
///
/// The class-scope sibling of [`register_for_event`], with the identical
/// protection order and for the identical reasons:
///
///   1. CORS allowlist (the router's global layer),
///   2. the per-IP `money_limiter` — BEFORE the provider, so a bursting
///      IP can't burn the org's Turnstile quota,
///   3. bot-challenge verification, fail-closed,
///   4. the enrollability check (404, never 403),
///   5. then, and only then, a pending enrollment and a confirmation
///      email, capped per address.
///
/// Nothing before step 5 writes state, and step 5 claims no place and
/// creates no payment row.
#[utoipa::path(
    post,
    path = "/public/series/{id}/enroll",
    tag = "public",
    request_body = PublicEventRegisterRequest,
    responses(
        (status = 200, description = "Request accepted: a confirmation link is emailed to the \
            address (at most 5 per address per hour). The answer is identical whether the \
            address is new, already enrolled or already paid. No place is held and no \
            `checkout_url` is returned; the guest opens the link, presses Confirm, and is \
            then enrolled (free class) or sent to Stripe Checkout (paid class). Links expire \
            after 60 minutes. A form-encoded post gets a redirect back to the hosted class \
            page instead of JSON", body = PublicEventRegisterResponse),
        (status = 400, description = "Invalid name or email, or every public session of the \
            class has already started"),
        (status = 403, description = "Bot-challenge verification failed (fail-closed)"),
        (status = 415, description = "Body is neither `application/json` nor form-encoded"),
        (status = 404, description = "No publicly enrollable class with this id"),
        (status = 429, description = "Rate limited (per-IP money limiter)"),
        (status = 503, description = "The class has a guest price and payment processing is \
            not configured"),
    ),
)]
#[allow(clippy::too_many_arguments)]
pub async fn enroll_in_class(
    State(settings): State<Arc<Settings>>,
    State(money_limiter): State<MoneyLimiter>,
    State(bot_challenge_verifier): State<Arc<dyn BotChallengeVerifier>>,
    State(event_repo): State<Arc<dyn EventRepository>>,
    State(series_repo): State<Arc<dyn EventSeriesRepository>>,
    State(guest_registration): State<Arc<GuestRegistrationService>>,
    axum::extract::Path(series_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response> {
    let wants_html = is_form_encoded(&headers);
    let request: PublicEventRegisterRequest = parse_body(&headers, &body)?;

    // Rate limit FIRST, before the bot-challenge provider is consulted.
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());
    if !money_limiter.0.check_and_record(ip, "public.class_enroll") {
        return Err(AppError::TooManyRequests);
    }

    // Fail closed: when the org has configured a provider, every request
    // must carry a token the provider verifies.
    if bot_challenge_verifier
        .verify(
            "public/series/enroll",
            request.captcha_token.as_deref(),
            Some(ip),
        )
        .await
        .is_err()
    {
        return Err(AppError::Forbidden);
    }

    // 404, not 403: a members-only class id and a nonexistent one must be
    // indistinguishable. One home for the rule, shared with the page —
    // and `occurrences` is the class's public sessions only.
    let (series, occurrences) = load_enrollable(&*event_repo, &*series_repo, series_id)
        .await
        .ok_or_else(|| AppError::NotFound("Class not found".to_string()))?;

    let subject = RegistrationSubject::Class {
        series,
        occurrences,
    };
    guest_registration
        .request(&subject, &request.name, &request.email)
        .await?;

    Ok(check_email(
        wants_html,
        &settings,
        &subject,
        "Check your email for a link to confirm your enrollment. Your place is not held \
         until you confirm.",
    ))
}

/// The uniform answer. A browser that posted a form is sent back to the
/// page it came from, which shows the same message; a JSON caller gets
/// it as JSON.
fn check_email(
    wants_html: bool,
    settings: &Settings,
    subject: &RegistrationSubject,
    message: &str,
) -> Response {
    if wants_html {
        let location = format!(
            "{}{}?check_email=1",
            settings.server.base_url.trim_end_matches('/'),
            subject.register_path(),
        );
        return axum::response::Redirect::to(&location).into_response();
    }
    Json(PublicEventRegisterResponse {
        status: "check_email",
        message: message.to_string(),
    })
    .into_response()
}

/// The request's media type, without parameters (`; charset=...`).
fn media_type(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.split(';').next().unwrap_or_default().trim())
}

fn is_form_encoded(headers: &HeaderMap) -> bool {
    media_type(headers)
        .is_some_and(|mt| mt.eq_ignore_ascii_case("application/x-www-form-urlencoded"))
}

/// Parse the registration body as JSON or as a URL-encoded form. Two
/// callers, one contract: the marketing site posts JSON cross-origin,
/// and Coterie's own hosted page posts a plain `<form>` so it works
/// without JavaScript.
///
/// JSON must be declared as `application/json`. That content type is what
/// forces a browser to preflight a cross-origin `fetch`, which is where
/// the CORS allowlist applies; JSON accepted under any other label
/// (`text/plain`, or none) could be posted from any website unasked.
fn parse_body<T: serde::de::DeserializeOwned>(headers: &HeaderMap, body: &[u8]) -> Result<T> {
    if is_form_encoded(headers) {
        serde_urlencoded::from_bytes(body)
            .map_err(|e| AppError::BadRequest(format!("Invalid form body: {}", e)))
    } else if media_type(headers).is_some_and(|mt| mt.eq_ignore_ascii_case("application/json")) {
        serde_json::from_slice(body)
            .map_err(|e| AppError::BadRequest(format!("Invalid JSON body: {}", e)))
    } else {
        Err(AppError::UnsupportedMediaType)
    }
}
