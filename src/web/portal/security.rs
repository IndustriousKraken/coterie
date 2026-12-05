//! Member-facing 2FA (TOTP) management page. Available to every
//! logged-in member; admin promotion is independent of TOTP enrollment.
//!
//! The flow is deliberately split into HTMX fragments rather than full
//! page reloads — the page renders the QR + recovery codes once, into
//! a `<div id="totp-section">` that the buttons replace as they go.
//! Form posts return HTML fragments (not JSON) so HTMX can swap them
//! in directly.

use std::sync::Arc;

use askama::Template;
use axum::{
    extract::{Query, State},
    response::{Html, IntoResponse, Response},
    Extension,
};
use axum_extra::extract::CookieJar;
use serde::Deserialize;
use sqlx::SqlitePool;
use uuid::Uuid;

use super::{is_admin, MemberInfo};
use crate::{
    api::{
        middleware::auth::{CurrentUser, SessionInfo},
        state::{CredentialLimiter, LoginLimiter, StepUpFactor},
    },
    auth::{totp::EnrollmentOutcome, AuthService, CsrfService, TotpService},
    config::Settings,
    service::{
        audit_service::AuditService, membership_type_service::MembershipTypeService,
        settings_service::SettingsService,
    },
    web::templates::{BaseContext, HtmlTemplate},
};

#[derive(Template)]
#[template(path = "portal/security.html")]
pub struct SecurityTemplate {
    pub base: BaseContext,
    pub member: MemberInfo,
    pub totp_enabled: bool,
    pub recovery_codes_remaining: usize,
    /// True when the admin-mandatory toggle is on AND this user is an
    /// unenrolled admin — drives the "you must enroll" banner. Page
    /// is reachable in this state because `/portal/profile/security`
    /// is in the active-only routes (not gated by admin enforcement).
    pub admin_must_enroll: bool,
}

#[derive(Debug, Deserialize)]
pub struct SecurityQuery {
    /// Set to "admin_totp_required" by `require_admin_redirect` when
    /// the toggle bounced an admin here. We surface a friendly banner
    /// on top of the standard buttons.
    pub reason: Option<String>,
}

#[derive(Template)]
#[template(path = "portal/security_enroll_qr.html")]
pub struct EnrollQrTemplate {
    pub csrf_token: String,
    pub secret_base32: String,
    pub qr_svg: String,
    pub error: Option<String>,
}

#[derive(Template)]
#[template(path = "portal/security_recovery_codes.html")]
pub struct RecoveryCodesTemplate {
    pub codes: Vec<String>,
    /// Headline copy varies between "you just enabled 2FA" and "you
    /// regenerated your codes". Caller passes the right one.
    pub heading: String,
    pub subheading: String,
}

pub async fn security_page(
    State(totp_service): State<Arc<TotpService>>,
    State(settings_service): State<Arc<SettingsService>>,
    State(membership_type_service): State<Arc<MembershipTypeService>>,
    State(csrf_service): State<Arc<CsrfService>>,
    State(db_pool): State<SqlitePool>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
    Query(query): Query<SecurityQuery>,
) -> impl IntoResponse {
    let totp_enabled = totp_service
        .is_enabled(current_user.member.id)
        .await
        .unwrap_or(false);

    let remaining = if totp_enabled {
        crate::auth::recovery_codes::remaining_count(&db_pool, current_user.member.id)
            .await
            .unwrap_or(0)
    } else {
        0
    };

    // Banner conditions: admin, no TOTP, and either the toggle is on
    // OR the user just got bounced here (?reason=admin_totp_required).
    // Showing the banner ALSO when the toggle is on (not only after a
    // bounce) means an admin who navigates here directly can see why
    // they're being asked to enroll.
    let enforce = settings_service
        .get_setting("auth.require_totp_for_admins")
        .await
        .ok()
        .map(|s| s.value == "true")
        .unwrap_or(false);
    let bounced = query.reason.as_deref() == Some("admin_totp_required");
    let admin_must_enroll = is_admin(&current_user.member) && !totp_enabled && (enforce || bounced);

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

    HtmlTemplate(SecurityTemplate {
        base: BaseContext::for_member(&csrf_service, &current_user, &session_info).await,
        member: member_info,
        totp_enabled,
        recovery_codes_remaining: remaining,
        admin_must_enroll,
    })
}

// --------------------------------------------------------------------
// Enroll: POST /portal/profile/security/totp/enroll/start
// Requires the current password: a session on its own must not be able
// to attach an authenticator to the account.
// Returns the QR + a confirmation form. Nothing is written to the
// member row yet — the secret waits in the TOTP service, bound to this
// session, and is only saved once a valid code is entered.
// --------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct EnrollStartRequest {
    #[serde(default)]
    pub current_password: String,
}

#[allow(clippy::too_many_arguments)]
pub async fn enroll_start(
    State(totp_service): State<Arc<TotpService>>,
    State(csrf_service): State<Arc<CsrfService>>,
    State(db_pool): State<SqlitePool>,
    State(settings): State<Arc<Settings>>,
    State(login_limiter): State<LoginLimiter>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
    headers: axum::http::HeaderMap,
    axum::Form(form): axum::Form<EnrollStartRequest>,
) -> Response {
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());
    // Refuse if already enrolled — nothing UX-coherent to do, and we'd
    // overwrite the existing secret. Re-enrollment goes via disable
    // → enroll deliberately.
    let already = totp_service
        .is_enabled(current_user.member.id)
        .await
        .unwrap_or(false);
    if already {
        return already_enabled_html();
    }

    if !login_limiter.0.check_member(
        ip,
        current_user.member.id,
        StepUpFactor::Password,
        "auth.totp_enrolled",
    ) {
        return too_many_attempts_html();
    }
    if !current_password_matches(&db_pool, &current_user, &form.current_password).await {
        login_limiter
            .0
            .record_member_failure(current_user.member.id, StepUpFactor::Password);
        crate::util::auth_log::denied(
            "auth.totp_enrolled",
            "bad_password",
            Some(current_user.member.id),
            Some(ip),
            None,
            Some("current_password"),
        );
        return error_html("Current password is incorrect. Reload the page to try again.");
    }

    let init = match totp_service.begin_enrollment_for_session(
        &session_info.session_id,
        current_user.member.id,
        &current_user.member.email,
    ) {
        Ok(i) => i,
        Err(e) => {
            tracing::error!("begin_enrollment failed: {}", e);
            return Html(
                r#"<div class="p-3 bg-red-50 text-red-800 rounded-md text-sm">
                    Couldn't start enrollment. Please try again.
                </div>"#
                    .to_string(),
            )
            .into_response();
        }
    };

    let csrf_token = csrf_service
        .generate_token(&session_info.session_id)
        .await
        .unwrap_or_else(|_| String::new());

    HtmlTemplate(EnrollQrTemplate {
        csrf_token,
        secret_base32: init.secret_base32,
        qr_svg: init.qr_svg,
        error: None,
    })
    .into_response()
}

// --------------------------------------------------------------------
// Enroll confirm: POST /portal/profile/security/totp/enroll/confirm
// Verifies the code against the secret this session was issued by
// enroll/start, persists, and returns a fragment showing the
// freshly-generated recovery codes.
// --------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct EnrollConfirmRequest {
    pub code: String,
    #[allow(dead_code)]
    pub csrf_token: String,
}

// Granular extractors per D1: TOTP verify, CSRF re-mint, audit, the pool
// for recovery-code issuance, and settings + headers for the caller IP on
// the `auth.totp_enrolled` event.
#[allow(clippy::too_many_arguments)]
pub async fn enroll_confirm(
    State(totp_service): State<Arc<TotpService>>,
    State(csrf_service): State<Arc<CsrfService>>,
    State(audit_service): State<Arc<AuditService>>,
    State(db_pool): State<SqlitePool>,
    State(settings): State<Arc<Settings>>,
    State(auth_service): State<Arc<AuthService>>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
    headers: axum::http::HeaderMap,
    jar: CookieJar,
    axum::Form(form): axum::Form<EnrollConfirmRequest>,
) -> Response {
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());
    let outcome = match totp_service
        .confirm_enrollment_for_session(
            &session_info.session_id,
            current_user.member.id,
            &form.code,
            &current_user.member.email,
        )
        .await
    {
        Ok(outcome) => outcome,
        Err(e) => {
            tracing::error!("confirm_enrollment failed: {}", e);
            return error_html("Couldn't verify code. Please try again.");
        }
    };

    let denied = |reason: &str| {
        crate::util::auth_log::denied(
            "auth.totp_enrolled",
            reason,
            Some(current_user.member.id),
            Some(ip),
            None,
            None,
        );
    };
    match outcome {
        EnrollmentOutcome::Enrolled => {}
        EnrollmentOutcome::AlreadyEnabled => {
            denied("already_enabled");
            return already_enabled_html();
        }
        EnrollmentOutcome::NotStarted => {
            denied("no_pending_enrollment");
            return error_html("This setup has expired. Reload the page and start again.");
        }
        EnrollmentOutcome::WrongCode { secret_base32 } => {
            denied("totp_invalid");
            let csrf_token = csrf_service
                .generate_token(&session_info.session_id)
                .await
                .unwrap_or_else(|_| String::new());
            // Re-render the enroll form with an error so the user can
            // retry without losing the secret they already scanned.
            return HtmlTemplate(EnrollQrTemplate {
                csrf_token,
                secret_base32,
                qr_svg: String::new(), // QR isn't needed on retry — secret unchanged
                error: Some("Code didn't match — try the next one your app shows.".to_string()),
            })
            .into_response();
        }
    }

    // Code accepted. Issue recovery codes (this is the ONLY time the
    // user sees them) and render the codes-display fragment.
    let codes =
        match crate::auth::recovery_codes::issue_for_member(&db_pool, current_user.member.id).await
        {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("issue_for_member failed: {}", e);
                // Roll back enrollment so we don't leave the member in a
                // half-state with no recovery codes — they'd be locked out
                // if their authenticator app got wiped.
                let _ = totp_service.disable(current_user.member.id).await;
                return error_html("Couldn't finalize 2FA setup. Please try again.");
            }
        };

    audit_service
        .log(
            Some(current_user.member.id),
            "totp_enroll",
            "member",
            &current_user.member.id.to_string(),
            None,
            None,
            Some(&ip.to_string()),
        )
        .await;
    crate::util::auth_log::ok(
        "auth.totp_enrolled",
        Some(current_user.member.id),
        Some(ip),
        None,
        None,
    );

    let jar = reissue_sessions(&auth_service, &settings, current_user.member.id, jar).await;

    (
        jar,
        HtmlTemplate(RecoveryCodesTemplate {
            codes,
            heading: "Two-factor authentication enabled".to_string(),
            subheading: "Save these recovery codes somewhere safe. Each works exactly once \
             if you ever lose access to your authenticator app. Coterie can't \
             show them again."
                .to_string(),
        }),
    )
        .into_response()
}

// --------------------------------------------------------------------
// Disable: POST /portal/profile/security/totp/disable
// Requires a current TOTP code (or recovery code). On success, clears
// the secret + recovery codes + any pending_login rows.
// --------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct DisableRequest {
    pub code: String,
    #[allow(dead_code)]
    pub csrf_token: String,
}

#[allow(clippy::too_many_arguments)]
pub async fn disable(
    State(totp_service): State<Arc<TotpService>>,
    State(audit_service): State<Arc<AuditService>>,
    State(db_pool): State<SqlitePool>,
    State(settings): State<Arc<Settings>>,
    State(auth_service): State<Arc<AuthService>>,
    State(login_limiter): State<LoginLimiter>,
    Extension(current_user): Extension<CurrentUser>,
    headers: axum::http::HeaderMap,
    jar: CookieJar,
    axum::Form(form): axum::Form<DisableRequest>,
) -> Response {
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());
    match second_factor_step_up(
        &totp_service,
        &db_pool,
        &login_limiter.0,
        ip,
        &current_user,
        &form.code,
        "auth.totp_disabled",
    )
    .await
    {
        StepUp::Passed => {}
        StepUp::Limited => return too_many_attempts_html(),
        StepUp::Failed => return error_html("Code didn't match. 2FA is still enabled."),
    }

    if let Err(e) = totp_service.disable(current_user.member.id).await {
        tracing::error!("totp disable failed: {}", e);
        crate::util::auth_log::denied(
            "auth.totp_disabled",
            "disable_failed",
            Some(current_user.member.id),
            Some(ip),
            None,
            None,
        );
        return error_html("Couldn't disable 2FA. Please try again.");
    }

    audit_service
        .log(
            Some(current_user.member.id),
            "totp_disable",
            "member",
            &current_user.member.id.to_string(),
            None,
            None,
            Some(&ip.to_string()),
        )
        .await;
    // Second-factor protection just came off the account. An operator
    // reviewing a compromise needs to see this and when it happened.
    crate::util::auth_log::ok(
        "auth.totp_disabled",
        Some(current_user.member.id),
        Some(ip),
        None,
        None,
    );

    let jar = reissue_sessions(&auth_service, &settings, current_user.member.id, jar).await;

    // Tell HTMX to reload the page so the buttons / status flip back.
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("HX-Refresh", "true".parse().unwrap());
    (axum::http::StatusCode::OK, jar, headers, "").into_response()
}

// --------------------------------------------------------------------
// Regenerate recovery codes: POST /portal/profile/security/totp/recovery-codes/regenerate
// Same authentication as disable. Wipes + reissues. Old codes are
// useless from this point on.
// --------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct RegenerateRequest {
    pub code: String,
    #[allow(dead_code)]
    pub csrf_token: String,
}

pub async fn regenerate_recovery_codes(
    State(totp_service): State<Arc<TotpService>>,
    State(audit_service): State<Arc<AuditService>>,
    State(db_pool): State<SqlitePool>,
    State(settings): State<Arc<Settings>>,
    State(login_limiter): State<LoginLimiter>,
    Extension(current_user): Extension<CurrentUser>,
    headers: axum::http::HeaderMap,
    axum::Form(form): axum::Form<RegenerateRequest>,
) -> Response {
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());

    // Must already be enrolled — regenerate is meaningless otherwise.
    let enabled = totp_service
        .is_enabled(current_user.member.id)
        .await
        .unwrap_or(false);
    if !enabled {
        return error_html("Two-factor authentication isn't enabled.");
    }

    match second_factor_step_up(
        &totp_service,
        &db_pool,
        &login_limiter.0,
        ip,
        &current_user,
        &form.code,
        "auth.recovery_codes_regenerated",
    )
    .await
    {
        StepUp::Passed => {}
        StepUp::Limited => return too_many_attempts_html(),
        StepUp::Failed => {
            return error_html("Code didn't match. Recovery codes were not regenerated.")
        }
    }

    let codes =
        match crate::auth::recovery_codes::issue_for_member(&db_pool, current_user.member.id).await
        {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("issue_for_member (regenerate) failed: {}", e);
                return error_html("Couldn't generate new codes. Please try again.");
            }
        };

    audit_service
        .log(
            Some(current_user.member.id),
            "totp_recovery_regenerate",
            "member",
            &current_user.member.id.to_string(),
            None,
            None,
            Some(&ip.to_string()),
        )
        .await;
    crate::util::auth_log::ok(
        "auth.recovery_codes_regenerated",
        Some(current_user.member.id),
        Some(ip),
        None,
        None,
    );

    HtmlTemplate(RecoveryCodesTemplate {
        codes,
        heading: "New recovery codes generated".to_string(),
        subheading: "Your old codes no longer work. Save these somewhere safe — \
             each works exactly once."
            .to_string(),
    })
    .into_response()
}

enum StepUp {
    Passed,
    Failed,
    Limited,
}

/// The step-up `disable` and `regenerate` share: a current TOTP code or
/// an unused recovery code, within the member's second-factor budget.
/// A session alone is what these endpoints exist to distrust, so the
/// budget is the member's, not the session's or the address's.
async fn second_factor_step_up(
    totp_service: &TotpService,
    db_pool: &SqlitePool,
    limiter: &CredentialLimiter,
    ip: std::net::IpAddr,
    current_user: &CurrentUser,
    code: &str,
    event: &str,
) -> StepUp {
    let member = &current_user.member;
    if !limiter.check_member(ip, member.id, StepUpFactor::SecondFactor, event) {
        return StepUp::Limited;
    }
    let totp_ok = totp_service
        .verify_for_member(member.id, code, &member.email)
        .await
        .unwrap_or(false);
    let passed = totp_ok
        || crate::auth::recovery_codes::try_consume(db_pool, member.id, code)
            .await
            .unwrap_or(false);
    if passed {
        return StepUp::Passed;
    }
    limiter.record_member_failure(member.id, StepUpFactor::SecondFactor);
    crate::util::auth_log::denied(event, "totp_invalid", Some(member.id), Some(ip), None, None);
    StepUp::Failed
}

fn too_many_attempts_html() -> Response {
    error_html("Too many attempts. Please try again later.")
}

async fn current_password_matches(
    db_pool: &SqlitePool,
    current_user: &CurrentUser,
    submitted: &str,
) -> bool {
    let hash = crate::auth::get_password_hash(db_pool, &current_user.member.email)
        .await
        .ok()
        .flatten()
        .map(|(_, hash)| hash);
    match hash {
        Some(hash) => AuthService::verify_password(submitted, &hash)
            .await
            .unwrap_or(false),
        None => false,
    }
}

/// End every session the member has and hand the caller a fresh one, so
/// a change to the second factor also evicts whoever else holds a
/// session. Same pattern, and same failure handling, as
/// `profile::update_password`: the change already happened, so a
/// failure here is logged rather than reported as the change failing.
async fn reissue_sessions(
    auth_service: &AuthService,
    settings: &Settings,
    member_id: Uuid,
    jar: CookieJar,
) -> CookieJar {
    if let Err(e) = auth_service.invalidate_all_sessions(member_id).await {
        tracing::error!(
            "2FA change for member {} succeeded but session invalidation FAILED — \
             stale sessions may still be valid: {}",
            member_id,
            e
        );
    }
    match auth_service.create_session(member_id, 24).await {
        Ok((_session, token)) => jar
            .add(auth_service.create_session_cookie(&token, settings.server.cookies_are_secure())),
        Err(e) => {
            tracing::error!(
                "2FA change for member {} succeeded but re-issuing the caller's \
                 session FAILED — caller will need to log in again: {}",
                member_id,
                e
            );
            jar
        }
    }
}

fn already_enabled_html() -> Response {
    Html(
        r#"<div class="p-3 bg-yellow-50 text-yellow-800 rounded-md text-sm">
                Two-factor authentication is already enabled.
            </div>"#
            .to_string(),
    )
    .into_response()
}

fn error_html(msg: &str) -> Response {
    Html(format!(
        r#"<div class="p-3 bg-red-50 text-red-800 rounded-md text-sm">{}</div>"#,
        crate::web::escape_html(msg),
    ))
    .into_response()
}
