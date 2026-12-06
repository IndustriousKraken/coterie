//! Top-level security middleware.
//!
//! [`csrf_protect_unless_exempt`] is layered as the OUTERMOST layer on
//! the application router so every state-changing request hits it
//! before any per-route logic runs. The intent is to make CSRF
//! protection *unforgettable*: a new POST/PUT/DELETE/PATCH route
//! inherits protection automatically — you don't have to remember to
//! layer `require_csrf` on the router that carries it.
//!
//! The pre-existing per-route `require_csrf` (in `middleware::auth`)
//! is now redundant and removed from the call graph; the contract
//! lives here and only here.
//!
//! # Why a top-level CSRF layer
//!
//! The previous design layered CSRF per-router (`route_layer`). The
//! portal admin routers correctly opted in; a parallel JSON admin
//! surface (since deleted — see CLAUDE.md and ARCHITECTURE-PUNCHLIST.md)
//! did not. Cookie auth + missing CSRF on admin endpoints meant an
//! admin browsing a malicious page could be made to issue cross-
//! origin POSTs that landed at those endpoints with their session
//! cookie attached.
//!
//! Lifting CSRF to the top of the router inverts the default: every
//! state-changing request is rejected unless it carries a valid
//! token, and adding a new route requires *explicit* opt-out (via
//! [`CSRF_EXEMPT_PATHS`] below) rather than explicit opt-in.

use askama::Template;
use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    middleware::Next,
    response::{Html, IntoResponse, Response},
};
use axum_extra::extract::CookieJar;
use futures_util::StreamExt;
use uuid::Uuid;

use crate::{
    api::{middleware::auth::SessionInfo, state::AppState},
    error::AppError,
    web::uploads::MAX_FILE_SIZE,
};

/// Paths that are intentionally exempt from CSRF validation.
///
/// Each entry needs a load-bearing reason. When in doubt, the right
/// answer is to NOT add to this list. PR review on additions should
/// require an explicit "this endpoint cannot carry a session-bound
/// CSRF token because…" justification.
///
/// The current entries:
///
/// * **`POST /api/payments/webhook/stripe`** — Stripe POSTs from its
///   own infrastructure with a `Stripe-Signature` header. The
///   webhook handler verifies the HMAC inside the dispatcher; that
///   IS the auth. No browser involved, no session, no CSRF possible.
///
/// * **`POST /public/signup`** and **`POST /public/donate`** —
///   cross-origin POSTs from the marketing/static site, which has
///   no session and lives on a different origin. These are gated by
///   the CORS allowed-origins list and rate-limited; that's the
///   security model for these endpoints.
///
/// * **`POST /public/events/:id/register`** — public event
///   registration request. The caller is an anonymous visitor (from the
///   marketing site or Coterie's own hosted registration page) with no
///   `session` cookie, so there is no session id to bind a token to.
///   Gated by the CORS allowlist + the per-IP `money_limiter` + the bot
///   challenge, in that order, and it only ever serves `Public`
///   events that have guest registration enabled. It claims nothing:
///   all it does is mail the address a confirmation link, capped per
///   address.
///
/// * **`POST /public/series/:id/enroll`** — public class enrollment
///   request. Same session-less anonymous caller as the event
///   endpoint above, gated the same way and further constrained to
///   series whose occurrences are `Public` and whose guest enrollment
///   is enabled.
///
/// * **`POST /register/confirm`** — confirms a guest registration from
///   the link mailed by the two endpoints above. Anonymous: a guest has
///   no account, so no session exists to bind a CSRF token to. The
///   authorization is the single-use, 60-minute token in the form body,
///   which only the holder of the mailed address has; a cross-site
///   request cannot supply it. Behind the per-IP `money_limiter`.
///
/// * **`POST /login`** — the browser portal login form
///   (`templates/auth/login.html`) posts here; no `session` cookie
///   exists yet to bind a CSRF token to. Gated by the login failure
///   budget, SameSite=Lax cookies, and the handler's same-origin
///   `Origin`/`Referer` check (the same model as `/auth/login`).
///
/// * **`POST /login/totp`** — the second-factor step of the portal
///   login; the caller holds only a `pending_login` cookie at this
///   point, not a `session` cookie, so there's no session id to bind
///   a CSRF token to. Same `Origin` check as `/login`.
///
/// * **`POST /forgot-password`** — anonymous password-reset request;
///   no session exists. Gated by the per-IP login rate limiter and an
///   enumeration-safe response.
///
/// * **`POST /reset-password`** — anonymous; authorization is the
///   single-use, time-limited reset token carried in the form body,
///   not a session.
///
/// * **`POST /setup`** — the first-run admin-creation wizard; runs
///   before any admin or session exists. Gated by the one-shot "no
///   admin yet" check + `setup_lock`.
///
/// * **`POST /auth/login`** — by definition no session exists yet,
///   so there's nothing to bind a CSRF token to. Login CSRF is a
///   real but separate threat (an attacker forces you to log into
///   their account); it's mitigated by SameSite=Lax cookies, by the
///   handler taking only `application/json` (which a cross-site HTML
///   form cannot send), and by the handler refusing a request whose
///   `Origin` header (or, without one, `Referer`) names another site
///   (`ServerConfig::accepts_origin`). Not part of the
///   state-changing-action CSRF contract this layer enforces.
///
/// * **`POST /auth/login/totp`** — same reason as `/auth/login`: the
///   caller has only a `pending_login` cookie at this point, not a
///   `session` cookie, so there's no session id to bind a CSRF token
///   to. The `pending_login` cookie itself is SameSite=Lax + HttpOnly
///   and lives for 5 minutes; that, the failure budget, the `Origin`
///   check, and the per-member TOTP code requirement are the auth
///   model here.
///
/// `POST /auth/logout` and `POST /logout` are NOT exempt — every
/// authenticated page renders a CSRF meta tag (via `BaseContext`),
/// HTMX stamps the token on every request, and a forced logout is
/// the kind of action that's worth protecting end-to-end.
const CSRF_EXEMPT_PATHS: &[(&str, &str)] = &[
    ("POST", "/api/payments/webhook/stripe"),
    ("POST", "/public/signup"),
    ("POST", "/public/donate"),
    // Public event registration request. The caller is an anonymous
    // visitor with no `session` cookie, so there is no session id to
    // bind a CSRF token to. Gated by the CORS allowlist, then the
    // per-IP `money_limiter`, then the bot challenge — in that order —
    // and further constrained to `Public`-visibility events that have
    // guest registration enabled.
    ("POST", "/public/events/:id/register"),
    // Public class enrollment request — same session-less caller, same
    // protections in the same order, at series scope.
    ("POST", "/public/series/:id/enroll"),
    // Guest registration confirmation. Anonymous (a guest has no
    // session); the single-use emailed token in the body is the
    // authorization, and a cross-site request cannot know it.
    ("POST", "/register/confirm"),
    // Browser portal web-auth forms: the caller has no `session`
    // cookie yet (these endpoints exist to authenticate or first-
    // provision them), so there is no session id to bind a CSRF token
    // to. See the doc comment above for each entry's rationale.
    ("POST", "/login"),
    ("POST", "/login/totp"),
    ("POST", "/forgot-password"),
    ("POST", "/reset-password"),
    ("POST", "/setup"),
    // JSON auth API: same session-less rationale as the web forms.
    ("POST", "/auth/login"),
    ("POST", "/auth/login/totp"),
];

fn is_exempt(method: &Method, path: &str) -> bool {
    CSRF_EXEMPT_PATHS
        .iter()
        .any(|(m, p)| *m == method.as_str() && path_matches(p, path))
}

/// Exact segment match, except a `:param` segment in the pattern matches
/// any one non-empty segment.
///
/// This layer sits above the router, so it compares raw request paths
/// against the route patterns itself rather than reading axum's
/// `MatchedPath` — which isn't populated yet here. String equality alone
/// would silently fail to exempt any parameterized route, and "silently
/// not exempt" on a session-less endpoint means a 403 nobody can debug.
fn path_matches(pattern: &str, path: &str) -> bool {
    let mut pattern_segments = pattern.split('/');
    let mut path_segments = path.split('/');
    loop {
        match (pattern_segments.next(), path_segments.next()) {
            (None, None) => return true,
            (Some(p), Some(actual)) => {
                let ok = if let Some(name) = p.strip_prefix(':') {
                    !name.is_empty() && !actual.is_empty()
                } else {
                    p == actual
                };
                if !ok {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

/// Top-level CSRF middleware.
///
/// Behavior:
///
/// 1. Read-only methods (GET / HEAD / OPTIONS) pass through unmodified.
/// 2. State-changing methods on exempt paths pass through. The
///    handler is responsible for whatever auth scheme replaces CSRF
///    (Stripe signature, CORS gate, etc.).
/// 3. State-changing methods on non-exempt paths: the request must
///    carry a valid session cookie AND a valid `X-CSRF-Token` header
///    (or, for plain `application/x-www-form-urlencoded` bodies, a
///    `csrf_token` form field) bound to that session. Anything else
///    is rejected with 403.
///
/// On success, this middleware injects [`SessionInfo`] into the
/// request extensions so downstream per-route auth middleware doesn't
/// have to re-read the session cookie. (`require_auth` /
/// `require_admin_redirect` still re-validate independently — that's
/// defense in depth, not redundancy worth trimming.)
pub async fn csrf_protect_unless_exempt(
    State(state): State<AppState>,
    jar: CookieJar,
    request: Request,
    next: Next,
) -> Result<Response, AppError> {
    let method = request.method().clone();
    let path = request.uri().path().to_string();

    if matches!(method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return Ok(next.run(request).await);
    }
    if is_exempt(&method, &path) {
        return Ok(next.run(request).await);
    }

    // Need a session to have a CSRF token. No session = blocked.
    let session_cookie = jar.get("session").ok_or(AppError::Forbidden)?;
    let session = state
        .service_context
        .auth_service
        .validate_session(session_cookie.value())
        .await?
        .ok_or(AppError::Forbidden)?;
    let session_id = session.id.clone();
    let member_id = session.member_id;

    // Path 1: header-bearing requests (HTMX, fetch). Validate
    // immediately — no need to touch the body.
    if let Some(token) = request
        .headers()
        .get("X-CSRF-Token")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
    {
        let is_valid = state
            .service_context
            .csrf_service
            .validate_token(&session_id, &token)
            .await?;
        if !is_valid {
            return Err(AppError::Forbidden);
        }
        let mut request = request;
        request.extensions_mut().insert(SessionInfo { session_id });
        return Ok(next.run(request).await);
    }

    // Path 2: form-encoded body (urlencoded or multipart). Anything
    // else is rejected — JSON callers must use the header path.
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if content_type.starts_with("application/x-www-form-urlencoded") {
        return validate_form_body(state, session_id, request, next).await;
    }
    if content_type.starts_with("multipart/form-data") {
        return validate_multipart_body(
            state,
            session_id,
            member_id,
            &content_type,
            &path,
            request,
            next,
        )
        .await;
    }
    // JSON / missing / other — expected to bring the header.
    Err(AppError::Forbidden)
}

/// Cap on a form body that carries no file: far above any form we send
/// (the largest is a few KB of admin notes).
const FORM_BODY_LIMIT: usize = 1024 * 1024;

/// Form-urlencoded body path. Buffer body (up to [`FORM_BODY_LIMIT`]),
/// deserialize the `csrf_token` field, validate, then hand bytes back to
/// the handler.
async fn validate_form_body(
    state: AppState,
    session_id: String,
    request: Request,
    next: Next,
) -> Result<Response, AppError> {
    let (mut parts, body) = request.into_parts();
    let bytes = to_bytes(body, FORM_BODY_LIMIT)
        .await
        .map_err(|_| AppError::BadRequest("Request body too large".to_string()))?;

    #[derive(serde::Deserialize)]
    struct CsrfField {
        csrf_token: String,
    }
    let parsed: CsrfField =
        serde_urlencoded::from_bytes(&bytes).map_err(|_| AppError::Forbidden)?;
    let is_valid = state
        .service_context
        .csrf_service
        .validate_token(&session_id, &parsed.csrf_token)
        .await?;
    if !is_valid {
        return Err(AppError::Forbidden);
    }

    parts.extensions.insert(SessionInfo { session_id });
    let request = Request::from_parts(parts, Body::from(bytes));
    Ok(next.run(request).await)
}

/// Largest multipart form body accepted on an upload route: the
/// per-file size budget (10MB) plus headroom for the other fields. The
/// CSRF layer buffers up to this much to find the token, and the upload
/// routes raise axum's 2MB extractor default to the same figure — with
/// the default left in place the handler could not read a single field
/// of a form carrying an ordinary phone photo.
pub const MULTIPART_BODY_LIMIT: usize = 12 * 1024 * 1024;

/// The routes whose forms carry a file. These, and only these, are
/// buffered up to [`MULTIPART_BODY_LIMIT`]; a multipart body posted
/// anywhere else is held to [`FORM_BODY_LIMIT`].
///
/// Must list exactly the routes that `web/portal/mod.rs` layers with
/// `DefaultBodyLimit::max(MULTIPART_BODY_LIMIT)`. This layer sits above
/// the router, so it cannot read that off the matched route — the same
/// reason [`CSRF_EXEMPT_PATHS`] spells its paths out.
pub const UPLOAD_PATHS: &[&str] = &[
    "/portal/submissions",
    "/portal/submissions/:id/update",
    "/portal/admin/events/new",
    "/portal/admin/events/drafts/:id",
    "/portal/admin/events/:id/update",
    "/portal/admin/announcements/new",
    "/portal/admin/announcements/drafts/:id",
    "/portal/admin/announcements/:id/update",
];

fn is_upload_path(path: &str) -> bool {
    UPLOAD_PATHS
        .iter()
        .any(|pattern| path_matches(pattern, path))
}

/// Whether `path` is under the admin router, where only an admin's
/// session gets the large limit on an upload route.
fn is_admin_path(path: &str) -> bool {
    path.starts_with("/portal/admin/")
}

/// How much of a multipart body posted to `path` by `member_id` is
/// buffered: [`MULTIPART_BODY_LIMIT`] on an upload route the member
/// could actually use, [`FORM_BODY_LIMIT`] otherwise.
///
/// The admin upload routes are refused to a non-admin by the router's
/// own gate, but that gate runs after this layer has read the body. So
/// the member is looked up here for those routes, and a session that is
/// not an admin's is held to the small limit. A failed lookup counts as
/// "not an admin". The member upload routes (proposal submissions) keep
/// the large limit for every session.
async fn multipart_limit(state: &AppState, member_id: Uuid, path: &str) -> usize {
    if !is_upload_path(path) {
        return FORM_BODY_LIMIT;
    }
    if !is_admin_path(path) {
        return MULTIPART_BODY_LIMIT;
    }
    let is_admin = state
        .service_context
        .member_repo
        .find_by_id(member_id)
        .await
        .ok()
        .flatten()
        .is_some_and(|member| member.is_admin);
    if is_admin {
        MULTIPART_BODY_LIMIT
    } else {
        FORM_BODY_LIMIT
    }
}

/// Multipart body path, for a plain (non-HTMX) form post that carries
/// its token as a field rather than in `X-CSRF-Token`. Templates emit
/// `csrf_token` as the first field, so we stream the buffered body
/// through `multer`, stop after we find it, and then reconstruct the
/// request from the buffered bytes for the handler to re-parse.
///
/// How much is buffered depends on the route and the caller (see
/// [`multipart_limit`]): [`MULTIPART_BODY_LIMIT`] on [`UPLOAD_PATHS`],
/// where a larger body is answered by [`upload_too_large`], and
/// [`FORM_BODY_LIMIT`] everywhere else.
///
/// This runs before routing and before any admin gate: all it takes to
/// get here is a valid session cookie, of any member in any status. The
/// limits above are therefore what one member can make the server hold
/// per request, which is why the large one is not the default, and why
/// an admin upload route grants it to admins only.
async fn validate_multipart_body(
    state: AppState,
    session_id: String,
    member_id: Uuid,
    content_type: &str,
    path: &str,
    request: Request,
    next: Next,
) -> Result<Response, AppError> {
    let boundary = multer::parse_boundary(content_type).map_err(|_| AppError::Forbidden)?;

    let (mut parts, body) = request.into_parts();
    let bytes = if multipart_limit(&state, member_id, path).await == MULTIPART_BODY_LIMIT {
        let read = read_within_limit(
            body,
            &parts.headers,
            MULTIPART_BODY_LIMIT,
            OVERSIZE_DRAIN_LIMIT,
        )
        .await?;
        match read {
            Some(bytes) => bytes,
            None => return upload_too_large(&parts.headers),
        }
    } else {
        read_within_limit(body, &parts.headers, FORM_BODY_LIMIT, 0)
            .await?
            .ok_or_else(|| AppError::BadRequest("Request body too large".to_string()))?
    };

    // Bytes is reference-counted, so cloning to feed `multer` is cheap.
    let stream_bytes = bytes.clone();
    let stream = futures_util::stream::once(async move { Ok::<_, std::io::Error>(stream_bytes) });
    let mut multipart = multer::Multipart::new(stream, boundary);

    let mut token: Option<String> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|_| AppError::Forbidden)?
    {
        if field.name() == Some("csrf_token") {
            token = Some(field.text().await.map_err(|_| AppError::Forbidden)?);
            break;
        }
    }
    let token = token.ok_or(AppError::Forbidden)?;

    let is_valid = state
        .service_context
        .csrf_service
        .validate_token(&session_id, &token)
        .await?;
    if !is_valid {
        return Err(AppError::Forbidden);
    }

    parts.extensions.insert(SessionInfo { session_id });
    let request = Request::from_parts(parts, Body::from(bytes));
    Ok(next.run(request).await)
}

/// How much of an over-limit upload is read and thrown away so the
/// response can be delivered. See [`read_within_limit`].
const OVERSIZE_DRAIN_LIMIT: usize = 8 * MULTIPART_BODY_LIMIT;

/// The whole of `body`, or `None` when it is larger than `limit`.
///
/// An over-limit body is not simply abandoned. A browser is still
/// sending it, and a server that answers and stops reading resets the
/// connection under that upload: the browser then shows its own
/// "connection was reset" page and never the answer. So the rest is
/// read and discarded — unbuffered, and only until `drain_limit` bytes
/// have been read in all, beyond which the reset is accepted. A
/// `drain_limit` of 0 drains nothing.
///
/// A declared `Content-Length` over the limit skips the buffering
/// altogether. It is never used to size the buffer: the buffer grows
/// with what has actually arrived, so a request that declares a large
/// body and then sends nothing holds nothing.
async fn read_within_limit(
    body: Body,
    headers: &HeaderMap,
    limit: usize,
    drain_limit: usize,
) -> Result<Option<Bytes>, AppError> {
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    let mut within_limit = declared.is_none_or(|length| length <= limit);

    let mut stream = body.into_data_stream();
    let mut buffered = Vec::new();
    let mut read = 0usize;
    while within_limit || read < drain_limit {
        let Some(chunk) = stream.next().await else {
            break;
        };
        let chunk = chunk
            .map_err(|_| AppError::BadRequest("Request body could not be read".to_string()))?;
        read = read.saturating_add(chunk.len());
        if read > limit {
            within_limit = false;
            buffered = Vec::new();
        }
        if within_limit {
            buffered.extend_from_slice(&chunk);
        }
    }
    Ok(within_limit.then(|| Bytes::from(buffered)))
}

#[derive(Template)]
#[template(path = "upload_too_large.html")]
struct UploadTooLargeTemplate {
    max_image_mb: usize,
}

/// The answer to a multipart form over [`MULTIPART_BODY_LIMIT`]. A
/// browser navigation gets a page it can read, with 413; any other
/// caller gets the plain error it always did.
///
/// This layer is outside `security_headers`, so the page carries its
/// own policy: it has no script, and is allowed none.
fn upload_too_large(headers: &HeaderMap) -> Result<Response, AppError> {
    let wants_html = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|accept| accept.contains("text/html"));
    if !wants_html {
        return Err(AppError::BadRequest("Request body too large".to_string()));
    }

    let page = UploadTooLargeTemplate {
        max_image_mb: MAX_FILE_SIZE / (1024 * 1024),
    }
    .render()
    .map_err(|e| AppError::Internal(format!("Template error: {}", e)))?;
    Ok((
        StatusCode::PAYLOAD_TOO_LARGE,
        [
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'self'; frame-ancestors 'none'; base-uri 'none'",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::X_FRAME_OPTIONS, "DENY"),
        ],
        Html(page),
    )
        .into_response())
}

#[cfg(test)]
mod oversize_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn chunked(chunks: usize, chunk_len: usize) -> Body {
        let chunks = (0..chunks).map(move |_| Ok::<_, std::io::Error>(vec![b'x'; chunk_len]));
        Body::from_stream(futures_util::stream::iter(chunks))
    }

    fn declared(length: usize) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_LENGTH, length.into());
        headers
    }

    #[tokio::test]
    async fn a_body_within_the_limit_is_returned_whole() {
        for headers in [HeaderMap::new(), declared(40)] {
            let bytes = read_within_limit(chunked(4, 10), &headers, 40, 400)
                .await
                .unwrap()
                .expect("within the limit");
            assert_eq!(bytes.len(), 40);
        }
    }

    #[tokio::test]
    async fn a_body_over_the_limit_is_refused_whether_or_not_it_says_so() {
        // Undeclared, declared honestly, and declared small but long.
        for headers in [HeaderMap::new(), declared(50), declared(10)] {
            let read = read_within_limit(chunked(5, 10), &headers, 40, 400)
                .await
                .unwrap();
            assert!(read.is_none());
        }
    }

    /// A body stream that counts how many chunks were pulled from it.
    fn counted(chunks: usize, chunk_len: usize) -> (Body, std::sync::Arc<AtomicUsize>) {
        let pulled = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = pulled.clone();
        let chunks = (0..chunks).map(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok::<_, std::io::Error>(vec![b'x'; chunk_len])
        });
        (
            Body::from_stream(futures_util::stream::iter(chunks)),
            pulled,
        )
    }

    #[tokio::test]
    async fn an_over_limit_body_is_drained_only_as_far_as_the_drain_limit() {
        let (body, pulled) = counted(100, 10);
        let read = read_within_limit(body, &HeaderMap::new(), 40, 200)
            .await
            .unwrap();
        assert!(read.is_none());
        assert_eq!(
            pulled.load(Ordering::SeqCst),
            20,
            "stops at the drain limit"
        );

        // With nothing to drain, reading stops at the chunk that crossed
        // the limit.
        let (body, pulled) = counted(100, 10);
        let read = read_within_limit(body, &HeaderMap::new(), 40, 0)
            .await
            .unwrap();
        assert!(read.is_none());
        assert_eq!(pulled.load(Ordering::SeqCst), 5);

        // A body that declares itself over the limit is not read at all.
        let (body, pulled) = counted(100, 10);
        let read = read_within_limit(body, &declared(1000), 40, 0)
            .await
            .unwrap();
        assert!(read.is_none());
        assert_eq!(pulled.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_admin_upload_routes_are_told_apart_from_the_member_ones() {
        for pattern in UPLOAD_PATHS {
            let path = pattern.replace(":id", "7b1c");
            assert_eq!(
                is_admin_path(&path),
                !path.starts_with("/portal/submissions"),
                "{path}"
            );
        }
        assert!(!is_admin_path("/portal/administrators"));
    }

    #[test]
    fn only_the_upload_routes_get_the_large_limit() {
        for path in [
            "/portal/submissions",
            "/portal/submissions/7b1c/update",
            "/portal/admin/events/new",
            "/portal/admin/events/drafts/7b1c",
            "/portal/admin/events/7b1c/update",
            "/portal/admin/announcements/new",
            "/portal/admin/announcements/drafts/7b1c",
            "/portal/admin/announcements/7b1c/update",
        ] {
            assert!(is_upload_path(path), "{path}");
        }
        for path in [
            "/portal/anything",
            "/portal/profile",
            "/portal/submissions/7b1c/withdraw",
            "/portal/admin/events/7b1c/delete",
            "/portal/admin/members/import",
            "/portal/admin/settings",
            "/logout",
        ] {
            assert!(!is_upload_path(path), "{path}");
        }
    }

    #[tokio::test]
    async fn a_body_that_fails_mid_read_is_an_error_not_a_short_body() {
        let broken = Body::from_stream(futures_util::stream::iter([
            Ok(vec![b'x'; 10]),
            Err(std::io::Error::other("connection lost")),
        ]));
        let read = read_within_limit(broken, &HeaderMap::new(), 40, 400).await;
        assert!(matches!(read, Err(AppError::BadRequest(_))));
    }

    #[test]
    fn only_a_caller_that_accepts_html_gets_the_page() {
        let mut browser = HeaderMap::new();
        browser.insert(
            header::ACCEPT,
            "text/html,application/xhtml+xml,*/*;q=0.8".parse().unwrap(),
        );
        let page = upload_too_large(&browser).expect("a page");
        assert_eq!(page.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let mut script = HeaderMap::new();
        script.insert(header::ACCEPT, "application/json".parse().unwrap());
        for headers in [script, HeaderMap::new()] {
            assert!(matches!(
                upload_too_large(&headers),
                Err(AppError::BadRequest(message)) if message == "Request body too large"
            ));
        }
    }
}

#[cfg(test)]
mod path_match_tests {
    use super::*;

    #[test]
    fn parameterized_exempt_path_matches_a_concrete_id() {
        let post = Method::POST;
        assert!(is_exempt(
            &post,
            "/public/events/f7c1e1a0-0000-4000-8000-000000000000/register",
        ));
        // A missing or extra segment is not a match, so the exemption
        // can't leak onto a neighbouring route.
        assert!(!is_exempt(&post, "/public/events//register"));
        assert!(!is_exempt(&post, "/public/events/register"));
        assert!(!is_exempt(&post, "/public/events/abc/register/extra"));
        assert!(!is_exempt(&post, "/public/events/abc/cancel"));
        // Static entries still match exactly, and only for their method.
        assert!(is_exempt(&post, "/public/donate"));
        assert!(!is_exempt(&post, "/public/donate/extra"));
        assert!(is_exempt(&post, "/register/confirm"));
        assert!(!is_exempt(&post, "/register/confirm/extra"));
        assert!(!is_exempt(&post, "/register"));
        assert!(!is_exempt(&Method::DELETE, "/public/donate"));
    }
}
