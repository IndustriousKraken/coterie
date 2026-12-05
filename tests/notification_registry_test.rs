//! Keeps the three descriptions of "what Coterie can notify about" in
//! step: the code registry (`NotificationKind`), the settings rows
//! seeded by migration, and the places in `src/` that dispatch an
//! `AdminAlert`.
//!
//! The settings page is generated from the registry, so these are the
//! checks that stop a notification from existing without a switch, a
//! switch from existing without a notification, or a dispatch site from
//! using a kind the page does not show.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use coterie::domain::{
    notification_keys, ChannelRule, NotificationAudience, NotificationChannel, NotificationKind,
};

mod common;
use common::fresh_pool;

/// The setting key and registry default of every switch.
fn registry_toggles() -> BTreeMap<String, bool> {
    let mut toggles = BTreeMap::new();
    for kind in NotificationKind::ALL {
        for channel in NotificationChannel::ALL {
            if let ChannelRule::Toggle { default_on } = kind.rule(channel) {
                let key = kind
                    .setting_key(channel)
                    .expect("a toggle rule has a setting key");
                assert_eq!(
                    key,
                    format!("notifications.{}.{}", kind.key(), channel.key())
                );
                toggles.insert(key, default_on);
            }
        }
    }
    toggles
}

#[tokio::test]
async fn every_registry_toggle_is_seeded_with_its_default_and_nothing_else_is() {
    let pool = fresh_pool().await;
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT key, value, value_type, category FROM app_settings \
         WHERE key LIKE 'notifications.%' ORDER BY key",
    )
    .fetch_all(&pool)
    .await
    .expect("read notification settings");

    let not_toggles: BTreeSet<&str> = [
        notification_keys::ADMIN_EMAIL_MODE,
        notification_keys::ADMIN_EMAIL_CUSTOM,
        notification_keys::LAST_TEST_AT,
        notification_keys::LAST_TEST_OK,
        notification_keys::LAST_TEST_ERROR,
    ]
    .into_iter()
    .collect();

    let mut seeded = BTreeMap::new();
    for (key, value, value_type, category) in &rows {
        assert_eq!(category, "notifications", "{key} is in the wrong category");
        if not_toggles.contains(key.as_str()) {
            continue;
        }
        assert_eq!(value_type, "boolean", "{key} must be a boolean setting");
        seeded.insert(key.clone(), value == "true");
    }

    assert_eq!(
        seeded,
        registry_toggles(),
        "the seeded toggle rows (left) and the registry (right) must be the same set \
         with the same defaults: add a migration row for a new kind, or a registry \
         entry for a new row"
    );
    for key in not_toggles {
        assert!(
            rows.iter().any(|(k, ..)| k == key),
            "{key} must be seeded: SettingsService can only UPDATE"
        );
    }
    let mode: String = sqlx::query_scalar("SELECT value FROM app_settings WHERE key = ?")
        .bind(notification_keys::ADMIN_EMAIL_MODE)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        mode, "all_admins",
        "the default recipient mode is all admins"
    );
}

/// Alerts that existed before per-kind switches were introduced must
/// keep arriving on both channels after an upgrade.
#[test]
fn pre_existing_alert_kinds_default_on_for_both_channels() {
    for kind in [
        NotificationKind::PaymentFailed,
        NotificationKind::RefundIssued,
        NotificationKind::PartialRefund,
        NotificationKind::SubscriptionCancelled,
        NotificationKind::AutoRenewCardRemoved,
        NotificationKind::StripeWebhookRejected,
        NotificationKind::PaidDuesNotExtended,
        NotificationKind::NonUsdInvoice,
        NotificationKind::RenewalScheduleFailed,
    ] {
        for channel in NotificationChannel::ALL {
            assert_eq!(
                kind.rule(channel),
                ChannelRule::Toggle { default_on: true },
                "{} must stay on by default for {}",
                kind.key(),
                channel.key()
            );
        }
    }
}

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read src dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// The identifier that follows `needle` at each of its occurrences.
fn identifiers_after<'a>(source: &'a str, needle: &str) -> Vec<&'a str> {
    source
        .match_indices(needle)
        .map(|(at, _)| {
            let rest = &source[at + needle.len()..];
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            &rest[..end]
        })
        .collect()
}

/// Source scan over `src/`. The compiler already forces every
/// `AdminAlert` to carry a `kind`; what it cannot see is whether that
/// kind is listed in `NotificationKind::ALL` (and so appears on the
/// settings page with seeded switches), or whether a kind on the page
/// is ever actually sent.
#[test]
fn every_admin_alert_dispatch_site_uses_a_registered_kind() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_sources(&src, &mut files);
    assert!(files.len() > 50, "expected to scan the whole source tree");

    let registered: BTreeSet<String> = NotificationKind::ALL
        .iter()
        .map(|kind| format!("{:?}", kind))
        .collect();
    assert_eq!(
        registered.len(),
        NotificationKind::ALL.len(),
        "NotificationKind::ALL lists a kind twice"
    );

    let registry_file = src.join("domain").join("notification.rs");
    let mut dispatch_sites = 0;
    let mut dispatched: BTreeSet<String> = BTreeSet::new();

    for file in &files {
        let source = std::fs::read_to_string(file).expect("read source");
        let shown = file.strip_prefix(&src).unwrap().display().to_string();

        for variant in identifiers_after(&source, "NotificationKind::") {
            // `ALL`, `from_key`, … are associated items, not variants.
            if !variant.starts_with(|c: char| c.is_ascii_uppercase())
                || variant.chars().all(|c| c.is_ascii_uppercase() || c == '_')
            {
                continue;
            }
            assert!(
                registered.contains(variant),
                "{shown} uses NotificationKind::{variant}, which is not in \
                 NotificationKind::ALL — it would have no row on the settings page"
            );
            if *file != registry_file {
                dispatched.insert(variant.to_string());
            }
        }

        for (at, _) in source.match_indices("AdminAlert {") {
            let window: String = source[at..].chars().take(400).collect();
            let head = window.split('}').next().unwrap_or("");
            let is_pattern = head.contains("..")
                || head
                    .split("subject")
                    .next()
                    .is_some_and(|before| before.contains("kind,"));
            let is_definition = head.contains("subject: String");
            if is_pattern || is_definition {
                continue;
            }
            dispatch_sites += 1;
            let kind = head
                .split("kind:")
                .nth(1)
                .map(str::trim_start)
                .unwrap_or_else(|| panic!("{shown}: an AdminAlert is built without a kind"));
            assert!(
                kind.starts_with("NotificationKind::")
                    || kind.starts_with("crate::domain::NotificationKind::")
                    || kind.starts_with("coterie::domain::NotificationKind::"),
                "{shown}: an AdminAlert's kind must be written as a NotificationKind \
                 variant at the dispatch site, found `{}`",
                kind.lines().next().unwrap_or("")
            );
        }
    }

    assert!(
        dispatch_sites >= 12,
        "expected to find the AdminAlert dispatch sites, found {dispatch_sites}"
    );

    for kind in NotificationKind::ALL {
        let info = kind.info();
        if info.audience != NotificationAudience::Admins {
            continue;
        }
        assert!(
            dispatched.contains(&format!("{:?}", kind)),
            "{} has switches on the settings page but nothing in src/ dispatches it",
            info.key
        );
    }
}

#[test]
fn every_kind_has_a_label_a_unique_key_and_a_sensible_shape() {
    let mut keys = BTreeSet::new();
    for kind in NotificationKind::ALL {
        let info = kind.info();
        assert!(!info.label.trim().is_empty());
        assert!(
            info.key.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
            "{} must be a stable lower_snake key",
            info.key
        );
        assert!(keys.insert(info.key), "duplicate key {}", info.key);
        assert_eq!(NotificationKind::from_key(info.key), Some(kind));
        match info.audience {
            NotificationAudience::Admins => {
                for channel in NotificationChannel::ALL {
                    assert!(
                        matches!(kind.rule(channel), ChannelRule::Toggle { .. }),
                        "admin notification {} must be switchable on {} — none may be \
                         left untoggleable",
                        info.key,
                        channel.key()
                    );
                }
            }
            NotificationAudience::Member => assert_eq!(
                kind.rule(NotificationChannel::Discord),
                ChannelRule::NotApplicable,
                "member notification {} is email only",
                info.key
            ),
        }
    }
}
