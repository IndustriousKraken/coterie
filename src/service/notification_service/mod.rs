//! Notifications: the settings behind the notification page, and the
//! two ways a service sends one.
//!
//! - [`NotificationService::notify_admins`] — an admin notification of
//!   a registered [`NotificationKind`], fanned out to email and Discord
//!   by the integrations, which apply the per-kind toggles and resolve
//!   recipients (see [`policy`]).
//! - [`NotificationService::email_member`] — an email to one member,
//!   gated on that kind's toggle.
//!
//! Both return immediately and deliver on the `IntegrationManager`'s
//! background worker. A notification is a consequence of something that
//! already happened: it must not make the person who did it wait on
//! SMTP or Discord's retry backoff, and its failure must not undo or
//! fail their action. Nothing here returns an error to a dispatch site
//! for that reason.

pub mod policy;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use uuid::Uuid;

use crate::{
    domain::{
        notification_keys, AdminEmailMode, ChannelRule, NotificationChannel, NotificationKind,
        NotificationTone,
    },
    email::{EmailMessage, EmailSender},
    error::AppError,
    integrations::{
        admin_alert_email::{AdminAlertEmailIntegration, EmailDelivery},
        discord::{DiscordDelivery, DiscordIntegration},
        IntegrationEvent, IntegrationManager,
    },
    repository::MemberRepository,
    service::{audit_service::AuditService, settings_service::SettingsService},
};

use policy::AdminRecipients;

/// Bounds for the two reminder lead times editable on the page. The
/// dues bound matches the clamp `send_dues_reminders` already applies.
pub const DUES_REMINDER_DAYS_RANGE: std::ops::RangeInclusive<i64> = 1..=90;
pub const EVENT_REMINDER_HOURS_RANGE: std::ops::RangeInclusive<i64> = 1..=336;

const DEFAULT_DUES_REMINDER_DAYS: i64 = 7;
const DEFAULT_EVENT_REMINDER_HOURS: i64 = 24;

/// One switch on the settings page.
pub type Toggle = (NotificationKind, NotificationChannel);

/// The stored notification settings, typed.
#[derive(Debug, Clone)]
pub struct NotificationConfig {
    pub admin_email_mode: AdminEmailMode,
    pub admin_email_custom: String,
    /// The toggles that are on.
    pub enabled: HashSet<Toggle>,
    pub dues_reminder_days: i64,
    pub event_reminder_hours: i64,
}

/// What the settings form submitted, before validation. Free-text
/// fields stay as the strings that were typed so a rejected save can
/// show them back unchanged.
#[derive(Debug, Clone)]
pub struct NotificationConfigInput {
    pub admin_email_mode: String,
    pub admin_email_custom: String,
    pub enabled: HashSet<Toggle>,
    pub dues_reminder_days: String,
    pub event_reminder_hours: String,
}

#[derive(Debug)]
pub enum SaveError {
    /// The input was refused; nothing was written. One message per
    /// problem.
    Invalid(Vec<String>),
    Failed(AppError),
}

/// Per-channel outcome of the "send test notification" button.
#[derive(Debug, Clone)]
pub struct TestReport {
    pub email: EmailDelivery,
    pub discord: DiscordDelivery,
    /// False when email is in `log` mode: a "sent" message was written
    /// to the server log, not delivered.
    pub email_configured: bool,
}

impl TestReport {
    /// Whether email worked, and one line saying who it went to or why
    /// it went to no one.
    pub fn email_line(&self) -> (bool, String) {
        let email = &self.email;
        let failures = email
            .failed
            .iter()
            .map(|(to, error)| format!("{} ({})", to, error))
            .collect::<Vec<_>>()
            .join("; ");
        if email.recipients.addresses.is_empty() {
            let why = match email.recipients.mode {
                AdminEmailMode::AllAdmins => {
                    "no admin has a verified email address and the organization contact \
                     email is not usable"
                }
                AdminEmailMode::ContactEmail => "the organization contact email is not usable",
                AdminEmailMode::Custom => "the address list is empty",
            };
            return (
                false,
                format!(
                    "Email: not sent. No one will receive admin emails: {}.",
                    why
                ),
            );
        }
        if email.sent.is_empty() {
            return (false, format!("Email: failed for {}.", failures));
        }
        let mut line = format!("Email: sent to {}.", email.sent.join(", "));
        if !failures.is_empty() {
            line.push_str(&format!(" Failed for {}.", failures));
        }
        if !self.email_configured {
            line.push_str(
                " Email is in log mode, so this was written to the server log and not delivered.",
            );
        }
        (failures.is_empty(), line)
    }

    /// Whether Discord worked, and one line saying so or why not.
    pub fn discord_line(&self) -> (bool, String) {
        match &self.discord {
            DiscordDelivery::Sent => (
                true,
                "Discord: posted to the admin alerts channel.".to_string(),
            ),
            DiscordDelivery::NotConfigured(reason) => {
                (false, format!("Discord: not sent, because {}.", reason))
            }
            DiscordDelivery::Failed(error) => (false, format!("Discord: failed. {}", error)),
        }
    }

    /// What went wrong, or `None` if the test reached everything that is
    /// set up. Discord not being configured is a choice, not a failure.
    fn failure(&self) -> Option<String> {
        let (email_ok, email_line) = self.email_line();
        let mut problems = Vec::new();
        if !email_ok {
            problems.push(email_line);
        }
        if let DiscordDelivery::Failed(_) = self.discord {
            problems.push(self.discord_line().1);
        }
        (!problems.is_empty()).then(|| problems.join(" "))
    }
}

/// The stored outcome of the most recent test, for the status card.
#[derive(Debug, Clone, Default)]
pub struct LastTest {
    /// ISO 8601; empty if no test has been sent.
    pub at: String,
    pub ok: bool,
    pub error: String,
}

pub struct NotificationService {
    settings: Arc<SettingsService>,
    member_repo: Arc<dyn MemberRepository>,
    integration_manager: Arc<IntegrationManager>,
    email_sender: Arc<dyn EmailSender>,
    audit_service: Arc<AuditService>,
    admin_email: AdminAlertEmailIntegration,
    discord: DiscordIntegration,
    base_url: String,
}

impl NotificationService {
    pub fn new(
        settings: Arc<SettingsService>,
        member_repo: Arc<dyn MemberRepository>,
        integration_manager: Arc<IntegrationManager>,
        email_sender: Arc<dyn EmailSender>,
        audit_service: Arc<AuditService>,
        base_url: String,
    ) -> Self {
        let admin_email = AdminAlertEmailIntegration::new(
            settings.clone(),
            member_repo.clone(),
            email_sender.clone(),
            base_url.clone(),
        );
        let discord = DiscordIntegration::new(settings.clone(), base_url.clone());
        Self {
            settings,
            member_repo,
            integration_manager,
            email_sender,
            audit_service,
            admin_email,
            discord,
            base_url,
        }
    }

    // --- Sending ---------------------------------------------------------

    /// Notify admins of `kind`, in the background. `subject` and `body`
    /// are plain text; see `IntegrationEvent::AdminAlert`.
    pub fn notify_admins(&self, kind: NotificationKind, subject: String, body: String) {
        self.integration_manager
            .enqueue(IntegrationEvent::AdminAlert {
                kind,
                subject,
                body,
            });
    }

    /// Email one member, in the background, unless `kind` is switched
    /// off. A failed send is logged and goes no further.
    pub async fn email_member(&self, kind: NotificationKind, message: EmailMessage) {
        if !policy::channel_enabled(&self.settings, kind, NotificationChannel::Email).await {
            return;
        }
        let sender = self.email_sender.clone();
        self.integration_manager
            .run_in_background("member notification email", async move {
                if let Err(e) = sender.send(&message).await {
                    tracing::error!(
                        "Couldn't send {} email to {}: {}",
                        kind.key(),
                        message.to,
                        e
                    );
                }
            });
    }

    pub async fn org_name(&self) -> String {
        self.settings.org_name().await
    }

    /// Absolute URL for a path on this instance, built the way every
    /// other outgoing email builds its links.
    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url.trim_end_matches('/'), path)
    }

    // --- Settings page ---------------------------------------------------

    pub async fn load_config(&self) -> NotificationConfig {
        let stored = self
            .settings
            .get_values_with_prefix(notification_keys::PREFIX)
            .await
            .unwrap_or_default();

        let mut enabled = HashSet::new();
        for toggle in all_toggles() {
            let (kind, channel) = toggle;
            let ChannelRule::Toggle { default_on } = kind.rule(channel) else {
                continue;
            };
            let on = kind
                .setting_key(channel)
                .and_then(|key| stored.get(&key))
                .and_then(|value| value.parse().ok())
                .unwrap_or(default_on);
            if on {
                enabled.insert(toggle);
            }
        }

        NotificationConfig {
            admin_email_mode: stored
                .get(notification_keys::ADMIN_EMAIL_MODE)
                .and_then(|v| AdminEmailMode::from_wire(v))
                .unwrap_or(AdminEmailMode::AllAdmins),
            admin_email_custom: stored
                .get(notification_keys::ADMIN_EMAIL_CUSTOM)
                .cloned()
                .unwrap_or_default(),
            enabled,
            dues_reminder_days: self
                .settings
                .get_number(notification_keys::DUES_REMINDER_DAYS)
                .await
                .unwrap_or(DEFAULT_DUES_REMINDER_DAYS),
            event_reminder_hours: self
                .settings
                .get_number(notification_keys::EVENT_REMINDER_HOURS)
                .await
                .unwrap_or(DEFAULT_EVENT_REMINDER_HOURS),
        }
    }

    /// Validate and store the settings form, all or nothing, and audit
    /// what changed. Returns whether anything did.
    pub async fn save_config(
        &self,
        actor_id: Uuid,
        input: NotificationConfigInput,
    ) -> Result<bool, SaveError> {
        let desired = validate(&input).map_err(SaveError::Invalid)?;

        let mut current = self
            .settings
            .get_values_with_prefix(notification_keys::PREFIX)
            .await
            .map_err(SaveError::Failed)?;
        for key in [
            notification_keys::DUES_REMINDER_DAYS,
            notification_keys::EVENT_REMINDER_HOURS,
        ] {
            let value = self
                .settings
                .get_value(key)
                .await
                .map_err(SaveError::Failed)?;
            current.insert(key.to_string(), value);
        }

        let mut changes: Vec<(String, String)> = desired
            .into_iter()
            .filter(|(key, value)| current.get(key) != Some(value))
            .collect();
        if changes.is_empty() {
            return Ok(false);
        }
        changes.sort();

        self.settings
            .set_values_atomic(&changes, actor_id)
            .await
            .map_err(SaveError::Failed)?;

        let before = changes
            .iter()
            .map(|(key, _)| {
                let old = current.get(key).map(String::as_str).unwrap_or("");
                format!("{}={}", key, old)
            })
            .collect::<Vec<_>>()
            .join("; ");
        let after = changes
            .iter()
            .map(|(key, value)| format!("{}={}", key, value))
            .collect::<Vec<_>>()
            .join("; ");
        self.audit_service
            .log(
                Some(actor_id),
                "update_notification_settings",
                "settings",
                "notifications",
                Some(&before),
                Some(&after),
                None,
            )
            .await;
        Ok(true)
    }

    /// Who would receive an admin notification email right now.
    pub async fn admin_recipients(&self) -> AdminRecipients {
        policy::admin_email_recipients(&self.settings, self.member_repo.as_ref(), None).await
    }

    /// Why admin notifications cannot reach Discord, or `None` if they
    /// can.
    pub async fn discord_gap(&self) -> Option<&'static str> {
        self.discord.admin_alerts_status().await
    }

    /// The organization contact address as stored, for display.
    pub async fn contact_email(&self) -> String {
        self.settings
            .get_value(notification_keys::ORG_CONTACT_EMAIL)
            .await
            .unwrap_or_default()
    }

    /// Send a clearly-labelled test through the real recipient
    /// resolution and both channels, waiting for the outcome so it can
    /// be shown. Per-kind toggles are deliberately not consulted: the
    /// test answers "can a notification reach us", not "is one enabled".
    pub async fn send_test(&self, actor_id: Uuid) -> TestReport {
        let org_name = self.org_name().await;
        let subject = "Test notification".to_string();
        let body = format!(
            "This is a test of {}'s admin notifications, sent from the notification \
             settings page. Nothing happened and nothing needs doing.",
            org_name
        );
        let (email, discord) = tokio::join!(
            self.admin_email
                .deliver(None, NotificationTone::Info, &subject, &body),
            self.discord
                .send_admin_alert(NotificationTone::Info, &subject, &body),
        );
        self.audit_service
            .log(
                Some(actor_id),
                "send_test_notification",
                "settings",
                "notifications",
                None,
                Some(&format!(
                    "email: {} sent, {} failed; discord: {}",
                    email.sent.len(),
                    email.failed.len(),
                    match &discord {
                        DiscordDelivery::Sent => "sent",
                        DiscordDelivery::NotConfigured(_) => "not configured",
                        DiscordDelivery::Failed(_) => "failed",
                    }
                )),
                None,
            )
            .await;
        let report = TestReport {
            email,
            discord,
            email_configured: self.settings.is_email_configured().await,
        };
        let failure = report.failure();
        let outcome = [
            (
                notification_keys::LAST_TEST_AT.to_string(),
                chrono::Utc::now().to_rfc3339(),
            ),
            (
                notification_keys::LAST_TEST_OK.to_string(),
                failure.is_none().to_string(),
            ),
            (
                notification_keys::LAST_TEST_ERROR.to_string(),
                failure.unwrap_or_default(),
            ),
        ];
        if let Err(e) = self.settings.set_values_atomic(&outcome, actor_id).await {
            tracing::warn!("Couldn't record the test notification outcome: {}", e);
        }
        report
    }

    pub async fn last_test(&self) -> LastTest {
        let stored = self
            .settings
            .get_values_with_prefix("notifications.last_test_")
            .await
            .unwrap_or_default();
        let text = |key: &str| stored.get(key).cloned().unwrap_or_default();
        LastTest {
            at: text(notification_keys::LAST_TEST_AT),
            ok: text(notification_keys::LAST_TEST_OK) == "true",
            error: text(notification_keys::LAST_TEST_ERROR),
        }
    }
}

/// Every (kind, channel) pair that has a switch, in registry order.
pub fn all_toggles() -> impl Iterator<Item = Toggle> {
    NotificationKind::ALL.into_iter().flat_map(|kind| {
        NotificationChannel::ALL
            .into_iter()
            .filter(move |channel| matches!(kind.rule(*channel), ChannelRule::Toggle { .. }))
            .map(move |channel| (kind, channel))
    })
}

fn parse_bounded(
    raw: &str,
    range: &std::ops::RangeInclusive<i64>,
    what: &str,
    unit: &str,
) -> Result<i64, String> {
    match raw.trim().parse::<i64>() {
        Ok(n) if range.contains(&n) => Ok(n),
        _ => Err(format!(
            "{} must be a whole number of {} between {} and {}.",
            what,
            unit,
            range.start(),
            range.end()
        )),
    }
}

/// Check the whole form and produce the complete key → value set to
/// store, or every problem found.
fn validate(input: &NotificationConfigInput) -> Result<HashMap<String, String>, Vec<String>> {
    let mut errors = Vec::new();
    let mut values = HashMap::new();

    let mode = AdminEmailMode::from_wire(&input.admin_email_mode);
    if mode.is_none() {
        errors.push("Choose who receives admin notification emails.".to_string());
    }

    match policy::parse_address_list(&input.admin_email_custom) {
        Ok(addresses) => {
            if mode == Some(AdminEmailMode::Custom) && addresses.is_empty() {
                errors.push(
                    "Enter at least one address, or choose a different recipient option."
                        .to_string(),
                );
            }
            values.insert(
                notification_keys::ADMIN_EMAIL_CUSTOM.to_string(),
                addresses.join(", "),
            );
        }
        Err(problems) => errors.extend(
            problems
                .into_iter()
                .map(|p| format!("Recipient addresses: {}.", p.trim_end_matches('.'))),
        ),
    }

    match parse_bounded(
        &input.dues_reminder_days,
        &DUES_REMINDER_DAYS_RANGE,
        "Dues reminder lead time",
        "days",
    ) {
        Ok(n) => {
            values.insert(
                notification_keys::DUES_REMINDER_DAYS.to_string(),
                n.to_string(),
            );
        }
        Err(e) => errors.push(e),
    }
    match parse_bounded(
        &input.event_reminder_hours,
        &EVENT_REMINDER_HOURS_RANGE,
        "Event reminder lead time",
        "hours",
    ) {
        Ok(n) => {
            values.insert(
                notification_keys::EVENT_REMINDER_HOURS.to_string(),
                n.to_string(),
            );
        }
        Err(e) => errors.push(e),
    }

    if !errors.is_empty() {
        return Err(errors);
    }
    if let Some(mode) = mode {
        values.insert(
            notification_keys::ADMIN_EMAIL_MODE.to_string(),
            mode.as_wire().to_string(),
        );
    }
    for toggle in all_toggles() {
        if let Some(key) = toggle.0.setting_key(toggle.1) {
            values.insert(key, input.enabled.contains(&toggle).to_string());
        }
    }
    Ok(values)
}
