//! OpenAPI specification for the public API surface.
//!
//! Only endpoints intended for the public website integration are
//! documented here (signup, public event/announcement reads, donations,
//! RSS/iCal feeds, plus root/health metadata). Authenticated portal
//! routes are deliberately excluded.

use std::sync::Arc;

use axum::{
    extract::Path,
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::get,
    Json, Router,
};
use utoipa::OpenApi;
use utoipa_swagger_ui::Config;

use crate::api::handlers;
use crate::domain;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Coterie Public API",
        description = "Public API surface consumed by the marketing site (signup, event \
            and announcement reads, donations, calendar/RSS feeds). Authenticated portal \
            and admin endpoints are intentionally not documented here.\n\n\
            Signup does not disclose whether an email address is already registered: \
            `POST /public/signup` answers `201` with the same body for a new address and \
            for one that has an account, and tells the address which by email. Show the \
            visitor a \"check your email\" message; do not treat `201` as proof that an \
            account was created.\n\n\
            Guest registration is confirmed by email: `POST /public/events/{id}/register` \
            and `POST /public/series/{id}/enroll` hold no seat and return no \
            `checkout_url`. They always answer `status: \"check_email\"`; the guest \
            finishes (and, for a paid event or class, reaches Stripe Checkout) from the \
            link emailed to them. Show the returned `message`, not \"you're registered\".",
        version = env!("CARGO_PKG_VERSION"),
    ),
    paths(
        handlers::root::root,
        handlers::root::health_check,
        handlers::root::api_info,
        handlers::public::signup,
        handlers::public::list_events,
        handlers::public::private_event_count,
        handlers::public::list_announcements,
        handlers::public::list_membership_types,
        handlers::public::rss_feed,
        handlers::public::calendar_feed,
        handlers::public::donate,
        handlers::public::register_for_event,
        handlers::public::enroll_in_class,
        handlers::announcements::private_count,
    ),
    components(schemas(
        // Root metadata
        handlers::root::ApiInfo,
        handlers::root::HealthStatus,
        // Public DTOs
        handlers::public::SignupRequest,
        handlers::public::SignupResponse,
        handlers::public::PrivateEventCount,
        handlers::public::PublicEvent,
        handlers::public::PublicAnnouncement,
        handlers::public::PublicMembershipType,
        handlers::public::PublicDonateRequest,
        handlers::public::PublicDonateResponse,
        handlers::public::PublicEventRegisterRequest,
        handlers::public::PublicEventRegisterResponse,
        handlers::announcements::PrivateAnnouncementCount,
        // Domain types referenced from responses
        domain::Event,
        domain::EventType,
        domain::EventVisibility,
        domain::Announcement,
        domain::AnnouncementType,
        domain::MemberStatus,
    )),
    tags(
        (name = "public", description = "Public API for website integration"),
        (name = "meta", description = "Service metadata and health checks"),
    ),
)]
pub struct ApiDoc;

const UI_PATH: &str = "/api/docs";
const SPEC_PATH: &str = "/api/docs/openapi.json";

/// Swagger UI at `/api/docs` and the raw spec at `/api/docs/openapi.json`.
///
/// Public and unauthenticated on purpose: the spec describes only endpoints
/// that are themselves unauthenticated, and every route here is a GET of
/// content fixed at build time.
pub fn routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let spec = Arc::new(ApiDoc::openapi());
    let config = Arc::new(Config::from(SPEC_PATH));
    let ui = get(move |tail: Option<Path<String>>| {
        let config = config.clone();
        async move { swagger_file(tail.as_ref().map_or("", |Path(tail)| tail), config) }
    });

    Router::new()
        .route(
            SPEC_PATH,
            get(move || {
                let spec = spec.clone();
                async move { Json(spec.as_ref()).into_response() }
            }),
        )
        .route(
            UI_PATH,
            get(|| async { Redirect::to(&format!("{UI_PATH}/")) }),
        )
        .route(&format!("{UI_PATH}/"), ui.clone())
        .route(&format!("{UI_PATH}/*tail"), ui)
}

fn swagger_file(tail: &str, config: Arc<Config<'static>>) -> Response {
    match utoipa_swagger_ui::serve(tail, config) {
        Ok(Some(file)) => {
            let mut response = (
                [(header::CONTENT_TYPE, file.content_type)],
                file.bytes.into_owned(),
            )
                .into_response();
            if file.gzpipped {
                response
                    .headers_mut()
                    .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            }
            response
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}
