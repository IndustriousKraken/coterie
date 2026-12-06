use std::sync::Arc;

use askama::Template;
use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    Json,
};
use axum_extra::extract::CookieJar;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::{
    api::state::{LoginLimiter, StepUpFactor},
    auth::{AuthService, CsrfService, PendingLoginService, TotpService},
    config::Settings,
    repository::{MemberRepository, PaymentRepository},
    service::{
        audit_service::AuditService,
        membership_type_service::MembershipTypeService,
        settings_service::{org_keys, SettingsService},
    },
    util::auth_log,
    web::templates::{BaseContext, HtmlTemplate},
};

#[derive(Template)]
#[template(path = "auth/login.html")]
pub struct LoginTemplate {
    pub base: BaseContext,
    pub redirect_url: Option<String>,
    /// The org's public signup page. Empty means the create-account link
    /// is not rendered — Coterie hosts no signup page of its own, so an
    /// unconfigured deployment has nowhere honest to send anyone.
    pub signup_url: String,
}

#[derive(Debug, Deserialize)]
pub struct LoginQuery {
    pub redirect: Option<String>,
}

/// The post-authentication destinations login honors: an allow-list of
/// site-relative paths — the portal, plus the two shareable registration
/// pages, so a member who followed a shared event link lands back on the
/// event instead of the dashboard.
///
/// One function for all three call sites (password login, the TOTP
/// second step, and `login_page`'s already-authenticated branch); the
/// predicate used to be written out twice, which is how two copies
/// drift. Everything else — an absolute URL, a protocol-relative
/// `//host`, any path containing `..` — is discarded so the caller falls
/// back to its default destination. Widening this to arbitrary
/// caller-supplied values would turn the most public page in the
/// application into an open redirect.
fn allowed_destination(url: &str) -> bool {
    if url.contains("..") {
        return false;
    }
    url.starts_with("/portal/")
        || ((url.starts_with("/events/") || url.starts_with("/classes/"))
            && url.ends_with("/register"))
}

#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
    /// HTML checkbox: present ("on") when checked, absent otherwise.
    #[serde(default)]
    pub remember_me: Option<String>,
    pub redirect_url: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct LoginResponse {
    pub success: bool,
    pub redirect: Option<String>,
    pub error: Option<String>,
}

// GET /login - redirect to dashboard if already logged in
pub async fn login_page(
    State(auth_service): State<Arc<AuthService>>,
    State(member_repo): State<Arc<dyn MemberRepository>>,
    State(settings_service): State<Arc<SettingsService>>,
    jar: CookieJar,
    Query(query): Query<LoginQuery>,
) -> Response {
    // Check if user already has a valid session
    if let Some(session_cookie) = jar.get("session") {
        if let Ok(Some(session)) = auth_service.validate_session(session_cookie.value()).await {
            // Already logged in — send Expired members to the restoration
            // page directly. Everyone else goes to the allow-listed
            // destination they arrived with (a member opening a shared
            // event link must not be bounced to the dashboard), or the
            // dashboard when there isn't one.
            use crate::domain::MemberStatus;
            let dest = match member_repo
                .find_by_id(session.member_id)
                .await
                .ok()
                .flatten()
                .map(|m| m.status)
            {
                Some(MemberStatus::Expired) => "/portal/restore",
                _ => query
                    .redirect
                    .as_deref()
                    .filter(|url| allowed_destination(url))
                    .unwrap_or("/portal/dashboard"),
            };
            return Redirect::to(dest).into_response();
        }
    }

    // This value lands in an `href` on the most public page in the app.
    // Askama escapes it, so an attribute can't be broken out of — but
    // escaping does nothing to a *scheme*, and a `javascript:` value would
    // render a click-to-execute link for every anonymous visitor. Only
    // http(s) is a signup page; anything else reads as unset, i.e. no link.
    let configured = settings_service
        .get_value(org_keys::SIGNUP_URL)
        .await
        .unwrap_or_default();
    let configured = configured.trim();
    let signup_url = if configured.starts_with("http://") || configured.starts_with("https://") {
        configured.to_string()
    } else {
        String::new()
    };

    let template = LoginTemplate {
        base: BaseContext::for_anon(),
        redirect_url: query.redirect,
        signup_url,
    };
    HtmlTemplate(template).into_response()
}

// POST /auth/login
//
// Login is intrinsically cross-cutting: rate-limit, member lookup, password
// hash, TOTP enrollment check, pending-login mint, session create, all keyed
// off cookie/secure flags from settings. Seven granular extractors would
// add noise without clarifying intent, so per D3 of the routing-architecture
// spec this handler keeps granular state for the load-bearing dependencies.
pub async fn login_handler(
    State(settings): State<Arc<Settings>>,
    State(login_limiter): State<LoginLimiter>,
    State(member_repo): State<Arc<dyn MemberRepository>>,
    State(db_pool): State<SqlitePool>,
    State(auth_service): State<Arc<AuthService>>,
    State(totp_service): State<Arc<TotpService>>,
    State(pending_login_service): State<Arc<PendingLoginService>>,
    State(payment_repo): State<Arc<dyn PaymentRepository>>,
    State(membership_type_service): State<Arc<MembershipTypeService>>,
    State(settings_service): State<Arc<SettingsService>>,
    headers: HeaderMap,
    Json(credentials): Json<LoginRequest>,
) -> Response {
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());
    if !settings.server.accepts_origin(&headers, false) {
        return cross_origin_refused("auth.login", ip);
    }

    // Budget check BEFORE any lookup or hashing, and read-only: the
    // budget is spent at the bottom, only when the credentials are
    // actually wrong.
    if !login_limiter
        .0
        .check(ip, &credentials.username, "auth.login")
    {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(LoginResponse {
                success: false,
                redirect: None,
                error: Some("Too many login attempts. Please try again later.".to_string()),
            }),
        )
            .into_response();
    }

    // The log distinguishes the denial reasons the single "Invalid
    // username or password" response deliberately collapses.
    let identifier = auth_log::safe_identifier(&credentials.username);

    // Find member by username or email. Something shaped like an email
    // is an email first: a username can no longer contain `@`, but rows
    // that predate that rule may, and one of those must not answer for
    // the member whose address it spells.
    let by_username = member_repo.find_by_username(&credentials.username);
    let by_email = member_repo.find_by_email(&credentials.username);
    let member = if credentials.username.contains('@') {
        match by_email.await.ok().flatten() {
            Some(member) => Some(member),
            None => by_username.await.ok().flatten(),
        }
    } else {
        match by_username.await.ok().flatten() {
            Some(member) => Some(member),
            None => by_email.await.ok().flatten(),
        }
    };

    if let Some(member) = member {
        // Get password hash from database
        // The member is already loaded on this surface, so the id the
        // lookup returns alongside the hash is redundant here.
        let password_hash = crate::auth::get_password_hash(&db_pool, &member.email)
            .await
            .ok()
            .flatten()
            .map(|(_, hash)| hash);

        // Verify password
        let password_valid = if let Some(hash) = password_hash {
            crate::auth::AuthService::verify_password(&credentials.password, &hash)
                .await
                .unwrap_or(false)
        } else {
            false
        };

        if password_valid {
            // Reject login for Pending/Suspended — they shouldn't have a
            // portal session at all. Expired members are allowed in so they
            // can reach the restoration flow and update payment.
            use crate::domain::MemberStatus;
            match member.status {
                MemberStatus::Active | MemberStatus::Honorary | MemberStatus::Expired => {}
                MemberStatus::Pending => {
                    auth_log::denied(
                        "auth.login",
                        "inactive_status",
                        Some(member.id),
                        Some(ip),
                        Some(identifier),
                        Some("pending"),
                    );
                    return (
                        StatusCode::FORBIDDEN,
                        Json(LoginResponse {
                            success: false,
                            redirect: None,
                            error: Some(
                                crate::api::handlers::public::pending_sign_in_message(
                                    payment_repo.as_ref(),
                                    &membership_type_service,
                                    &settings_service,
                                    &member,
                                )
                                .await
                                .to_string(),
                            ),
                        }),
                    )
                        .into_response();
                }
                MemberStatus::Suspended => {
                    auth_log::denied(
                        "auth.login",
                        "inactive_status",
                        Some(member.id),
                        Some(ip),
                        Some(identifier),
                        Some("suspended"),
                    );
                    return (
                        StatusCode::FORBIDDEN,
                        Json(LoginResponse {
                            success: false,
                            redirect: None,
                            error: Some(
                                "Your account has been suspended. Please contact an administrator."
                                    .to_string(),
                            ),
                        }),
                    )
                        .into_response();
                }
            }

            // 2FA branch: if the member enrolled in TOTP, do NOT issue a
            // session yet — mint a short-lived pending_login token and
            // redirect to /login/totp for the second factor. Skipping
            // session creation here is deliberate: a successful password
            // alone must not be a usable login. We also skip the
            // session-invalidation sweep (which we'd normally do for
            // session-fixation defense) and defer it to /login/totp,
            // because doing it here would let an attacker who guessed
            // the password log the victim out at will — a denial-of-
            // service vector that 2FA otherwise prevents.
            // Fail closed: a transient failure of the enrollment query
            // must NOT skip the 2FA branch. Surface as 500 instead so an
            // attacker can't race a DB blip into a password-only session.
            let totp_enabled = match totp_service.is_enabled(member.id).await {
                Ok(b) => b,
                Err(e) => {
                    tracing::error!("failed to query TOTP enrollment status: {}", e);
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(LoginResponse {
                            success: false,
                            redirect: None,
                            error: Some("Login failed. Please try again.".to_string()),
                        }),
                    )
                        .into_response();
                }
            };

            if totp_enabled {
                // First factor passed; this is a hand-off to /login/totp,
                // not yet a login.
                auth_log::ok(
                    "auth.login",
                    Some(member.id),
                    Some(ip),
                    None,
                    Some("2fa_required"),
                );
                // The submitted identifier rides along so /login/totp
                // spends the same account budget this attempt would
                // have — a member who signs in with their username
                // keys under that username on both factors.
                let pending_token = match pending_login_service
                    .create(
                        member.id,
                        credentials.remember_me.is_some(),
                        &credentials.username,
                    )
                    .await
                {
                    Ok(t) => t,
                    Err(e) => {
                        tracing::error!("Failed to mint pending_login: {}", e);
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(LoginResponse {
                                success: false,
                                redirect: None,
                                error: Some("Login failed. Please try again.".to_string()),
                            }),
                        )
                            .into_response();
                    }
                };
                let pending_cookie = crate::auth::pending_login::create_cookie(
                    &pending_token,
                    settings.server.cookies_are_secure(),
                );
                // Preserve the originally-requested URL through the second
                // step. Path-validated below in the /login/totp handler.
                let next_redirect = credentials
                    .redirect_url
                    .as_deref()
                    .filter(|url| allowed_destination(url))
                    .map(|url| format!("/login/totp?redirect={}", urlencoding::encode(url)))
                    .unwrap_or_else(|| "/login/totp".to_string());

                let cookie_header = match pending_cookie.to_string().parse() {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::error!("Failed to construct pending_login cookie header: {}", e);
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(LoginResponse {
                                success: false,
                                redirect: None,
                                error: Some("Login failed. Please try again.".to_string()),
                            }),
                        )
                            .into_response();
                    }
                };
                let redirect_header = match next_redirect.parse() {
                    Ok(v) => v,
                    Err(_) => "/login/totp".parse().expect("static"),
                };
                let mut headers = HeaderMap::new();
                headers.insert(header::SET_COOKIE, cookie_header);
                headers.insert("HX-Redirect", redirect_header);
                return (
                    StatusCode::OK,
                    headers,
                    Json(LoginResponse {
                        success: true,
                        redirect: Some(next_redirect),
                        error: None,
                    }),
                )
                    .into_response();
            }

            // Invalidate any pre-existing sessions for this member before
            // creating the new one. Prevents session fixation: if an attacker
            // planted a cookie in the victim's browser, that token is now
            // dead.
            let _ = auth_service.invalidate_all_sessions(member.id).await;

            // Create session
            let (_session, token) = match auth_service
                .create_session(
                    member.id,
                    if credentials.remember_me.is_some() {
                        24 * 30
                    } else {
                        24
                    },
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!("Failed to create session after password verify: {}", e);
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(LoginResponse {
                            success: false,
                            redirect: None,
                            error: Some("Login failed. Please try again.".to_string()),
                        }),
                    )
                        .into_response();
                }
            };
            // Create session cookie. Secure flag is driven by server config
            // so local http dev still works while TLS deployments get it set.
            let max_age_secs = if credentials.remember_me.is_some() {
                60 * 60 * 24 * 30 // 30 days
            } else {
                60 * 60 * 24 // 24 hours
            };
            let secure_attr = if settings.server.cookies_are_secure() {
                "; Secure"
            } else {
                ""
            };
            let cookie_value = format!(
                "session={}; HttpOnly; SameSite=Lax; Path=/; Max-Age={}{}",
                token, max_age_secs, secure_attr,
            );

            // Expired members go straight to the restoration flow. Active/
            // Honorary go to the originally-requested URL (if validated) or
            // the dashboard. Path validation guards against open-redirect.
            let default_destination = if member.status == MemberStatus::Expired {
                "/portal/restore".to_string()
            } else {
                "/portal/dashboard".to_string()
            };
            let redirect_url = credentials
                .redirect_url
                .filter(|url| allowed_destination(url))
                .unwrap_or(default_destination);

            // Build response headers. Both values are server-controlled
            // (token is hex; redirect_url has been path-validated to
            // /portal/...), but using parse().unwrap() panics on any
            // future-proofing surprise. Treat parse failures as a 500
            // rather than crashing the request handler.
            let cookie_header = match cookie_value.parse() {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!("Failed to construct session cookie header: {}", e);
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(LoginResponse {
                            success: false,
                            redirect: None,
                            error: Some("Login failed. Please try again.".to_string()),
                        }),
                    )
                        .into_response();
                }
            };
            let redirect_header = match redirect_url.parse() {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!(
                        "Invalid redirect URL after login (will use dashboard): {}",
                        e
                    );
                    "/portal/dashboard"
                        .parse()
                        .expect("static path always parses")
                }
            };

            let mut headers = HeaderMap::new();
            headers.insert(header::SET_COOKIE, cookie_header);
            headers.insert("HX-Redirect", redirect_header);

            auth_log::ok("auth.login", Some(member.id), Some(ip), None, None);

            return (
                StatusCode::OK,
                headers,
                Json(LoginResponse {
                    success: true,
                    redirect: Some(redirect_url),
                    error: None,
                }),
            )
                .into_response();
        }
        auth_log::denied(
            "auth.login",
            "bad_password",
            Some(member.id),
            Some(ip),
            Some(identifier),
            None,
        );
    } else {
        // User not found — run Argon2 against a dummy hash so the response
        // latency is indistinguishable from a wrong-password attempt.
        crate::auth::AuthService::verify_dummy(&credentials.password).await;
        auth_log::denied(
            "auth.login",
            "unknown_email",
            None,
            Some(ip),
            Some(identifier),
            None,
        );
    }

    // Invalid credentials. Both denial paths above (wrong password, no
    // such member) fall through here, so one call spends the budget for
    // both — and neither the status-rejected paths nor any success
    // reaches it.
    login_limiter.0.record_failure(ip, &credentials.username);

    (
        StatusCode::UNAUTHORIZED,
        Json(LoginResponse {
            success: false,
            redirect: None,
            error: Some("Invalid username or password".to_string()),
        }),
    )
        .into_response()
}

/// The answer to a login or second-factor POST whose `Origin` header
/// names another site (`ServerConfig::accepts_origin`). Refused before
/// any credential is looked at and without spending any budget.
fn cross_origin_refused(event: &str, ip: std::net::IpAddr) -> Response {
    auth_log::denied(event, "cross_origin", None, Some(ip), None, None);
    (
        StatusCode::FORBIDDEN,
        Json(LoginResponse {
            success: false,
            redirect: None,
            error: Some("Please sign in from this site's own login page.".to_string()),
        }),
    )
        .into_response()
}

// POST /logout
//
// CSRF is enforced at the application root by
// `csrf_protect_unless_exempt`. The base layout renders the meta tag
// globally and HTMX stamps `X-CSRF-Token` on every state-changing
// request, so the logout button works from any page. This handler
// runs only after a valid token has been seen.
pub async fn logout_handler(
    State(auth_service): State<Arc<AuthService>>,
    State(csrf_service): State<Arc<CsrfService>>,
    State(audit_service): State<Arc<AuditService>>,
    State(settings): State<Arc<Settings>>,
    headers: HeaderMap,
    jar: CookieJar,
) -> impl IntoResponse {
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());
    if let Some(session_cookie) = jar.get("session") {
        if let Ok(Some(session)) = auth_service.validate_session(session_cookie.value()).await {
            let _ = csrf_service.delete_token(&session.id).await;
            audit_service
                .log(
                    Some(session.member_id),
                    "logout",
                    "session",
                    &session.id,
                    None,
                    None,
                    None,
                )
                .await;
            auth_log::ok("auth.logout", Some(session.member_id), Some(ip), None, None);
        }
        let _ = auth_service
            .invalidate_session(session_cookie.value())
            .await;
    }

    let mut headers = HeaderMap::new();
    headers.insert(
        header::SET_COOKIE,
        "session=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0"
            .parse()
            .unwrap(),
    );
    headers.insert("HX-Redirect", "/login".parse().unwrap());

    (StatusCode::OK, headers)
}

// ============================================================================
// TOTP second-step login
// ============================================================================
//
// Accessible only with a valid `pending_login` cookie. Two failure modes:
//   - cookie missing/expired/unknown → redirect to /login (start over)
//   - cookie valid but code wrong   → re-render the form with an error
//
// On success: consume the pending_login row, run the same session-fixation
// sweep + cookie issuance the normal /auth/login path would have done.

#[derive(Template)]
#[template(path = "auth/login_totp.html")]
pub struct LoginTotpTemplate {
    pub base: BaseContext,
    pub redirect_url: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct LoginTotpQuery {
    pub redirect: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct LoginTotpRequest {
    /// 6-digit TOTP code OR a recovery code (XXXX-XXXX-XXXX). The
    /// handler tries TOTP first, then falls back to recovery-code
    /// consume — they're mutually exclusive in practice (a valid TOTP
    /// won't ever match the recovery-code format and vice versa).
    pub code: String,
    pub redirect_url: Option<String>,
}

pub async fn login_totp_page(
    State(auth_service): State<Arc<AuthService>>,
    State(pending_login_service): State<Arc<PendingLoginService>>,
    jar: CookieJar,
    Query(query): Query<LoginTotpQuery>,
) -> Response {
    // Already fully logged in? Don't make them go through the form again.
    if let Some(session_cookie) = jar.get("session") {
        if auth_service
            .validate_session(session_cookie.value())
            .await
            .ok()
            .flatten()
            .is_some()
        {
            return Redirect::to("/portal/dashboard").into_response();
        }
    }

    // No pending_login cookie? Start over from /login.
    let pending_token = match jar.get(crate::auth::pending_login::COOKIE_NAME) {
        Some(c) => c.value().to_string(),
        None => return Redirect::to("/login").into_response(),
    };

    // Pending row must exist and be unexpired. If the cookie is stale,
    // wipe it and redirect — leaving it set keeps the page wedged on
    // refresh.
    let pending = pending_login_service
        .find(&pending_token)
        .await
        .ok()
        .flatten();
    if pending.is_none() {
        let mut headers = HeaderMap::new();
        let clear = crate::auth::pending_login::create_clear_cookie();
        if let Ok(v) = clear.to_string().parse() {
            headers.insert(header::SET_COOKIE, v);
        }
        headers.insert("Location", "/login".parse().unwrap());
        return (StatusCode::SEE_OTHER, headers).into_response();
    }

    let template = LoginTotpTemplate {
        base: BaseContext::for_anon(),
        redirect_url: query.redirect,
        error: None,
    };
    HtmlTemplate(template).into_response()
}

// Second-step TOTP login is a small constellation of services — pending-login
// lookup/consume, member lookup, TOTP verify, recovery-code consume against
// the pool, session invalidate-all/create, and cookie attributes from
// settings. Granular extraction per D1, with cookie/secure flags coming from
// `settings`.
#[allow(clippy::too_many_arguments)]
pub async fn login_totp_handler(
    State(settings): State<Arc<Settings>>,
    State(login_limiter): State<LoginLimiter>,
    State(db_pool): State<SqlitePool>,
    State(auth_service): State<Arc<AuthService>>,
    State(member_repo): State<Arc<dyn MemberRepository>>,
    State(totp_service): State<Arc<TotpService>>,
    State(pending_login_service): State<Arc<PendingLoginService>>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(payload): Json<LoginTotpRequest>,
) -> Response {
    // The account budget is checked below, once the pending login names
    // the member — the second factor carries no identifier of its own.
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());
    if !settings.server.accepts_origin(&headers, false) {
        return cross_origin_refused("auth.totp", ip);
    }

    let pending_token = match jar.get(crate::auth::pending_login::COOKIE_NAME) {
        Some(c) => c.value().to_string(),
        None => {
            auth_log::denied(
                "auth.totp",
                "totp_expired_pending",
                None,
                Some(ip),
                None,
                Some("no_pending_cookie"),
            );
            let mut headers = HeaderMap::new();
            headers.insert("HX-Redirect", "/login".parse().unwrap());
            return (
                StatusCode::UNAUTHORIZED,
                headers,
                Json(LoginResponse {
                    success: false,
                    redirect: Some("/login".to_string()),
                    error: Some("Your login session expired. Please sign in again.".to_string()),
                }),
            )
                .into_response();
        }
    };

    let pending = match pending_login_service.find(&pending_token).await {
        Ok(Some(p)) => p,
        _ => {
            // Cookie present but the row is gone: aged out, consumed, or
            // never existed. The member can't tell these apart either —
            // hence a distinct reason in the log.
            auth_log::denied(
                "auth.totp",
                "totp_expired_pending",
                None,
                Some(ip),
                None,
                None,
            );
            let mut headers = HeaderMap::new();
            let clear = crate::auth::pending_login::create_clear_cookie();
            if let Ok(v) = clear.to_string().parse() {
                headers.insert(header::SET_COOKIE, v);
            }
            headers.insert("HX-Redirect", "/login".parse().unwrap());
            return (
                StatusCode::UNAUTHORIZED,
                headers,
                Json(LoginResponse {
                    success: false,
                    redirect: Some("/login".to_string()),
                    error: Some("Your login session expired. Please sign in again.".to_string()),
                }),
            )
                .into_response();
        }
    };

    let member = match member_repo.find_by_id(pending.member_id).await {
        Ok(Some(m)) => m,
        _ => {
            auth_log::denied(
                "auth.totp",
                "unknown_member",
                Some(pending.member_id),
                Some(ip),
                None,
                None,
            );
            return (
                StatusCode::UNAUTHORIZED,
                Json(LoginResponse {
                    success: false,
                    redirect: None,
                    error: Some("Account not found.".to_string()),
                }),
            )
                .into_response();
        }
    };

    // Second-factor failures spend the SAME account budget /login
    // spends, keyed on the account under attack rather than on whatever
    // address the attacker is using: switching surfaces buys no fresh
    // allowance for brute-forcing the 6-digit code space. Checked before
    // the code is verified, like the first factor.
    //
    // Keyed on the identifier the first factor was SUBMITTED with, which
    // the pending login carries. This surface accepts a username or an
    // email, and the budget is keyed as submitted so spending it can't
    // reveal which accounts exist. (The email is the fallback only for
    // rows minted before that column existed.)
    //
    // That budget is one per spelling, so on its own it gave someone
    // holding the password five guesses under the username and five
    // more under the email. The member's own second-factor budget sits
    // on top: one allowance however the first factor was typed, on
    // either surface, shared with the portal's step-up prompts. The
    // caller is here with the right password, so keying on the member
    // tells them nothing new.
    let budget_key = pending.identifier.as_deref().unwrap_or(&member.email);
    if !login_limiter.0.check(ip, budget_key, "auth.totp")
        || !login_limiter
            .0
            .check_member(ip, member.id, StepUpFactor::SecondFactor, "auth.totp")
    {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(LoginResponse {
                success: false,
                redirect: None,
                error: Some("Too many login attempts. Please try again later.".to_string()),
            }),
        )
            .into_response();
    }

    // Try TOTP first; if that fails, try the recovery-code path. The
    // two formats don't overlap (6 digits vs hyphenated alphanumeric)
    // so a valid input only ever satisfies one branch.
    let totp_ok = totp_service
        .verify_for_member(member.id, &payload.code, &member.email)
        .await
        .unwrap_or(false);
    let used_recovery = if totp_ok {
        false
    } else {
        match crate::auth::recovery_codes::try_consume(&db_pool, member.id, &payload.code).await {
            Ok(consumed) => consumed,
            Err(e) => {
                tracing::error!("Recovery-code consume failed: {}", e);
                false
            }
        }
    };

    if !totp_ok && !used_recovery {
        login_limiter.0.record_failure(ip, budget_key);
        login_limiter
            .0
            .record_member_failure(member.id, StepUpFactor::SecondFactor);
        auth_log::denied(
            "auth.totp",
            "totp_invalid",
            Some(member.id),
            Some(ip),
            None,
            None,
        );
        return (
            StatusCode::UNAUTHORIZED,
            Json(LoginResponse {
                success: false,
                redirect: None,
                error: Some("Invalid code. Try again.".to_string()),
            }),
        )
            .into_response();
    }

    // Code accepted. Atomically consume the pending_login (so retries
    // can't issue a second session) and create the real one.
    let consumed = pending_login_service
        .consume(&pending_token)
        .await
        .ok()
        .flatten();
    if consumed.is_none() {
        // Lost a race with another window or expiry — make them retry.
        auth_log::denied(
            "auth.totp",
            "totp_expired_pending",
            Some(member.id),
            Some(ip),
            None,
            Some("consume_race"),
        );
        let mut headers = HeaderMap::new();
        headers.insert("HX-Redirect", "/login".parse().unwrap());
        return (
            StatusCode::UNAUTHORIZED,
            headers,
            Json(LoginResponse {
                success: false,
                redirect: Some("/login".to_string()),
                error: Some("Login expired. Please sign in again.".to_string()),
            }),
        )
            .into_response();
    }

    // Now do the session-fixation sweep that we deliberately skipped
    // at the password-only step. Combined with the pending_login
    // consume, any half-finished login state for this member is gone.
    let _ = auth_service.invalidate_all_sessions(member.id).await;
    let _ = pending_login_service.delete_for_member(member.id).await;

    let (_session, token) = match auth_service
        .create_session(member.id, if pending.remember_me { 24 * 30 } else { 24 })
        .await
    {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("Failed to create session after TOTP: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(LoginResponse {
                    success: false,
                    redirect: None,
                    error: Some("Login failed. Please try again.".to_string()),
                }),
            )
                .into_response();
        }
    };

    // Heads-up notification when a recovery code was used: there's now
    // one fewer left, and if the user wasn't the one logging in, they
    // should know. We just log + dispatch an admin alert if recovery
    // codes are running low; emailing the member directly is left as
    // future work.
    if used_recovery {
        let remaining = crate::auth::recovery_codes::remaining_count(&db_pool, member.id)
            .await
            .unwrap_or(0);
        tracing::info!(
            "Member {} logged in via recovery code; {} codes remaining",
            member.id,
            remaining,
        );
    }

    auth_log::ok(
        "auth.totp",
        Some(member.id),
        Some(ip),
        None,
        Some(if used_recovery {
            "recovery_code"
        } else {
            "totp"
        }),
    );

    let max_age_secs = if pending.remember_me {
        60 * 60 * 24 * 30
    } else {
        60 * 60 * 24
    };
    let secure_attr = if settings.server.cookies_are_secure() {
        "; Secure"
    } else {
        ""
    };
    let session_cookie_value = format!(
        "session={}; HttpOnly; SameSite=Lax; Path=/; Max-Age={}{}",
        token, max_age_secs, secure_attr,
    );
    let clear_pending = crate::auth::pending_login::create_clear_cookie();

    use crate::domain::MemberStatus;
    let default_destination = if member.status == MemberStatus::Expired {
        "/portal/restore".to_string()
    } else {
        "/portal/dashboard".to_string()
    };
    let redirect_url = payload
        .redirect_url
        .filter(|u| allowed_destination(u))
        .unwrap_or(default_destination);

    let mut headers = HeaderMap::new();
    if let Ok(v) = session_cookie_value.parse() {
        headers.append(header::SET_COOKIE, v);
    }
    if let Ok(v) = clear_pending.to_string().parse() {
        headers.append(header::SET_COOKIE, v);
    }
    if let Ok(v) = redirect_url.parse() {
        headers.insert("HX-Redirect", v);
    }

    (
        StatusCode::OK,
        headers,
        Json(LoginResponse {
            success: true,
            redirect: Some(redirect_url),
            error: None,
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Regression: the login form posts the "Remember me" checkbox via
    // json-enc as the string "on". When `remember_me` was `Option<bool>`,
    // Axum's `Json` extractor rejected the whole body, so login failed
    // whenever the box was checked. It must now deserialize, with
    // `is_some()` distinguishing checked from unchecked.
    #[test]
    fn login_request_accepts_checkbox_on_string() {
        let checked: LoginRequest =
            serde_json::from_str(r#"{"username":"u","password":"p","remember_me":"on"}"#)
                .expect("checkbox 'on' must deserialize");
        assert!(checked.remember_me.is_some());

        let unchecked: LoginRequest = serde_json::from_str(r#"{"username":"u","password":"p"}"#)
            .expect("absent checkbox must deserialize via serde(default)");
        assert!(unchecked.remember_me.is_none());
    }
}
