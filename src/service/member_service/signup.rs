//! The mail a public signup causes.
//!
//! `POST /public/signup` answers the same whether or not the address
//! already has an account, so the difference has to reach the person
//! some other way: by mail, to the address itself. Both messages here
//! are queued on the background worker rather than sent inline, so the
//! request takes the same time whichever one it caused, and a slow or
//! failing mail server cannot hold up or fail a signup.

use std::time::Duration;

use crate::{
    auth,
    domain::Member,
    email::{
        self,
        templates::{SignupAttemptHtml, SignupAttemptText, VerifyHtml, VerifyText},
        EmailSender,
    },
    error::Result,
    service::settings_service::SettingsService,
};

use super::MemberService;

/// Notices one address is sent per [`NOTICE_WINDOW`]. Anyone can cause
/// one by typing the address into the signup form, so a member is told
/// once and not again for a while.
pub(super) const NOTICES_PER_ADDRESS: usize = 1;
pub(super) const NOTICE_WINDOW: Duration = Duration::from_secs(60 * 60);

impl MemberService {
    /// Queue the email-verification message for a member who has just
    /// signed up, or who is retrying a signup they never verified.
    /// Issues a fresh 24-hour token. Best-effort: a failure is logged,
    /// and an admin can resend from the member's page.
    pub fn queue_verification_email(&self, member: &Member) {
        let db_pool = self.db_pool.clone();
        let settings_service = self.settings_service.clone();
        let email_sender = self.email_sender.clone();
        let base_url = self.base_url.clone();
        let member = member.clone();
        self.integration_manager
            .run_in_background("signup verification email", async move {
                let sent = send_verification_email(
                    &db_pool,
                    &settings_service,
                    email_sender.as_ref(),
                    &base_url,
                    &member,
                )
                .await;
                if let Err(e) = sent {
                    tracing::error!(
                        "Signup verification email failed for member {}: {}",
                        member.id,
                        e
                    );
                }
            });
    }

    /// Tell `member` that someone tried to sign up with their address,
    /// with links to sign in and to reset their password.
    ///
    /// At most [`NOTICES_PER_ADDRESS`] per address per [`NOTICE_WINDOW`];
    /// beyond that this does nothing. The message is built from the
    /// stored account only, never from the signup request.
    pub fn notify_signup_attempt(&self, member: &Member) {
        if !self.signup_notice_budget.admit(&member.email) {
            return;
        }
        let settings_service = self.settings_service.clone();
        let email_sender = self.email_sender.clone();
        let base_url = self.base_url.clone();
        let member = member.clone();
        self.integration_manager
            .run_in_background("signup attempt notice", async move {
                let sent = send_signup_attempt_notice(
                    &settings_service,
                    email_sender.as_ref(),
                    &base_url,
                    &member,
                )
                .await;
                if let Err(e) = sent {
                    tracing::error!(
                        "Signup attempt notice failed for member {}: {}",
                        member.id,
                        e
                    );
                }
            });
    }
}

async fn org_name(settings_service: &SettingsService) -> String {
    settings_service
        .get_value("org.name")
        .await
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Coterie".to_string())
}

async fn send_verification_email(
    db_pool: &sqlx::SqlitePool,
    settings_service: &SettingsService,
    email_sender: &dyn EmailSender,
    base_url: &str,
    member: &Member,
) -> Result<()> {
    let created = auth::email_tokens::create_verification_token(
        db_pool,
        member.id,
        chrono::Duration::hours(24),
    )
    .await?;

    let verify_url = format!(
        "{}/verify?token={}",
        base_url.trim_end_matches('/'),
        created.token,
    );
    let org_name = org_name(settings_service).await;
    let html = VerifyHtml {
        full_name: &member.full_name,
        org_name: &org_name,
        verify_url: &verify_url,
    };
    let text = VerifyText {
        full_name: &member.full_name,
        org_name: &org_name,
        verify_url: &verify_url,
    };
    let message = email::message_from_templates(
        member.email.clone(),
        format!("Verify your email for {}", org_name),
        &html,
        &text,
    )?;
    email_sender.send(&message).await
}

async fn send_signup_attempt_notice(
    settings_service: &SettingsService,
    email_sender: &dyn EmailSender,
    base_url: &str,
    member: &Member,
) -> Result<()> {
    let base_url = base_url.trim_end_matches('/');
    let login_url = format!("{base_url}/login");
    let reset_url = format!("{base_url}/forgot-password");
    let org_name = org_name(settings_service).await;
    let html = SignupAttemptHtml {
        full_name: &member.full_name,
        org_name: &org_name,
        login_url: &login_url,
        reset_url: &reset_url,
    };
    let text = SignupAttemptText {
        full_name: &member.full_name,
        org_name: &org_name,
        login_url: &login_url,
        reset_url: &reset_url,
    };
    let message = email::message_from_templates(
        member.email.clone(),
        format!("Someone tried to sign up for {} with your email", org_name),
        &html,
        &text,
    )?;
    email_sender.send(&message).await
}
