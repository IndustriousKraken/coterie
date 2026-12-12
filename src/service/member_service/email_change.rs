//! Changing the email address on an account.
//!
//! Two doors, one change:
//!
//! - A member asks for a new address from their profile. Nothing moves
//!   until they open the link mailed to the new address while signed in,
//!   which is what shows the address is theirs.
//! - An administrator sets a new address from the member's page. It
//!   takes effect at once, unverified, and the member is mailed a link
//!   to verify it.
//!
//! Either way the old address is told, every link issued for it stops
//! working, and Stripe's copy of the address follows.

use std::{net::IpAddr, time::Duration};

use uuid::Uuid;

use crate::{
    auth::{self, email_change::PendingEmailChange},
    domain::{notification::notification_keys, Member},
    email::{
        self,
        templates::{
            EmailChangeConfirmHtml, EmailChangeConfirmText, EmailChangedHtml, EmailChangedText,
        },
    },
    error::{AppError, Result},
    service::notification_service::policy::{is_placeholder, parse_address},
};

use super::MemberService;

/// Requests one member may make per [`REQUEST_WINDOW`].
pub(super) const REQUESTS_PER_MEMBER: usize = 5;
/// Confirmation links one address is sent per [`REQUEST_WINDOW`], whoever
/// asked: the address has not been shown to belong to the asker.
pub(super) const LINKS_PER_ADDRESS: usize = 3;
pub(super) const REQUEST_WINDOW: Duration = Duration::from_secs(60 * 60);

/// The address as it will be stored, or why it cannot be. The bounds are
/// the ones `POST /public/signup` applies to the same column.
fn normalized(raw: &str) -> Result<String> {
    let address = raw.trim();
    let well_formed = address.contains('@')
        && address.len() <= 254
        && !address.chars().any(|c| c.is_control() || c.is_whitespace())
        && parse_address(address).is_ok();
    if !well_formed {
        return Err(AppError::BadRequest(
            "Enter a valid email address".to_string(),
        ));
    }
    Ok(address.to_string())
}

/// What an administrator's edit of a member's address did.
pub enum AdminEmailChange {
    /// The address submitted is the one already on the account.
    Unchanged,
    /// Only the letter case changed: same mailbox, no mail sent.
    Recased,
    /// The account moved to a new address, which was mailed a link to
    /// verify it; the old address was told.
    Moved,
}

impl MemberService {
    /// A member asks to move their account to `new_email`.
    ///
    /// Records the request and mails a confirmation link to the new
    /// address. The answer is the same whether or not another account
    /// already holds that address: the request is recorded either way,
    /// and only the mail is withheld, so a member cannot use this to
    /// find out who else is registered.
    ///
    /// The caller has already checked the member's password.
    pub async fn request_email_change(
        &self,
        member: &Member,
        new_email: &str,
        ip: Option<IpAddr>,
    ) -> Result<()> {
        let new_email = normalized(new_email)?;
        if new_email.eq_ignore_ascii_case(&member.email) {
            return Err(AppError::BadRequest(
                "That is already your email address".to_string(),
            ));
        }
        if !self
            .email_change_member_budget
            .admit(&member.id.to_string())
        {
            return Err(AppError::TooManyRequests);
        }

        let created = auth::email_change::create(&self.db_pool, member.id, &new_email).await?;
        let in_use = self.member_repo.find_by_email(&new_email).await?.is_some();
        let ip_text = ip.map(|ip| ip.to_string());
        self.audit_service
            .log(
                Some(member.id),
                "request_email_change",
                "member",
                &member.id.to_string(),
                Some(&member.email),
                Some(&new_email),
                ip_text.as_deref(),
            )
            .await;

        if in_use {
            crate::util::auth_log::denied(
                "auth.email_change_requested",
                "address_in_use",
                Some(member.id),
                ip,
                None,
                None,
            );
            return Ok(());
        }
        crate::util::auth_log::ok(
            "auth.email_change_requested",
            Some(member.id),
            ip,
            None,
            None,
        );
        if !self.email_change_address_budget.admit(&new_email) {
            tracing::warn!(
                "Email change link for member {} not mailed: the address has had {} in the last hour",
                member.id,
                LINKS_PER_ADDRESS
            );
            return Ok(());
        }
        let confirm_url = format!(
            "{}/portal/profile?email_change={}",
            self.base_url.trim_end_matches('/'),
            created.token,
        );
        self.queue_email_change_confirmation(member, new_email, confirm_url, false);
        Ok(())
    }

    /// The member's request that is still waiting to be confirmed.
    pub async fn pending_email_change(&self, member_id: Uuid) -> Option<PendingEmailChange> {
        auth::email_change::pending_for_member(&self.db_pool, member_id)
            .await
            .unwrap_or_else(|e| {
                tracing::error!("Pending email change lookup failed for {member_id}: {e}");
                None
            })
    }

    /// What `token` would change the member's address to, if it is
    /// theirs and still usable. Reads only.
    pub async fn email_change_for_token(
        &self,
        member_id: Uuid,
        token: &str,
    ) -> Option<PendingEmailChange> {
        auth::email_change::find_live(&self.db_pool, token, member_id)
            .await
            .unwrap_or_else(|e| {
                tracing::error!("Email change token lookup failed for {member_id}: {e}");
                None
            })
    }

    /// The signed-in member confirms the link mailed to their new
    /// address. Uses the link up, moves the account to the address it
    /// was mailed to, and marks that address verified.
    ///
    /// `BadRequest` when the link is unknown, expired, already used or
    /// another member's; `Conflict` when the address was taken by
    /// another account after the request was made.
    pub async fn confirm_email_change(
        &self,
        member: &Member,
        token: &str,
        ip: Option<IpAddr>,
    ) -> Result<Member> {
        let Some(new_email) = auth::email_change::consume(&self.db_pool, token, member.id).await?
        else {
            crate::util::auth_log::denied(
                "auth.email_changed",
                "bad_token",
                Some(member.id),
                ip,
                None,
                None,
            );
            return Err(AppError::BadRequest(
                "This link is invalid, has expired, or has already been used".to_string(),
            ));
        };
        self.apply_email_change(member, &new_email, true, member.id, ip)
            .await
    }

    /// An administrator sets a member's email address. Takes effect at
    /// once; the new address starts unverified and is mailed a link to
    /// verify it. A change of letter case alone keeps the address's
    /// verification and sends no mail.
    ///
    /// `shown` is the address the administrator was looking at when they
    /// typed the new one. If the account has moved since — the member
    /// confirmed their own change, or another administrator saved — the
    /// edit is refused with `Conflict` rather than applied over it.
    pub async fn admin_change_email(
        &self,
        actor_id: Uuid,
        member_id: Uuid,
        shown: &str,
        new_email: &str,
        ip: Option<IpAddr>,
    ) -> Result<AdminEmailChange> {
        let member = self
            .member_repo
            .find_by_id(member_id)
            .await?
            .ok_or_else(|| AppError::NotFound("Member not found".to_string()))?;
        if new_email.trim() == member.email {
            return Ok(AdminEmailChange::Unchanged);
        }
        if shown != member.email {
            return Err(AppError::Conflict(format!(
                "This member's address has changed to {} since this page was loaded. \
                 Reload the page before changing it",
                member.email
            )));
        }
        let new_email = normalized(new_email)?;
        let same_mailbox = new_email.eq_ignore_ascii_case(&member.email);
        let verified = same_mailbox && member.email_verified();
        let changed = self
            .apply_email_change(&member, &new_email, verified, actor_id, ip)
            .await?;
        if same_mailbox {
            return Ok(AdminEmailChange::Recased);
        }
        // An ordinary verification link: the address is already the
        // account's, and opening the link marks it verified. The change
        // has been made by now, so a failure here is logged and left to
        // "Resend verification email" on the member's page.
        match auth::email_tokens::create_verification_token(
            &self.db_pool,
            changed.id,
            chrono::Duration::hours(24),
        )
        .await
        {
            Ok(created) => {
                let verify_url = format!(
                    "{}/verify?token={}",
                    self.base_url.trim_end_matches('/'),
                    created.token,
                );
                self.queue_email_change_confirmation(
                    &changed,
                    changed.email.clone(),
                    verify_url,
                    true,
                );
            }
            Err(e) => tracing::error!(
                "Email changed for member {} but no verification link could be issued: {e}",
                changed.id
            ),
        }
        Ok(AdminEmailChange::Moved)
    }

    /// The change itself and everything that follows from it. `actor_id`
    /// is the member for their own change and the administrator for one
    /// made on a member's behalf.
    async fn apply_email_change(
        &self,
        old: &Member,
        new_email: &str,
        verified: bool,
        actor_id: Uuid,
        ip: Option<IpAddr>,
    ) -> Result<Member> {
        self.member_repo
            .change_email(old.id, new_email, verified)
            .await?;

        let ip_text = ip.map(|ip| ip.to_string());
        self.audit_service
            .log(
                Some(actor_id),
                "change_email",
                "member",
                &old.id.to_string(),
                Some(&old.email),
                Some(new_email),
                ip_text.as_deref(),
            )
            .await;
        crate::util::auth_log::ok("auth.email_changed", Some(old.id), ip, None, None);

        // The change is committed. Nothing after this point may report
        // it as failed, and the notice to the old address must not hang
        // on a later step succeeding.
        let mut new = old.clone();
        new.email = new_email.to_string();
        if !new.email.eq_ignore_ascii_case(&old.email) {
            self.queue_email_changed_notice(old, actor_id != old.id);
            self.queue_stripe_email_update(&new);
        }
        match self.dispatch_member_updated(old.id, old.clone()).await {
            Ok(fresh) => Ok(fresh),
            Err(e) => {
                tracing::error!(
                    "Email changed for member {} but the update event was not sent: {e}",
                    old.id
                );
                Ok(new)
            }
        }
    }

    fn queue_stripe_email_update(&self, member: &Member) {
        let Some(customer_id) = member.stripe_customer_id.clone() else {
            return;
        };
        let stripe_handle = self.stripe_handle.clone();
        let email = member.email.clone();
        let member_id = member.id;
        self.integration_manager
            .run_in_background("stripe customer email", async move {
                let Some(client) = stripe_handle.current().client.clone() else {
                    return;
                };
                if let Err(e) = client.update_customer_email(&customer_id, &email).await {
                    tracing::error!(
                        "Email changed for member {member_id} but Stripe customer \
                         {customer_id} still has the old address: {e}"
                    );
                }
            });
    }

    fn queue_email_change_confirmation(
        &self,
        member: &Member,
        to: String,
        confirm_url: String,
        by_admin: bool,
    ) {
        let settings_service = self.settings_service.clone();
        let email_sender = self.email_sender.clone();
        let full_name = member.full_name.clone();
        let member_id = member.id;
        self.integration_manager
            .run_in_background("email change confirmation", async move {
                let org_name = settings_service.org_name().await;
                let html = EmailChangeConfirmHtml {
                    full_name: &full_name,
                    org_name: &org_name,
                    confirm_url: &confirm_url,
                    by_admin,
                };
                let text = EmailChangeConfirmText {
                    full_name: &full_name,
                    org_name: &org_name,
                    confirm_url: &confirm_url,
                    by_admin,
                };
                let sent = match email::message_from_templates(
                    to,
                    format!("Confirm your new email address for {org_name}"),
                    &html,
                    &text,
                ) {
                    Ok(message) => email_sender.send(&message).await,
                    Err(e) => Err(e),
                };
                if let Err(e) = sent {
                    tracing::error!("Email change confirmation failed for member {member_id}: {e}");
                }
            });
    }

    /// Tells the old address. The notice does not name the new one: the
    /// old mailbox may by now be read by someone else, which is often
    /// why the address is being changed.
    fn queue_email_changed_notice(&self, old: &Member, by_admin: bool) {
        let settings_service = self.settings_service.clone();
        let email_sender = self.email_sender.clone();
        let old = old.clone();
        self.integration_manager
            .run_in_background("email changed notice", async move {
                let org_name = settings_service.org_name().await;
                let contact_email = settings_service
                    .get_value(notification_keys::ORG_CONTACT_EMAIL)
                    .await
                    .ok()
                    .and_then(|raw| parse_address(&raw).ok())
                    .filter(|address| !is_placeholder(address));
                let html = EmailChangedHtml {
                    full_name: &old.full_name,
                    org_name: &org_name,
                    contact_email: contact_email.as_deref(),
                    by_admin,
                };
                let text = EmailChangedText {
                    full_name: &old.full_name,
                    org_name: &org_name,
                    contact_email: contact_email.as_deref(),
                    by_admin,
                };
                let sent = match email::message_from_templates(
                    old.email.clone(),
                    format!("Your email address for {org_name} was changed"),
                    &html,
                    &text,
                ) {
                    Ok(message) => email_sender.send(&message).await,
                    Err(e) => Err(e),
                };
                if let Err(e) = sent {
                    tracing::error!("Email changed notice failed for member {}: {e}", old.id);
                }
            });
    }
}
