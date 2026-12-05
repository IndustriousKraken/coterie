//! Email channel for AdminAlert events. Sends each alert to the admin
//! recipients resolved by the notification policy, alongside whatever
//! the Discord integration does. Rationale for a second channel: the
//! most common reason we'd dispatch an AdminAlert (Stripe webhook
//! signature failure, billing job crash, etc.) is also the kind of
//! incident where Discord might be unreachable.
//!
//! This integration is a no-op when:
//!   - the event isn't an AdminAlert
//!   - the alert's kind has its email toggle off
//!   - nobody resolves as a recipient (logged as a warning — an alert
//!     with no audience is a misconfiguration, not a quiet day)
//!
//! All failures are logged but never bubble up — like every other
//! integration handler, we don't want a notification path to fail an
//! upstream admin action.

use async_trait::async_trait;
use futures_util::future::join_all;
use std::sync::Arc;

use crate::{
    domain::{NotificationChannel, NotificationKind, NotificationTone},
    email::{
        self,
        templates::{AdminAlertHtml, AdminAlertText},
        EmailSender,
    },
    error::Result,
    integrations::{Integration, IntegrationEvent},
    repository::MemberRepository,
    service::{
        notification_service::policy::{self, AdminRecipients},
        settings_service::SettingsService,
    },
};

/// What happened to one admin email: who it was meant for, and which of
/// those sends succeeded.
#[derive(Debug, Clone)]
pub struct EmailDelivery {
    pub recipients: AdminRecipients,
    pub sent: Vec<String>,
    pub failed: Vec<(String, String)>,
}

pub struct AdminAlertEmailIntegration {
    settings: Arc<SettingsService>,
    member_repo: Arc<dyn MemberRepository>,
    sender: Arc<dyn EmailSender>,
    base_url: String,
}

impl AdminAlertEmailIntegration {
    pub fn new(
        settings: Arc<SettingsService>,
        member_repo: Arc<dyn MemberRepository>,
        sender: Arc<dyn EmailSender>,
        base_url: String,
    ) -> Self {
        Self {
            settings,
            member_repo,
            sender,
            base_url,
        }
    }

    /// Send one admin email to everyone the policy resolves for `kind`
    /// (`None` = the test button: every possible admin recipient), one
    /// message per address so recipients never see each other, and
    /// report the outcome. Does not consult the kind's toggle — that is
    /// `handle_event`'s job, and the test button deliberately bypasses
    /// it.
    pub async fn deliver(
        &self,
        kind: Option<NotificationKind>,
        tone: NotificationTone,
        subject: &str,
        body: &str,
    ) -> EmailDelivery {
        let recipients =
            policy::admin_email_recipients(&self.settings, self.member_repo.as_ref(), kind).await;
        let mut delivery = EmailDelivery {
            recipients,
            sent: Vec::new(),
            failed: Vec::new(),
        };
        if delivery.recipients.addresses.is_empty() {
            tracing::warn!(
                "Admin notification '{}' has no email recipients (mode: {}) — nobody was emailed",
                subject,
                delivery.recipients.mode.as_wire(),
            );
            return delivery;
        }

        let org_name = self.settings.org_name().await;
        let (heading, email_subject) = match tone {
            NotificationTone::Alert => (
                "Admin alert",
                format!("[{}] Admin alert: {}", org_name, subject),
            ),
            NotificationTone::Info => ("Admin notification", format!("[{}] {}", org_name, subject)),
        };
        let manage_url = format!(
            "{}/portal/admin/settings/notifications",
            self.base_url.trim_end_matches('/')
        );
        let html = AdminAlertHtml {
            org_name: &org_name,
            heading,
            subject,
            body,
            manage_url: &manage_url,
        };
        let text = AdminAlertText {
            org_name: &org_name,
            heading,
            subject,
            body,
            manage_url: &manage_url,
        };

        let mut messages = Vec::with_capacity(delivery.recipients.addresses.len());
        for to in &delivery.recipients.addresses {
            match email::message_from_templates(to.clone(), email_subject.clone(), &html, &text) {
                Ok(message) => messages.push(message),
                Err(e) => {
                    tracing::error!("AdminAlertEmail template render failed: {}", e);
                    delivery.failed.push((to.clone(), e.to_string()));
                }
            }
        }

        let results = join_all(messages.iter().map(|m| self.sender.send(m))).await;
        for (message, result) in messages.into_iter().zip(results) {
            match result {
                Ok(()) => delivery.sent.push(message.to),
                Err(e) => {
                    tracing::error!("AdminAlertEmail send to {} failed: {}", message.to, e);
                    delivery.failed.push((message.to, e.to_string()));
                }
            }
        }
        delivery
    }
}

#[async_trait]
impl Integration for AdminAlertEmailIntegration {
    fn name(&self) -> &str {
        "AdminAlertEmail"
    }

    fn is_enabled(&self) -> bool {
        // Always registered. Toggles and recipients are re-read per
        // event, since admins can change them after startup.
        true
    }

    async fn health_check(&self) -> Result<()> {
        // Nothing to probe — the email sender's own configuration is
        // verified by the email-settings test button.
        Ok(())
    }

    async fn handle_event(&self, event: &IntegrationEvent) -> Result<()> {
        let IntegrationEvent::AdminAlert {
            kind,
            subject,
            body,
        } = event
        else {
            return Ok(());
        };
        if !policy::channel_enabled(&self.settings, *kind, NotificationChannel::Email).await {
            tracing::debug!("AdminAlertEmail skipped: {} is off for email", kind.key());
            return Ok(());
        }
        self.deliver(Some(*kind), kind.info().tone, subject, body)
            .await;
        Ok(())
    }
}
