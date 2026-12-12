use std::sync::Arc;

use askama::Template;
use axum::{
    extract::{Query, State},
    response::{IntoResponse, Response},
    Extension,
};
use axum_extra::extract::CookieJar;
use serde::Deserialize;
use sqlx::SqlitePool;

use super::MemberInfo;
use crate::{
    api::{
        middleware::auth::{CurrentUser, SessionInfo},
        state::{LoginLimiter, StepUpFactor},
    },
    auth::{AuthService, CsrfService},
    config::Settings,
    error::AppError,
    repository::MemberRepository,
    service::{
        audit_service::AuditService, member_service::MemberService,
        membership_type_service::MembershipTypeService,
    },
    web::templates::{filters, BaseContext, HtmlTemplate},
};

#[derive(Template)]
#[template(path = "portal/profile.html")]
pub struct ProfileTemplate {
    pub base: BaseContext,
    pub member: MemberInfo,
    /// Member-editable org-defined fields with this member's values;
    /// the card is hidden when none exist.
    pub custom_fields: Vec<crate::web::portal::admin::member_fields::FieldRow>,
    /// The address a confirmation link is waiting at, when the member
    /// has asked to change theirs and not yet confirmed.
    pub pending_email_change: Option<String>,
    /// Set when the page was opened from a confirmation link that can
    /// still be used: the change it would make, for the member to confirm.
    pub email_change_prompt: Option<EmailChangePrompt>,
    /// The page was opened from a confirmation link that cannot be used.
    pub email_change_link_unusable: bool,
}

pub struct EmailChangePrompt {
    pub token: String,
    pub new_email: String,
}

#[derive(Debug, Deserialize)]
pub struct ProfileQuery {
    /// The token from an emailed "confirm your new address" link.
    pub email_change: Option<String>,
}

pub async fn profile_page(
    State(member_service): State<Arc<MemberService>>,
    Query(query): Query<ProfileQuery>,
    State(membership_type_service): State<Arc<MembershipTypeService>>,
    State(member_field_service): State<
        Arc<crate::service::member_field_service::MemberFieldService>,
    >,
    State(csrf_service): State<Arc<CsrfService>>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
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

    let custom_fields = member_field_service
        .fields_for(
            current_user.member.id,
            crate::service::member_field_service::FieldScope::Member,
        )
        .await
        .map(|f| crate::web::portal::admin::member_fields::field_rows_with_values(&f))
        .unwrap_or_default();

    // Opening the link only shows the change; the Confirm button makes
    // it. Mail scanners and link previews fetch URLs.
    let email_change_prompt = match query.email_change.as_deref() {
        Some(token) => member_service
            .email_change_for_token(current_user.member.id, token)
            .await
            .map(|change| EmailChangePrompt {
                token: token.to_string(),
                new_email: change.new_email,
            }),
        None => None,
    };
    let email_change_link_unusable = query.email_change.is_some() && email_change_prompt.is_none();
    let pending_email_change = member_service
        .pending_email_change(current_user.member.id)
        .await
        .map(|pending| pending.new_email);

    let template = ProfileTemplate {
        base: BaseContext::for_member(&csrf_service, &current_user, &session_info).await,
        member: member_info,
        custom_fields,
        pending_email_change,
        email_change_prompt,
        email_change_link_unusable,
    };

    HtmlTemplate(template)
}

#[derive(Debug, Deserialize)]
pub struct UpdateProfileRequest {
    pub full_name: String,
    #[allow(dead_code)]
    pub csrf_token: String,
}

/// Member-side door to `members.full_name`. The other door is the
/// unauthenticated `POST /public/signup` (`src/api/handlers/public.rs`);
/// both write the same column, so the bound here intentionally mirrors
/// signup's 200-character cap and trimmed-value semantics. Change one,
/// change the other — otherwise the two doors drift and the looser one
/// becomes the storage-abuse vector.
pub async fn update_profile(
    State(member_repo): State<Arc<dyn MemberRepository>>,
    Extension(current_user): Extension<CurrentUser>,
    axum::Form(form): axum::Form<UpdateProfileRequest>,
) -> axum::response::Response {
    use crate::domain::UpdateMemberRequest;

    let inline_error = |msg: &str| -> axum::response::Response {
        axum::response::Html(format!(
            "<div class=\"p-4 bg-red-50 text-red-800 rounded-md\">{}</div>",
            crate::web::escape_html(msg)
        ))
        .into_response()
    };

    let full_name = form.full_name.trim();
    if full_name.is_empty() {
        return inline_error("Name is required");
    }
    if full_name.chars().count() > 200 {
        return inline_error("Name is too long (max 200 characters)");
    }

    let update = UpdateMemberRequest {
        full_name: Some(full_name.to_string()),
        ..Default::default()
    };

    match member_repo.update(current_user.member.id, update).await {
        Ok(_) => {
            // Redirect back to profile with success message
            axum::response::Response::builder()
                .status(200)
                .header("HX-Redirect", "/portal/profile")
                .header(
                    "X-Toast",
                    r#"{"message":"Profile updated successfully!","type":"success"}"#,
                )
                .body(axum::body::Body::empty())
                .unwrap()
        }
        Err(e) => {
            let html = format!(
                "<div class=\"p-4 bg-red-50 text-red-800 rounded-md\">Failed to update profile: {}</div>",
                crate::web::escape_html(&e.to_string())
            );
            axum::response::Html(html).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
        routing::post,
        Router,
    };
    use tower::ServiceExt;

    use crate::{
        domain::{CreateMemberRequest, Member},
        repository::SqliteMemberRepository,
    };

    async fn member_and_app() -> (Member, Arc<dyn MemberRepository>, Router) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();

        let member_repo: Arc<dyn MemberRepository> = Arc::new(SqliteMemberRepository::new(pool));
        let member = member_repo
            .create(CreateMemberRequest {
                email: "member@example.com".to_string(),
                username: "member".to_string(),
                full_name: "Original Name".to_string(),
                password: "p4ssword_long_enough".to_string(),
                membership_type_id: None,
                ..Default::default()
            })
            .await
            .unwrap();

        let app = Router::new()
            .route("/portal/profile", post(update_profile))
            .layer(Extension(CurrentUser {
                member: member.clone(),
            }))
            .with_state(member_repo.clone());

        (member, member_repo, app)
    }

    async fn post_full_name(app: Router, full_name: &str) -> (StatusCode, String, Option<String>) {
        let body =
            serde_urlencoded::to_string([("full_name", full_name), ("csrf_token", "t")]).unwrap();
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/portal/profile")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = resp.status();
        let redirect = resp
            .headers()
            .get("HX-Redirect")
            .map(|v| v.to_str().unwrap().to_string());
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap(), redirect)
    }

    #[tokio::test]
    async fn profile_update_rejects_overlong_full_name() {
        let (member, member_repo, app) = member_and_app().await;

        let (_, body, _) = post_full_name(app, &"a".repeat(201)).await;
        assert!(
            body.contains("too long"),
            "expected the inline too-long error fragment, got: {body}"
        );

        let stored = member_repo.find_by_id(member.id).await.unwrap().unwrap();
        assert_eq!(stored.full_name, "Original Name");
    }

    #[tokio::test]
    async fn profile_update_rejects_blank_full_name() {
        let (member, member_repo, app) = member_and_app().await;

        let (_, body, _) = post_full_name(app, "   ").await;
        assert!(
            body.contains("Name is required"),
            "expected the inline required error fragment, got: {body}"
        );

        let stored = member_repo.find_by_id(member.id).await.unwrap().unwrap();
        assert_eq!(stored.full_name, "Original Name");
    }

    #[tokio::test]
    async fn profile_update_trims_and_persists_valid_name() {
        let (member, member_repo, app) = member_and_app().await;

        let (status, _, redirect) = post_full_name(app, "  Ada Lovelace  ").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(redirect.as_deref(), Some("/portal/profile"));

        let stored = member_repo.find_by_id(member.id).await.unwrap().unwrap();
        assert_eq!(stored.full_name, "Ada Lovelace");
    }
}

#[derive(Debug, Deserialize)]
pub struct UpdatePasswordRequest {
    pub current_password: String,
    pub new_password: String,
    pub confirm_password: String,
    #[allow(dead_code)]
    pub csrf_token: String,
}

pub async fn update_password(
    State(db_pool): State<SqlitePool>,
    State(member_repo): State<Arc<dyn MemberRepository>>,
    State(auth_service): State<Arc<AuthService>>,
    State(settings): State<Arc<Settings>>,
    State(audit_service): State<Arc<AuditService>>,
    State(login_limiter): State<LoginLimiter>,
    Extension(current_user): Extension<CurrentUser>,
    headers: axum::http::HeaderMap,
    jar: CookieJar,
    axum::Form(form): axum::Form<UpdatePasswordRequest>,
) -> Response {
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());
    let member_id = current_user.member.id;

    // Validate passwords match
    if form.new_password != form.confirm_password {
        crate::util::auth_log::denied(
            "auth.password_changed",
            "password_mismatch",
            Some(member_id),
            Some(ip),
            None,
            None,
        );
        return axum::response::Html(
            r#"<div class="p-3 bg-red-50 text-red-800 rounded-md text-sm">
                New passwords do not match
            </div>"#
                .to_string(),
        )
        .into_response();
    }

    // Validate password complexity
    if let Err(rule) =
        crate::auth::validate_password_logged(&form.new_password, Some(member_id), Some(ip))
    {
        return axum::response::Html(format!(
            r#"<div class="p-3 bg-red-50 text-red-800 rounded-md text-sm">{}</div>"#,
            crate::web::escape_html(&rule.message())
        ))
        .into_response();
    }

    // Checked before the hash is, so an over-limit attempt costs no
    // Argon2 and learns nothing about the password.
    if !login_limiter.0.check_member(
        ip,
        member_id,
        StepUpFactor::Password,
        "auth.password_changed",
    ) {
        return axum::response::Html(
            r#"<div class="p-3 bg-red-50 text-red-800 rounded-md text-sm">
                Too many attempts. Please try again later.
            </div>"#
                .to_string(),
        )
        .into_response();
    }

    // Verify current password
    let password_hash = crate::auth::get_password_hash(&db_pool, &current_user.member.email)
        .await
        .ok()
        .flatten()
        .map(|(_, hash)| hash);

    let password_valid = if let Some(hash) = password_hash {
        crate::auth::AuthService::verify_password(&form.current_password, &hash)
            .await
            .unwrap_or(false)
    } else {
        false
    };

    if !password_valid {
        login_limiter
            .0
            .record_member_failure(member_id, StepUpFactor::Password);
        crate::util::auth_log::denied(
            "auth.password_changed",
            "bad_password",
            Some(member_id),
            Some(ip),
            None,
            Some("current_password"),
        );
        return axum::response::Html(
            r#"<div class="p-3 bg-red-50 text-red-800 rounded-md text-sm">
                Current password is incorrect
            </div>"#
                .to_string(),
        )
        .into_response();
    }

    // Hash new password and update
    use argon2::password_hash::{rand_core::OsRng, SaltString};
    use argon2::{Argon2, PasswordHasher};

    let salt = SaltString::generate(&mut OsRng);
    let argon2 = Argon2::default();

    let new_hash = match argon2.hash_password(form.new_password.as_bytes(), &salt) {
        Ok(hash) => hash.to_string(),
        Err(_) => {
            return axum::response::Html(
                r#"<div class="p-3 bg-red-50 text-red-800 rounded-md text-sm">
                    Failed to update password
                </div>"#
                    .to_string(),
            )
            .into_response();
        }
    };

    // Update password in database
    if member_repo
        .update_password_hash(current_user.member.id, &new_hash)
        .await
        .is_err()
    {
        return axum::response::Html(
            r#"<div class="p-3 bg-red-50 text-red-800 rounded-md text-sm">
                Failed to update password
            </div>"#
                .to_string(),
        )
        .into_response();
    }

    // Kill every existing session for this member — including the
    // caller's current cookie. If a stolen-cookie scenario was the
    // reason for the password change, this is the action that closes
    // the gap. Mirrors `reset_password_handler` in
    // src/web/templates/reset.rs: log the failure loudly but still
    // report success, because the password DID change.
    if let Err(e) = auth_service
        .invalidate_all_sessions(current_user.member.id)
        .await
    {
        tracing::error!(
            "Password change for member {} succeeded but session invalidation FAILED — \
             stale sessions may still be valid: {}",
            current_user.member.id,
            e
        );
    }

    // Mint a fresh session for the caller so they aren't logged out on
    // the device they just changed their password from.
    let new_jar = match auth_service
        .create_session(current_user.member.id, 24)
        .await
    {
        Ok((_session, token)) => {
            let cookie =
                auth_service.create_session_cookie(&token, settings.server.cookies_are_secure());
            jar.add(cookie)
        }
        Err(e) => {
            tracing::error!(
                "Password change for member {} succeeded but re-issuing the caller's \
                 session FAILED — caller will need to log in again: {}",
                current_user.member.id,
                e
            );
            jar
        }
    };

    audit_service
        .log(
            Some(member_id),
            "password_change",
            "member",
            &member_id.to_string(),
            None,
            Some("via portal"),
            Some(&ip.to_string()),
        )
        .await;
    crate::util::auth_log::ok(
        "auth.password_changed",
        Some(member_id),
        Some(ip),
        None,
        None,
    );

    (
        new_jar,
        axum::response::Html(
            r#"<div class="p-3 bg-green-50 text-green-800 rounded-md text-sm">
                Password updated successfully!
            </div>"#
                .to_string(),
        ),
    )
        .into_response()
}

fn email_change_error(message: &str) -> Response {
    axum::response::Html(format!(
        r#"<div class="p-3 bg-red-50 text-red-800 rounded-md text-sm">{}</div>"#,
        crate::web::escape_html(message)
    ))
    .into_response()
}

/// Back to the profile page, which shows the new state, with a toast —
/// as `update_profile` answers. `toast` is a JSON literal.
fn email_change_ok(toast: &'static str) -> Response {
    Response::builder()
        .status(200)
        .header("HX-Redirect", "/portal/profile")
        .header("X-Toast", toast)
        .body(axum::body::Body::empty())
        .unwrap()
}

#[derive(Debug, Deserialize)]
pub struct RequestEmailChangeForm {
    pub new_email: String,
    pub current_password: String,
    #[allow(dead_code)]
    pub csrf_token: String,
}

/// The member asks to change their email address. Asks for the current
/// password, as changing the password does: the address is where
/// password resets go. Nothing changes here; a link is mailed to the new
/// address and `confirm_email_change` makes the change.
pub async fn request_email_change(
    State(db_pool): State<SqlitePool>,
    State(member_service): State<Arc<MemberService>>,
    State(settings): State<Arc<Settings>>,
    State(login_limiter): State<LoginLimiter>,
    Extension(current_user): Extension<CurrentUser>,
    headers: axum::http::HeaderMap,
    axum::Form(form): axum::Form<RequestEmailChangeForm>,
) -> Response {
    const EVENT: &str = "auth.email_change_requested";
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());
    let member = &current_user.member;

    if !login_limiter
        .0
        .check_member(ip, member.id, StepUpFactor::Password, EVENT)
    {
        return email_change_error("Too many attempts. Please try again later.");
    }
    let password_hash = crate::auth::get_password_hash(&db_pool, &member.email)
        .await
        .ok()
        .flatten()
        .map(|(_, hash)| hash);
    let password_valid = match password_hash {
        Some(hash) => AuthService::verify_password(&form.current_password, &hash)
            .await
            .unwrap_or(false),
        None => false,
    };
    if !password_valid {
        login_limiter
            .0
            .record_member_failure(member.id, StepUpFactor::Password);
        crate::util::auth_log::denied(
            EVENT,
            "bad_password",
            Some(member.id),
            Some(ip),
            None,
            Some("current_password"),
        );
        return email_change_error("Current password is incorrect");
    }

    match member_service
        .request_email_change(member, &form.new_email, Some(ip))
        .await
    {
        Ok(()) => email_change_ok(
            r#"{"message":"Confirmation link sent. Open it to finish the change.","type":"success"}"#,
        ),
        Err(AppError::BadRequest(message)) => email_change_error(&message),
        Err(AppError::TooManyRequests) => {
            email_change_error("Too many requests. Please try again later.")
        }
        Err(e) => {
            tracing::error!("Email change request failed for member {}: {e}", member.id);
            email_change_error("We couldn't start the change. Please try again.")
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ConfirmEmailChangeForm {
    pub token: String,
    #[allow(dead_code)]
    pub csrf_token: String,
}

/// The member confirms the change a mailed link proposed. The link is
/// only good in the session of the member who asked for it.
pub async fn confirm_email_change(
    State(member_service): State<Arc<MemberService>>,
    State(settings): State<Arc<Settings>>,
    Extension(current_user): Extension<CurrentUser>,
    headers: axum::http::HeaderMap,
    axum::Form(form): axum::Form<ConfirmEmailChangeForm>,
) -> Response {
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());
    match member_service
        .confirm_email_change(&current_user.member, &form.token, Some(ip))
        .await
    {
        Ok(_) => email_change_ok(
            r#"{"message":"Your email address has been changed.","type":"success"}"#,
        ),
        Err(AppError::BadRequest(message)) => {
            email_change_error(&format!("{message}. Your email address has not changed."))
        }
        Err(AppError::Conflict(_)) => email_change_error(
            "That address can no longer be used. Your email address has not changed.",
        ),
        Err(e) => {
            tracing::error!(
                "Email change confirmation failed for member {}: {e}",
                current_user.member.id
            );
            email_change_error("We couldn't make the change. Please try again.")
        }
    }
}

/// Member save of their own member-editable custom fields. Locked
/// (non-member-editable) fields are rejected in the service even under
/// a crafted POST.
pub async fn update_custom_fields(
    State(member_field_service): State<
        Arc<crate::service::member_field_service::MemberFieldService>,
    >,
    Extension(current_user): Extension<CurrentUser>,
    axum::Form(form): axum::Form<Vec<(String, String)>>,
) -> axum::response::Response {
    use crate::service::member_field_service::FieldScope;
    use crate::web::portal::admin::member_fields::field_pairs;

    let pairs = field_pairs(&form);
    match member_field_service
        .save_values(
            current_user.member.id,
            current_user.member.id,
            &pairs,
            FieldScope::Member,
        )
        .await
    {
        Ok(()) => axum::response::Response::builder()
            .status(200)
            .header("HX-Redirect", "/portal/profile")
            .header(
                "X-Toast",
                r#"{"message":"Details saved!","type":"success"}"#,
            )
            .body(axum::body::Body::empty())
            .unwrap(),
        Err(e) => {
            let html = format!(
                "<div class=\"p-4 bg-red-50 text-red-800 rounded-md\">Save failed: {}</div>",
                crate::web::escape_html(&e.to_string())
            );
            axum::response::Html(html).into_response()
        }
    }
}
