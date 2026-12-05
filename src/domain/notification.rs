//! The registry of everything Coterie can notify someone about.
//!
//! One enum, one row per kind. The settings page is rendered from
//! [`NotificationKind::ALL`], the per-kind toggles are keyed off
//! [`NotificationKind::key`], and every `IntegrationEvent::AdminAlert`
//! carries its kind — so a new notification cannot exist without a row
//! on the page, and a dispatch site cannot leave its alert unclassified.
//!
//! Adding a kind: add the variant, list it in `ALL`, fill in `info`, and
//! seed its toggle rows in a migration (`SettingsService` can only
//! UPDATE). `tests/notification_registry_test.rs` fails until all four
//! are done.

/// Where a notification is delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotificationChannel {
    Email,
    Discord,
}

impl NotificationChannel {
    pub const ALL: [NotificationChannel; 2] =
        [NotificationChannel::Email, NotificationChannel::Discord];

    pub fn key(self) -> &'static str {
        match self {
            NotificationChannel::Email => "email",
            NotificationChannel::Discord => "discord",
        }
    }
}

/// How a kind behaves on one channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelRule {
    /// Never delivered on this channel.
    NotApplicable,
    /// Delivered unconditionally; shown on the settings page without a
    /// control (verification and reset links must not be switchable).
    AlwaysOn,
    /// Admin-controlled, with this default when the setting is unreadable.
    Toggle { default_on: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationAudience {
    Admins,
    Member,
}

/// Section headings on the settings page, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationGroup {
    Submissions,
    Membership,
    Money,
    System,
    MemberEmails,
}

impl NotificationGroup {
    pub const ADMIN: [NotificationGroup; 4] = [
        NotificationGroup::Submissions,
        NotificationGroup::Membership,
        NotificationGroup::Money,
        NotificationGroup::System,
    ];

    pub fn label(self) -> &'static str {
        match self {
            NotificationGroup::Submissions => "Submissions",
            NotificationGroup::Membership => "Membership",
            NotificationGroup::Money => "Money",
            NotificationGroup::System => "System",
            NotificationGroup::MemberEmails => "Member notifications",
        }
    }
}

/// Whether an admin notification reports something that needs
/// attention or merely something that happened. Drives the wording
/// around the message, not who receives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationTone {
    Info,
    Alert,
}

pub struct NotificationInfo {
    /// Stable identifier. Part of the setting keys, so it is never
    /// renamed once a migration has seeded it.
    pub key: &'static str,
    pub label: &'static str,
    pub group: NotificationGroup,
    pub audience: NotificationAudience,
    pub tone: NotificationTone,
    pub email: ChannelRule,
    pub discord: ChannelRule,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotificationKind {
    SubmissionCreated,
    SubmissionReopenedOrWithdrawn,
    SignupAwaitingApproval,
    AdminRoleChanged,
    DonationReceived,
    PaymentFailed,
    RefundIssued,
    PartialRefund,
    SubscriptionCancelled,
    AutoRenewCardRemoved,
    StripeWebhookRejected,
    PaidDuesNotExtended,
    NonUsdInvoice,
    RenewalScheduleFailed,
    SubmissionDecision,
    WelcomeEmail,
    DuesReminder,
    EventReminder,
    AccountSecurity,
    BillingNotices,
}

const ON: ChannelRule = ChannelRule::Toggle { default_on: true };
const OFF: ChannelRule = ChannelRule::Toggle { default_on: false };

impl NotificationKind {
    pub const ALL: [NotificationKind; 20] = [
        NotificationKind::SubmissionCreated,
        NotificationKind::SubmissionReopenedOrWithdrawn,
        NotificationKind::SignupAwaitingApproval,
        NotificationKind::AdminRoleChanged,
        NotificationKind::DonationReceived,
        NotificationKind::PaymentFailed,
        NotificationKind::RefundIssued,
        NotificationKind::PartialRefund,
        NotificationKind::SubscriptionCancelled,
        NotificationKind::AutoRenewCardRemoved,
        NotificationKind::StripeWebhookRejected,
        NotificationKind::PaidDuesNotExtended,
        NotificationKind::NonUsdInvoice,
        NotificationKind::RenewalScheduleFailed,
        NotificationKind::SubmissionDecision,
        NotificationKind::WelcomeEmail,
        NotificationKind::DuesReminder,
        NotificationKind::EventReminder,
        NotificationKind::AccountSecurity,
        NotificationKind::BillingNotices,
    ];

    pub fn info(self) -> NotificationInfo {
        use NotificationAudience::{Admins, Member};
        use NotificationGroup as G;
        use NotificationTone::{Alert, Info};

        let (key, label, group, audience, tone, email, discord) = match self {
            NotificationKind::SubmissionCreated => (
                "submission_created",
                "New submission received",
                G::Submissions,
                Admins,
                Info,
                ON,
                ON,
            ),
            NotificationKind::SubmissionReopenedOrWithdrawn => (
                "submission_reopened_or_withdrawn",
                "Submission re-opened or withdrawn",
                G::Submissions,
                Admins,
                Info,
                ON,
                OFF,
            ),
            NotificationKind::SignupAwaitingApproval => (
                "signup_awaiting_approval",
                "New signup awaiting approval",
                G::Membership,
                Admins,
                Info,
                ON,
                ON,
            ),
            NotificationKind::AdminRoleChanged => (
                "admin_role_changed",
                "Admin role granted or revoked",
                G::Membership,
                Admins,
                Alert,
                ON,
                ON,
            ),
            NotificationKind::DonationReceived => (
                "donation_received",
                "Donation received",
                G::Money,
                Admins,
                Info,
                ON,
                OFF,
            ),
            NotificationKind::PaymentFailed => (
                "payment_failed",
                "Payment failed or renewal gave up",
                G::Money,
                Admins,
                Alert,
                ON,
                ON,
            ),
            NotificationKind::RefundIssued => (
                "refund_issued",
                "Refund issued",
                G::Money,
                Admins,
                Alert,
                ON,
                ON,
            ),
            NotificationKind::PartialRefund => (
                "partial_refund",
                "Partial refund made in Stripe (needs manual reconciliation)",
                G::Money,
                Admins,
                Alert,
                ON,
                ON,
            ),
            NotificationKind::SubscriptionCancelled => (
                "subscription_cancelled",
                "Member cancelled their Stripe subscription",
                G::Money,
                Admins,
                Alert,
                ON,
                ON,
            ),
            NotificationKind::AutoRenewCardRemoved => (
                "auto_renew_card_removed",
                "Auto-renew member removed their last card",
                G::Money,
                Admins,
                Alert,
                ON,
                ON,
            ),
            NotificationKind::StripeWebhookRejected => (
                "stripe_webhook_rejected",
                "Stripe webhook rejected (bad signature or clock drift)",
                G::System,
                Admins,
                Alert,
                ON,
                ON,
            ),
            NotificationKind::PaidDuesNotExtended => (
                "paid_dues_not_extended",
                "Paid but dues not extended",
                G::System,
                Admins,
                Alert,
                ON,
                ON,
            ),
            NotificationKind::NonUsdInvoice => (
                "non_usd_invoice",
                "Non-USD Stripe invoice refused",
                G::System,
                Admins,
                Alert,
                ON,
                ON,
            ),
            NotificationKind::RenewalScheduleFailed => (
                "renewal_schedule_failed",
                "Renewal charged but next renewal not scheduled",
                G::System,
                Admins,
                Alert,
                ON,
                ON,
            ),
            NotificationKind::SubmissionDecision => (
                "submission_decision",
                "Submission decision (under review, accepted, declined, scheduled)",
                G::MemberEmails,
                Member,
                Info,
                ON,
                ChannelRule::NotApplicable,
            ),
            NotificationKind::WelcomeEmail => (
                "welcome_email",
                "Welcome email",
                G::MemberEmails,
                Member,
                Info,
                ON,
                ChannelRule::NotApplicable,
            ),
            NotificationKind::DuesReminder => (
                "dues_reminder",
                "Dues reminder and upcoming auto-renewal notice",
                G::MemberEmails,
                Member,
                Info,
                ON,
                ChannelRule::NotApplicable,
            ),
            NotificationKind::EventReminder => (
                "event_reminder",
                "Event reminder",
                G::MemberEmails,
                Member,
                Info,
                ON,
                ChannelRule::NotApplicable,
            ),
            NotificationKind::AccountSecurity => (
                "account_security",
                "Email verification and password reset",
                G::MemberEmails,
                Member,
                Info,
                ChannelRule::AlwaysOn,
                ChannelRule::NotApplicable,
            ),
            NotificationKind::BillingNotices => (
                "billing_notices",
                "Receipts, card-declined and auto-renew-off notices",
                G::MemberEmails,
                Member,
                Info,
                ChannelRule::AlwaysOn,
                ChannelRule::NotApplicable,
            ),
        };
        NotificationInfo {
            key,
            label,
            group,
            audience,
            tone,
            email,
            discord,
        }
    }

    pub fn key(self) -> &'static str {
        self.info().key
    }

    /// Whether admin alerts of this kind are rate-limited to one per
    /// window (`integrations::alert_throttle`).
    ///
    /// True only for a kind that a request with no account behind it can
    /// trigger without limit. Every other kind reports a distinct thing
    /// a member or admin did, and dropping the second of two — a role
    /// granted, then revoked — would hide exactly what the alert is for.
    pub fn is_throttled(self) -> bool {
        matches!(self, NotificationKind::StripeWebhookRejected)
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.key() == key)
    }

    pub fn rule(self, channel: NotificationChannel) -> ChannelRule {
        let info = self.info();
        match channel {
            NotificationChannel::Email => info.email,
            NotificationChannel::Discord => info.discord,
        }
    }

    /// The `app_settings` key holding this kind's toggle for `channel`,
    /// or `None` where there is nothing to toggle.
    pub fn setting_key(self, channel: NotificationChannel) -> Option<String> {
        match self.rule(channel) {
            ChannelRule::Toggle { .. } => Some(format!(
                "{}{}.{}",
                notification_keys::PREFIX,
                self.key(),
                channel.key()
            )),
            ChannelRule::NotApplicable | ChannelRule::AlwaysOn => None,
        }
    }
}

/// Setting keys that are not per-kind toggles. Seeded by migration 050.
pub mod notification_keys {
    /// Every notification setting starts with this.
    pub const PREFIX: &str = "notifications.";
    pub const ADMIN_EMAIL_MODE: &str = "notifications.admin_email_mode";
    pub const ADMIN_EMAIL_CUSTOM: &str = "notifications.admin_email_custom";
    pub const LAST_TEST_AT: &str = "notifications.last_test_at";
    pub const LAST_TEST_OK: &str = "notifications.last_test_ok";
    pub const LAST_TEST_ERROR: &str = "notifications.last_test_error";
    pub const DUES_REMINDER_DAYS: &str = "membership.reminder_days_before";
    pub const EVENT_REMINDER_HOURS: &str = "events.reminder_lead_hours";
    pub const ORG_CONTACT_EMAIL: &str = "org.contact_email";
}

/// Who receives admin notification emails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminEmailMode {
    AllAdmins,
    ContactEmail,
    Custom,
}

impl AdminEmailMode {
    pub const ALL: [AdminEmailMode; 3] = [
        AdminEmailMode::AllAdmins,
        AdminEmailMode::ContactEmail,
        AdminEmailMode::Custom,
    ];

    pub fn as_wire(self) -> &'static str {
        match self {
            AdminEmailMode::AllAdmins => "all_admins",
            AdminEmailMode::ContactEmail => "contact_email",
            AdminEmailMode::Custom => "custom",
        }
    }

    pub fn from_wire(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_wire() == s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn keys_are_unique_and_round_trip() {
        let mut seen = HashSet::new();
        for kind in NotificationKind::ALL {
            assert!(seen.insert(kind.key()), "duplicate key {}", kind.key());
            assert_eq!(NotificationKind::from_key(kind.key()), Some(kind));
        }
    }

    #[test]
    fn admin_kinds_use_both_channels_and_member_kinds_only_email() {
        for kind in NotificationKind::ALL {
            let info = kind.info();
            match info.audience {
                NotificationAudience::Admins => {
                    assert!(matches!(info.email, ChannelRule::Toggle { .. }));
                    assert!(matches!(info.discord, ChannelRule::Toggle { .. }));
                    assert!(NotificationGroup::ADMIN.contains(&info.group));
                }
                NotificationAudience::Member => {
                    assert_eq!(info.discord, ChannelRule::NotApplicable);
                    assert_eq!(info.group, NotificationGroup::MemberEmails);
                }
            }
        }
    }

    #[test]
    fn mode_round_trips() {
        for mode in AdminEmailMode::ALL {
            assert_eq!(AdminEmailMode::from_wire(mode.as_wire()), Some(mode));
        }
        assert_eq!(AdminEmailMode::from_wire("everyone"), None);
    }
}
