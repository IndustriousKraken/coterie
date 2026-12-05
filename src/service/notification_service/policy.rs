//! The two questions every notification channel asks before sending:
//! *is this kind switched on here?* and *who is it for?*
//!
//! Both are answered in this file and nowhere else. Dispatch sites only
//! name a [`NotificationKind`]; they never read a toggle or choose a
//! recipient. That is the seam for per-admin subscriptions later:
//! [`admin_email_recipients`] already takes the kind, so filtering the
//! admin list by each admin's own choices changes this function and no
//! caller.

use std::str::FromStr;

use crate::{
    domain::{
        notification_keys, AdminEmailMode, ChannelRule, Member, MemberStatus, NotificationChannel,
        NotificationKind,
    },
    repository::MemberRepository,
    service::settings_service::SettingsService,
};

/// The address migration 001 seeds into `org.contact_email`. It belongs
/// to nobody, so it is never a recipient under any mode.
pub const PLACEHOLDER_ADDRESS: &str = "admin@example.com";

/// Most addresses a custom recipient list may hold.
pub const MAX_CUSTOM_ADDRESSES: usize = 20;

const MAX_ADDRESS_LEN: usize = 254;

/// Whether `kind` is delivered on `channel` right now. An unreadable or
/// missing toggle falls back to the registry default rather than to
/// "off", so a settings hiccup cannot silence alerting.
pub async fn channel_enabled(
    settings: &SettingsService,
    kind: NotificationKind,
    channel: NotificationChannel,
) -> bool {
    match kind.rule(channel) {
        ChannelRule::NotApplicable => false,
        ChannelRule::AlwaysOn => true,
        ChannelRule::Toggle { default_on } => match kind.setting_key(channel) {
            Some(key) => settings.get_bool(&key).await.unwrap_or(default_on),
            None => default_on,
        },
    }
}

/// Validate one recipient address: a bare `local@domain` mailbox and
/// nothing else. Display names, angle brackets, address lists, and any
/// whitespace or control character (CR/LF above all) are refused rather
/// than cleaned, so what is stored is exactly what will be sent to.
pub fn parse_address(raw: &str) -> Result<String, String> {
    let candidate = raw.trim();
    if candidate.is_empty() {
        return Err("empty address".to_string());
    }
    let shown = crate::util::string::single_line(candidate, 80);
    if candidate.len() > MAX_ADDRESS_LEN {
        return Err(format!("'{}' is too long", shown));
    }
    if candidate
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '<' | '>' | ',' | ';' | '"'))
    {
        return Err(format!("'{}' is not a single email address", shown));
    }
    lettre::Address::from_str(candidate)
        .map(|address| address.to_string())
        .map_err(|_| format!("'{}' is not a valid email address", shown))
}

/// Parse a comma-separated recipient list. All-or-nothing: any bad
/// entry fails the whole list with a message per problem. Duplicates
/// (case-insensitive) collapse to the first spelling.
pub fn parse_address_list(raw: &str) -> Result<Vec<String>, Vec<String>> {
    if raw.contains(['\r', '\n']) {
        return Err(vec![
            "Addresses must be on one line, separated by commas.".to_string()
        ]);
    }
    let mut addresses: Vec<String> = Vec::new();
    let mut errors = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        match parse_address(entry) {
            Ok(address) if is_placeholder(&address) => errors.push(format!(
                "'{}' is the placeholder address and cannot receive mail",
                address
            )),
            Ok(address) => {
                if !addresses.iter().any(|a| a.eq_ignore_ascii_case(&address)) {
                    addresses.push(address);
                }
            }
            Err(e) => errors.push(e),
        }
    }
    if addresses.len() > MAX_CUSTOM_ADDRESSES {
        errors.push(format!(
            "At most {} addresses are allowed",
            MAX_CUSTOM_ADDRESSES
        ));
    }
    if errors.is_empty() {
        Ok(addresses)
    } else {
        Err(errors)
    }
}

pub fn is_placeholder(address: &str) -> bool {
    address.trim().eq_ignore_ascii_case(PLACEHOLDER_ADDRESS)
}

/// Someone who would have been a recipient and why they are not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedRecipient {
    pub who: String,
    pub reason: &'static str,
}

/// The resolved answer to "who gets admin notification emails".
#[derive(Debug, Clone)]
pub struct AdminRecipients {
    pub mode: AdminEmailMode,
    pub addresses: Vec<String>,
    pub skipped: Vec<SkippedRecipient>,
    /// The mode is `AllAdmins`, no admin was reachable, and the
    /// organization contact address is standing in.
    pub fell_back_to_contact: bool,
}

/// Why an admin does not receive notification email, or `None` if they
/// do.
///
/// **Eligibility:** the admin flag, plus a status that can actually use
/// the admin portal — `Active` or `Honorary`, the same two
/// `require_admin_redirect` admits — plus a verified, well-formed,
/// non-placeholder email. A Pending, Expired or Suspended admin cannot
/// act on a notification, and an unverified address is not known to
/// reach the person it names; alerts carry member names, emails and
/// payment details, so they do not go to an address nobody has
/// confirmed.
pub fn admin_ineligibility(member: &Member) -> Option<&'static str> {
    match member.status {
        MemberStatus::Active | MemberStatus::Honorary => {}
        MemberStatus::Pending => return Some("account is pending"),
        MemberStatus::Expired => return Some("membership has expired"),
        MemberStatus::Suspended => return Some("account is suspended"),
    }
    if member.email.trim().is_empty() {
        return Some("no email address");
    }
    if is_placeholder(&member.email) {
        return Some("placeholder address");
    }
    if parse_address(&member.email).is_err() {
        return Some("email address is not valid");
    }
    if !member.email_verified() {
        return Some("email address is not verified");
    }
    None
}

async fn contact_address(settings: &SettingsService) -> Result<String, SkippedRecipient> {
    let raw = settings
        .get_value(notification_keys::ORG_CONTACT_EMAIL)
        .await
        .unwrap_or_default();
    let skipped = |reason| SkippedRecipient {
        who: "Organization contact email".to_string(),
        reason,
    };
    if raw.trim().is_empty() {
        return Err(skipped("not set"));
    }
    if is_placeholder(&raw) {
        return Err(skipped("still the placeholder address"));
    }
    parse_address(&raw).map_err(|_| skipped("not a valid email address"))
}

pub async fn admin_email_mode(settings: &SettingsService) -> AdminEmailMode {
    settings
        .get_value(notification_keys::ADMIN_EMAIL_MODE)
        .await
        .ok()
        .and_then(|v| AdminEmailMode::from_wire(&v))
        .unwrap_or(AdminEmailMode::AllAdmins)
}

/// Resolve who receives admin notification email for `kind` under the
/// configured mode.
///
/// The placeholder address is never returned. Stored values are
/// validated again here, so a row edited outside the settings page
/// cannot turn into a recipient the page would have refused.
///
/// One safety net: under `AllAdmins`, if no admin is reachable, a real
/// `org.contact_email` is used instead. Before recipient modes existed
/// that address was the only recipient, and the first admin created by
/// `/setup` has an unverified email — without the fallback, upgrading
/// would silently stop a working deployment's alerts.
///
/// `_kind` is unused today: every admin gets every enabled kind. `None`
/// asks for everyone who could receive any admin notification (the
/// settings page and the test button).
pub async fn admin_email_recipients(
    settings: &SettingsService,
    member_repo: &dyn MemberRepository,
    _kind: Option<NotificationKind>,
) -> AdminRecipients {
    let mode = admin_email_mode(settings).await;
    let mut addresses: Vec<String> = Vec::new();
    let mut skipped = Vec::new();
    let mut fell_back_to_contact = false;

    match mode {
        AdminEmailMode::AllAdmins => {
            let admins = match member_repo.list_admins().await {
                Ok(admins) => admins,
                Err(e) => {
                    tracing::error!("Couldn't list admins for notification recipients: {}", e);
                    Vec::new()
                }
            };
            for admin in &admins {
                match admin_ineligibility(admin) {
                    None => addresses.push(admin.email.trim().to_string()),
                    Some(reason) => skipped.push(SkippedRecipient {
                        who: format!("{} <{}>", admin.full_name, admin.email),
                        reason,
                    }),
                }
            }
            if addresses.is_empty() {
                if let Ok(contact) = contact_address(settings).await {
                    addresses.push(contact);
                    fell_back_to_contact = true;
                }
            }
        }
        AdminEmailMode::ContactEmail => match contact_address(settings).await {
            Ok(contact) => addresses.push(contact),
            Err(reason) => skipped.push(reason),
        },
        AdminEmailMode::Custom => {
            let raw = settings
                .get_value(notification_keys::ADMIN_EMAIL_CUSTOM)
                .await
                .unwrap_or_default();
            for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
                match parse_address(entry) {
                    Ok(address) if is_placeholder(&address) => skipped.push(SkippedRecipient {
                        who: address,
                        reason: "placeholder address",
                    }),
                    Ok(address) => addresses.push(address),
                    Err(_) => skipped.push(SkippedRecipient {
                        who: crate::util::string::single_line(entry, 80),
                        reason: "not a valid email address",
                    }),
                }
            }
        }
    }

    let mut unique: Vec<String> = Vec::with_capacity(addresses.len());
    for address in addresses {
        if !unique.iter().any(|a| a.eq_ignore_ascii_case(&address)) {
            unique.push(address);
        }
    }

    AdminRecipients {
        mode,
        addresses: unique,
        skipped,
        fell_back_to_contact,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_a_plain_mailbox() {
        assert_eq!(
            parse_address(" ops@example.org ").unwrap(),
            "ops@example.org"
        );
    }

    #[test]
    fn rejects_anything_that_is_not_one_bare_mailbox() {
        for bad in [
            "",
            "not-an-address",
            "a@b.org\r\nBcc: evil@example.net",
            "a@b.org\nx",
            "Ops <ops@example.org>",
            "<ops@example.org>",
            "a@b.org, c@d.org",
            "a@b.org c@d.org",
            "a@b.org;c@d.org",
            "\"quoted\"@example.org",
            "a@b.org\u{0}",
            "@example.org",
            "a@",
        ] {
            assert!(parse_address(bad).is_err(), "accepted {:?}", bad);
        }
        assert!(parse_address(&format!("{}@example.org", "a".repeat(260))).is_err());
    }

    #[test]
    fn list_is_all_or_nothing_and_deduplicates() {
        assert_eq!(
            parse_address_list("a@x.org, B@y.org ,a@X.org,").unwrap(),
            vec!["a@x.org", "B@y.org"]
        );
        assert_eq!(parse_address_list("  ").unwrap(), Vec::<String>::new());
        assert!(parse_address_list("a@x.org, nope").is_err());
        assert!(parse_address_list("a@x.org\r\nBcc: b@y.org").is_err());
        assert!(parse_address_list("a@x.org, admin@example.com").is_err());
        let many: Vec<String> = (0..=MAX_CUSTOM_ADDRESSES)
            .map(|n| format!("a{}@x.org", n))
            .collect();
        assert!(parse_address_list(&many.join(",")).is_err());
    }
}
