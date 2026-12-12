//! Askama templates for outbound emails. Each email type has two
//! templates — HTML and plain text — that get rendered into a
//! multipart/alternative message.

use askama::Template;

#[derive(Template)]
#[template(path = "emails/verify.html")]
pub struct VerifyHtml<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub verify_url: &'a str,
}

#[derive(Template)]
#[template(path = "emails/verify.txt")]
pub struct VerifyText<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub verify_url: &'a str,
}

/// Sent to the existing account's address when a signup names it.
/// Carries nothing from the signup request: that text was typed by
/// someone who has not shown they own the address.
#[derive(Template)]
#[template(path = "emails/signup_attempt.html")]
pub struct SignupAttemptHtml<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub login_url: &'a str,
    pub reset_url: &'a str,
}

#[derive(Template)]
#[template(path = "emails/signup_attempt.txt")]
pub struct SignupAttemptText<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub login_url: &'a str,
    pub reset_url: &'a str,
}

/// Sent to the address a member is moving to. `by_admin` says who made
/// the change: a member's own request takes effect only when the link
/// is opened, an administrator's already has.
#[derive(Template)]
#[template(path = "emails/email_change_confirm.html")]
pub struct EmailChangeConfirmHtml<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub confirm_url: &'a str,
    pub by_admin: bool,
}

#[derive(Template)]
#[template(path = "emails/email_change_confirm.txt")]
pub struct EmailChangeConfirmText<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub confirm_url: &'a str,
    pub by_admin: bool,
}

/// Sent to the address a member has just moved away from.
#[derive(Template)]
#[template(path = "emails/email_changed.html")]
pub struct EmailChangedHtml<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub new_email: &'a str,
    pub contact_email: Option<&'a str>,
    pub by_admin: bool,
}

#[derive(Template)]
#[template(path = "emails/email_changed.txt")]
pub struct EmailChangedText<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub new_email: &'a str,
    pub contact_email: Option<&'a str>,
    pub by_admin: bool,
}

#[derive(Template)]
#[template(path = "emails/reset.html")]
pub struct ResetHtml<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub reset_url: &'a str,
}

#[derive(Template)]
#[template(path = "emails/reset.txt")]
pub struct ResetText<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub reset_url: &'a str,
}

#[derive(Template)]
#[template(path = "emails/welcome.html")]
pub struct WelcomeHtml<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub portal_url: &'a str,
    /// If set, the welcome email includes a "join Discord" line. The
    /// admin configures this URL in Discord settings.
    pub discord_invite: Option<&'a str>,
}

#[derive(Template)]
#[template(path = "emails/welcome.txt")]
pub struct WelcomeText<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub portal_url: &'a str,
    pub discord_invite: Option<&'a str>,
}

#[derive(Template)]
#[template(path = "emails/reminder.html")]
pub struct ReminderHtml<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub due_date: &'a str,
    pub days_remaining: i64,
    pub pay_url: &'a str,
    /// When true, the reminder includes a "your saved card is invalid"
    /// callout. Used for members on auto-renew whose default card has
    /// expired (so the charge would otherwise fail silently).
    pub card_invalid: bool,
}

#[derive(Template)]
#[template(path = "emails/reminder.txt")]
pub struct ReminderText<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub due_date: &'a str,
    pub days_remaining: i64,
    pub pay_url: &'a str,
    pub card_invalid: bool,
}

#[derive(Template)]
#[template(path = "emails/renewal_notice.html")]
pub struct RenewalNoticeHtml<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub due_date: &'a str,
    pub days_remaining: i64,
    pub amount: &'a str,
    pub card_display: &'a str,
    pub portal_url: &'a str,
}

#[derive(Template)]
#[template(path = "emails/renewal_notice.txt")]
pub struct RenewalNoticeText<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub due_date: &'a str,
    pub days_remaining: i64,
    pub amount: &'a str,
    pub card_display: &'a str,
    pub portal_url: &'a str,
}

#[derive(Template)]
#[template(path = "emails/card_declined.html")]
pub struct CardDeclinedHtml<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    /// Formatted amount (e.g. "$50.00") if known. Sometimes Stripe
    /// invoices arrive without an amount field on the failed-payment
    /// event — render the message without it in that case.
    pub amount: Option<&'a str>,
    pub portal_url: &'a str,
    /// Formatted "your access is good through {date}" string.
    pub dues_until: &'a str,
    /// True when this is Stripe's last retry; we soften "we'll try
    /// again" to "this was the last attempt."
    pub is_final: bool,
}

#[derive(Template)]
#[template(path = "emails/card_declined.txt")]
pub struct CardDeclinedText<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub amount: Option<&'a str>,
    pub portal_url: &'a str,
    pub dues_until: &'a str,
    pub is_final: bool,
}

#[derive(Template)]
#[template(path = "emails/subscription_cancelled.html")]
pub struct SubscriptionCancelledHtml<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub dues_until: &'a str,
    pub portal_url: &'a str,
}

#[derive(Template)]
#[template(path = "emails/subscription_cancelled.txt")]
pub struct SubscriptionCancelledText<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub dues_until: &'a str,
    pub portal_url: &'a str,
}

#[derive(Template)]
#[template(path = "emails/event_reminder.html")]
pub struct EventReminderHtml<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub event_title: &'a str,
    pub event_start: &'a str,
    pub event_location: Option<&'a str>,
    pub event_url: &'a str,
}

#[derive(Template)]
#[template(path = "emails/event_reminder.txt")]
pub struct EventReminderText<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub event_title: &'a str,
    pub event_start: &'a str,
    pub event_location: Option<&'a str>,
    pub event_url: &'a str,
}

/// Guest registration confirmation. `amount_paid` carries a receipt only
/// when money actually changed hands — a free registration gets the
/// event details with no receipt block, because a zero-amount receipt is
/// noise.
#[derive(Template)]
#[template(path = "emails/event_registration.html")]
pub struct EventRegistrationHtml<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub event_title: &'a str,
    pub event_start: &'a str,
    pub event_location: Option<&'a str>,
    pub amount_paid: Option<&'a str>,
    pub receipt_id: &'a str,
}

#[derive(Template)]
#[template(path = "emails/event_registration.txt")]
pub struct EventRegistrationText<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub event_title: &'a str,
    pub event_start: &'a str,
    pub event_location: Option<&'a str>,
    pub amount_paid: Option<&'a str>,
    pub receipt_id: &'a str,
}

/// Asks the holder of an address to confirm a guest registration made
/// in its name. Deliberately carries nothing the requester typed (no
/// name): the address is unverified, and the text would be a stranger's.
#[derive(Template)]
#[template(path = "emails/registration_confirm.html")]
pub struct RegistrationConfirmHtml<'a> {
    pub org_name: &'a str,
    pub event_title: &'a str,
    pub event_when: &'a str,
    pub confirm_url: &'a str,
    pub expires_minutes: i64,
}

#[derive(Template)]
#[template(path = "emails/registration_confirm.txt")]
pub struct RegistrationConfirmText<'a> {
    pub org_name: &'a str,
    pub event_title: &'a str,
    pub event_when: &'a str,
    pub confirm_url: &'a str,
    pub expires_minutes: i64,
}

#[derive(Template)]
#[template(path = "emails/admin_alert.html")]
pub struct AdminAlertHtml<'a> {
    pub org_name: &'a str,
    /// "Admin alert" or "Admin notification", by the kind's tone.
    pub heading: &'a str,
    pub subject: &'a str,
    pub body: &'a str,
    pub manage_url: &'a str,
}

#[derive(Template)]
#[template(path = "emails/admin_alert.txt")]
pub struct AdminAlertText<'a> {
    pub org_name: &'a str,
    pub heading: &'a str,
    pub subject: &'a str,
    pub body: &'a str,
    pub manage_url: &'a str,
}

/// Tells a member what happened to their proposal. `title` and
/// `reviewer_note` are untrusted text (the member's own, and an
/// admin's); the HTML template auto-escapes both.
#[derive(Template)]
#[template(path = "emails/submission_decision.html")]
pub struct SubmissionDecisionHtml<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub title: &'a str,
    pub headline: &'a str,
    pub detail: &'a str,
    pub scheduled_for: Option<&'a str>,
    pub reviewer_note: Option<&'a str>,
    pub submission_url: &'a str,
}

#[derive(Template)]
#[template(path = "emails/submission_decision.txt")]
pub struct SubmissionDecisionText<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub title: &'a str,
    pub headline: &'a str,
    pub detail: &'a str,
    pub scheduled_for: Option<&'a str>,
    pub reviewer_note: Option<&'a str>,
    pub submission_url: &'a str,
}

#[derive(Template)]
#[template(path = "emails/receipt.html")]
pub struct ReceiptEmailHtml<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub amount: &'a str,
    pub date: &'a str,
    pub description: &'a str,
    pub receipt_id: &'a str,
    pub receipt_url: &'a str,
}

#[derive(Template)]
#[template(path = "emails/receipt.txt")]
pub struct ReceiptEmailText<'a> {
    pub full_name: &'a str,
    pub org_name: &'a str,
    pub amount: &'a str,
    pub date: &'a str,
    pub description: &'a str,
    pub receipt_id: &'a str,
    pub receipt_url: &'a str,
}
