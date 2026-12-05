use std::sync::Arc;

use anyhow::Context;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use axum_extra::extract::CookieJar;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::{
    api::state::{self, LoginLimiter, StepUpFactor},
    auth::{self, AuthService, PendingLoginService, TotpService},
    config::Settings,
    error::{AppError, Result},
    service::audit_service::AuditService,
    util::auth_log,
};

#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct LoginResponse {
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct TotpRequiredResponse {
    pub message: String,
    pub pending_token: String,
}

#[derive(Debug, Deserialize)]
pub struct LoginTotpRequest {
    /// 6-digit TOTP code OR recovery code (XXXX-XXXX-XXXX).
    pub code: String,
    /// Optional override for the cookie-borne pending token. Non-cookie
    /// JSON clients (mobile apps, curl) send this in the body instead.
    pub pending_token: Option<String>,
}

pub async fn login(
    State(auth_service): State<Arc<AuthService>>,
    State(settings): State<Arc<Settings>>,
    State(login_limiter): State<LoginLimiter>,
    State(totp_service): State<Arc<TotpService>>,
    State(pending_login_service): State<Arc<PendingLoginService>>,
    State(db_pool): State<SqlitePool>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(req): Json<LoginRequest>,
) -> Result<Response> {
    let ip = state::client_ip(&headers, settings.server.trust_forwarded_for());
    // This surface is reachable from the configured CORS origins by
    // design; any other site's page is refused.
    if !settings.server.accepts_origin(&headers, true) {
        auth_log::denied("auth.login", "cross_origin", None, Some(ip), None, None);
        return Err(AppError::Forbidden);
    }

    // Budget check BEFORE any hashing, so an over-limit attempt costs no
    // Argon2. Read-only: the budget is spent below, and only if
    // verification actually fails.
    if !login_limiter.0.check(ip, &req.email, "auth.login") {
        return Err(AppError::TooManyRequests);
    }

    // The log distinguishes the denial reasons the response deliberately
    // does not. Every `Err` below stays exactly as enumeration-safe as it
    // was; only the log gets more specific.
    let identifier = auth_log::safe_identifier(&req.email);

    // Get password hash from database
    let password_hash = auth::get_password_hash(&db_pool, &req.email).await?;

    // The id rides along with the hash so the `bad_password` denial below
    // can name the member — the member row isn't loaded until after the
    // password verifies, and re-querying for it would add a round-trip to
    // the path whose volume an attacker controls.
    let (member_id, password_hash) = match password_hash {
        Some(pair) => pair,
        None => {
            // User not found — burn Argon2 time to prevent timing-based enumeration.
            auth::AuthService::verify_dummy(&req.password).await;
            login_limiter.0.record_failure(ip, &req.email);
            auth_log::denied(
                "auth.login",
                "unknown_email",
                None,
                Some(ip),
                Some(identifier),
                None,
            );
            return Err(AppError::Unauthorized);
        }
    };

    // Verify password
    if !auth::AuthService::verify_password(&req.password, &password_hash).await? {
        login_limiter.0.record_failure(ip, &req.email);
        auth_log::denied(
            "auth.login",
            "bad_password",
            Some(member_id),
            Some(ip),
            Some(identifier),
            None,
        );
        return Err(AppError::Unauthorized);
    }

    // Get member
    let member = match auth::get_member_by_email(&db_pool, &req.email).await? {
        Some(m) => m,
        None => {
            auth_log::denied(
                "auth.login",
                "unknown_email",
                None,
                Some(ip),
                Some(identifier),
                None,
            );
            return Err(AppError::Unauthorized);
        }
    };

    // Reject login for Pending/Suspended. Expired is allowed through so
    // the member can reach the restoration flow and update payment.
    use crate::domain::MemberStatus;
    match member.status {
        MemberStatus::Active | MemberStatus::Honorary | MemberStatus::Expired => {}
        MemberStatus::Pending | MemberStatus::Suspended => {
            auth_log::denied(
                "auth.login",
                "inactive_status",
                Some(member.id),
                Some(ip),
                Some(identifier),
                None,
            );
            return Err(AppError::Forbidden);
        }
    }

    // 2FA branch: mirror the web handler. A correct password alone must
    // not be a usable login for a TOTP-enrolled member. We also skip the
    // session-invalidation sweep and defer it to /auth/login/totp — doing
    // it here would let an attacker who guessed the password log the
    // victim out at will, a DoS vector that 2FA otherwise prevents.
    // Fail closed: a transient failure of the enrollment query must NOT
    // skip the 2FA branch. Surface as 500 instead so an attacker can't
    // race a DB blip into a password-only session.
    let totp_enabled = totp_service
        .is_enabled(member.id)
        .await
        .context("failed to query TOTP enrollment status")
        .map_err(|e| AppError::Internal(format!("{e:#}")))?;
    if totp_enabled {
        // First factor passed but this is not yet a login — the outcome
        // of interest is that we handed off to /auth/login/totp.
        auth_log::ok(
            "auth.login",
            Some(member.id),
            Some(ip),
            None,
            Some("2fa_required"),
        );
        // The submitted identifier rides along so /auth/login/totp
        // spends the same account budget this attempt would have.
        let pending_token = pending_login_service
            .create(member.id, false, &req.email)
            .await?;
        let pending_cookie = crate::auth::pending_login::create_cookie(
            &pending_token,
            settings.server.cookies_are_secure(),
        );
        let jar = jar.add(pending_cookie);
        return Ok((
            StatusCode::ACCEPTED,
            jar,
            Json(TotpRequiredResponse {
                message: "2fa_required".to_string(),
                pending_token,
            }),
        )
            .into_response());
    }

    // Invalidate pre-existing sessions to prevent session fixation.
    let _ = auth_service.invalidate_all_sessions(member.id).await;

    // Create session (returns both session and token)
    let (_session, token) = auth_service.create_session(member.id, 24).await?;

    // Create cookie with the actual token. The Secure flag tracks whether
    // the deployment is TLS-terminated; see ServerConfig::cookies_are_secure.
    let cookie = auth_service.create_session_cookie(&token, settings.server.cookies_are_secure());

    auth_log::ok("auth.login", Some(member.id), Some(ip), None, None);

    Ok((
        jar.add(cookie),
        Json(LoginResponse {
            message: "Login successful".to_string(),
        }),
    )
        .into_response())
}

/// Second-factor endpoint for the JSON login flow. The client must
/// present the `pending_login` token that `/auth/login` minted —
/// either as the `pending_login` cookie or, for non-cookie JSON
/// callers, in the request body. On a valid TOTP code (or one-shot
/// recovery code) the handler consumes the pending row, performs the
/// session-fixation sweep deferred from `/auth/login`, and issues a
/// fresh session cookie.
#[allow(clippy::too_many_arguments)]
pub async fn login_totp(
    State(auth_service): State<Arc<AuthService>>,
    State(settings): State<Arc<Settings>>,
    State(login_limiter): State<LoginLimiter>,
    State(totp_service): State<Arc<TotpService>>,
    State(pending_login_service): State<Arc<PendingLoginService>>,
    State(db_pool): State<SqlitePool>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(req): Json<LoginTotpRequest>,
) -> Result<Response> {
    // The account budget is checked below, once the pending login names
    // the member — the second factor carries no identifier of its own.
    let ip = state::client_ip(&headers, settings.server.trust_forwarded_for());
    if !settings.server.accepts_origin(&headers, true) {
        auth_log::denied("auth.totp", "cross_origin", None, Some(ip), None, None);
        return Err(AppError::Forbidden);
    }

    let token = jar
        .get(crate::auth::pending_login::COOKIE_NAME)
        .map(|c| c.value().to_string())
        .or_else(|| req.pending_token.clone());

    let token = match token {
        Some(t) if !t.is_empty() => t,
        _ => {
            auth_log::denied(
                "auth.totp",
                "totp_expired_pending",
                None,
                Some(ip),
                None,
                Some("no_pending_token"),
            );
            let jar = jar.add(crate::auth::pending_login::create_clear_cookie());
            return Ok((
                StatusCode::UNAUTHORIZED,
                jar,
                Json(serde_json::json!({
                    "error": "Unauthorized",
                })),
            )
                .into_response());
        }
    };

    let pending = match pending_login_service.find(&token).await? {
        Some(p) => p,
        None => {
            // The pending_login row is gone: aged out, already consumed,
            // or never existed. All three read the same from here.
            auth_log::denied(
                "auth.totp",
                "totp_expired_pending",
                None,
                Some(ip),
                None,
                None,
            );
            let jar = jar.add(crate::auth::pending_login::create_clear_cookie());
            return Ok((
                StatusCode::UNAUTHORIZED,
                jar,
                Json(serde_json::json!({
                    "error": "Unauthorized",
                })),
            )
                .into_response());
        }
    };

    let member = {
        use crate::repository::{MemberRepository, SqliteMemberRepository};
        let repo = SqliteMemberRepository::new(db_pool.clone());
        match repo.find_by_id(pending.member_id).await? {
            Some(m) => m,
            None => {
                auth_log::denied(
                    "auth.totp",
                    "unknown_member",
                    Some(pending.member_id),
                    Some(ip),
                    None,
                    None,
                );
                return Err(AppError::Unauthorized);
            }
        }
    };

    // Second-factor failures spend the SAME account budget /auth/login
    // spends, keyed on the account under attack rather than on whatever
    // address the attacker is using: switching surfaces buys no fresh
    // allowance for brute-forcing the 6-digit code space. Checked before
    // the code is verified, like the first factor.
    //
    // Keyed on the identifier the first factor was SUBMITTED with, which
    // the pending login carries — the budget is keyed as submitted so
    // spending it can't reveal which accounts exist.
    // (The email is the fallback only for rows minted before that column.)
    //
    // On top of it, the member's own second-factor budget — see the
    // same check in `web::templates::auth::login_totp_handler`.
    let budget_key = pending.identifier.as_deref().unwrap_or(&member.email);
    if !login_limiter.0.check(ip, budget_key, "auth.totp")
        || !login_limiter
            .0
            .check_member(ip, member.id, StepUpFactor::SecondFactor, "auth.totp")
    {
        return Err(AppError::TooManyRequests);
    }

    // Try TOTP first; if that fails, try the recovery-code path. Their
    // formats don't overlap (6 digits vs hyphenated alphanumeric), so a
    // valid submission only ever satisfies one branch. On total failure
    // we deliberately leave the pending row in place so the client may
    // retry until expiry (the pending TTL is the per-attempt budget).
    let totp_ok = totp_service
        .verify_for_member(member.id, &req.code, &member.email)
        .await
        .unwrap_or(false);
    let used_recovery = if totp_ok {
        false
    } else {
        crate::auth::recovery_codes::try_consume(&db_pool, member.id, &req.code)
            .await
            .unwrap_or(false)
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
        return Err(AppError::Unauthorized);
    }

    // Atomically consume the pending row so a parallel retry can't issue
    // a second session. Belt-and-suspenders: also wipe any other pending
    // rows for this member.
    let consumed = pending_login_service.consume(&token).await?;
    if consumed.is_none() {
        // Lost a race with another window or with expiry — make the
        // client retry from /auth/login.
        auth_log::denied(
            "auth.totp",
            "totp_expired_pending",
            Some(member.id),
            Some(ip),
            None,
            Some("consume_race"),
        );
        let jar = jar.add(crate::auth::pending_login::create_clear_cookie());
        return Ok((
            StatusCode::UNAUTHORIZED,
            jar,
            Json(serde_json::json!({
                "error": "Unauthorized",
            })),
        )
            .into_response());
    }
    let _ = pending_login_service.delete_for_member(member.id).await;

    // Session-fixation sweep deferred from the password-only step.
    let _ = auth_service.invalidate_all_sessions(member.id).await;

    let (_session, session_token) = auth_service.create_session(member.id, 24).await?;

    let session_cookie =
        auth_service.create_session_cookie(&session_token, settings.server.cookies_are_secure());
    let clear_pending = crate::auth::pending_login::create_clear_cookie();

    if used_recovery {
        let remaining = crate::auth::recovery_codes::remaining_count(&db_pool, member.id)
            .await
            .unwrap_or(0);
        tracing::info!(
            "Member {} logged in via recovery code (JSON); {} codes remaining",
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

    let jar = jar.add(session_cookie).add(clear_pending);
    Ok((
        jar,
        Json(LoginResponse {
            message: "Login successful".to_string(),
        }),
    )
        .into_response())
}

/// CSRF is enforced at the application root by
/// `csrf_protect_unless_exempt`, so this handler runs only after a
/// valid token has been seen. We don't re-validate here.
pub async fn logout(
    State(auth_service): State<Arc<AuthService>>,
    State(csrf_service): State<Arc<auth::CsrfService>>,
    State(audit_service): State<Arc<AuditService>>,
    State(settings): State<Arc<Settings>>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<(CookieJar, StatusCode)> {
    let ip = state::client_ip(&headers, settings.server.trust_forwarded_for());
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

    let jar = jar.add(auth::AuthService::create_logout_cookie());

    Ok((jar, StatusCode::NO_CONTENT))
}
