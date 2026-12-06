pub mod portal;
pub mod templates;
pub mod uploads;

use crate::api::state::AppState;
use axum::routing::{get, post};
use axum::Router;
use tower_http::services::ServeDir;

/// Escape HTML special characters to prevent XSS in raw HTML responses.
/// Use this for any user-supplied or database-sourced value interpolated
/// into `format!()` HTML strings (HTMX fragment responses, error messages, etc.).
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

pub fn create_web_routes(state: AppState) -> Router {
    Router::new()
        // Setup page (first-run)
        .route("/setup", get(templates::setup::setup_page))
        .route("/setup", post(templates::setup::setup_handler))
        // Auth pages (web interface)
        .route("/login", get(templates::auth::login_page))
        .route("/login", post(templates::auth::login_handler))
        .route("/login/totp", get(templates::auth::login_totp_page))
        .route("/login/totp", post(templates::auth::login_totp_handler))
        .route("/logout", post(templates::auth::logout_handler))
        // Email verification landing (from signup email link)
        .route("/verify", get(templates::verify::verify_handler))
        // Coterie-hosted public event registration page. Anonymous: the
        // shareable URL an organizer pastes into Discord or a newsletter.
        // The endpoint it posts to lives on the API surface at
        // POST /public/events/:id/register, and answers by emailing a
        // link to /register/confirm below.
        .route(
            "/events/:id/register",
            get(templates::event_register::event_register_page),
        )
        // Same page at series scope: the shareable URL for a class whose
        // pass is open to non-members. Posts to
        // POST /public/series/:id/enroll.
        .route(
            "/classes/:id/register",
            get(templates::class_register::class_register_page),
        )
        // Where the link in a guest registration's confirmation email
        // lands, for events and classes alike. Anonymous: the emailed
        // token is the authorization. GET shows what is being confirmed
        // and changes nothing; POST claims the seat.
        .route(
            "/register/confirm",
            get(templates::register_confirm::register_confirm_page)
                .post(templates::register_confirm::register_confirm_handler),
        )
        // Password reset flow
        .route(
            "/forgot-password",
            get(templates::reset::forgot_password_page),
        )
        .route(
            "/forgot-password",
            post(templates::reset::forgot_password_handler),
        )
        .route(
            "/reset-password",
            get(templates::reset::reset_password_page),
        )
        .route(
            "/reset-password",
            post(templates::reset::reset_password_handler),
        )
        // Portal routes
        .nest("/portal", portal::create_portal_routes(state.clone()))
        // Serve uploaded files (with auth check for private content)
        .route("/uploads/:filename", get(uploads::serve_upload))
        // Serve static assets (CSS, etc.) — no auth required
        .nest_service("/static", ServeDir::new("static"))
        .with_state(state.clone())
        // Layered here as well as in `api::create_app`: the two routers
        // are combined with `Router::merge`, and a layer added to one
        // side before the merge never reaches the other side's routes.
        // Without this every HTML page (login, the whole portal) went
        // out with no Content-Security-Policy, X-Frame-Options, nosniff
        // or HSTS, and with the nonce placeholder left unsubstituted.
        .layer(axum::middleware::from_fn_with_state(
            state,
            crate::api::middleware::security_headers::security_headers,
        ))
}
