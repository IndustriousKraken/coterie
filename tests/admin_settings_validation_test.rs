//! `POST /portal/admin/settings` saves only the settings its page shows,
//! and only values that fit the setting's type.
//!
//! Run: cargo test --features test-utils --test admin_settings_validation_test

#[path = "common/admin_forms.rs"]
mod admin_forms;
mod common;

use admin_forms::{body_string, harness, Harness};

const SETTINGS: &str = "/portal/admin/settings";

async fn save(h: &Harness, key: &str, value: &str) -> String {
    let resp = h
        .post_urlencoded(SETTINGS, &[("setting_key", key), ("setting_value", value)])
        .await;
    body_string(resp).await
}

async fn stored(h: &Harness, key: &str) -> String {
    sqlx::query_scalar("SELECT value FROM app_settings WHERE key = ?")
        .bind(key)
        .fetch_one(&h.state.service_context.db_pool)
        .await
        .expect("setting row")
}

#[tokio::test]
async fn a_key_owned_by_a_dedicated_page_is_refused() {
    let h = harness().await;

    for (key, value) in [
        ("email.mode", "carrier-pigeon"),
        ("email.smtp_host", "smtp.elsewhere.example"),
        ("unifi.controller_url", "http://elsewhere.example"),
        ("discord.guild_id", "not-a-snowflake"),
        ("stripe.enabled", "true"),
        ("notifications.admin_email_mode", "everyone"),
    ] {
        let before = stored(&h, key).await;
        let html = save(&h, key, value).await;
        assert!(
            html.contains("be changed from this page"),
            "{key} must be refused"
        );
        assert_eq!(stored(&h, key).await, before, "{key} must be unchanged");
    }
}

#[tokio::test]
async fn an_unknown_key_is_refused() {
    let h = harness().await;

    let html = save(&h, "no.such.setting", "x").await;

    assert!(html.contains("be changed from this page"));
}

#[tokio::test]
async fn a_number_setting_takes_only_a_number() {
    let h = harness().await;

    let html = save(&h, "membership.grace_period_days", "soon").await;
    assert!(html.contains("must be a whole number"));
    assert_eq!(stored(&h, "membership.grace_period_days").await, "30");

    save(&h, "membership.grace_period_days", "14").await;
    assert_eq!(stored(&h, "membership.grace_period_days").await, "14");
}

#[tokio::test]
async fn a_boolean_setting_takes_only_true_or_false() {
    let h = harness().await;
    let key = "updates.check_enabled";

    for garbage in ["yes", "1", "FALSE", ""] {
        let html = save(&h, key, garbage).await;
        assert!(html.contains("must be true or false"), "{garbage:?}");
        assert_eq!(stored(&h, key).await, "true");
    }

    save(&h, key, "false").await;
    assert_eq!(stored(&h, key).await, "false");
}

#[tokio::test]
async fn audit_retention_cannot_be_set_below_thirty_days() {
    let h = harness().await;
    let key = "audit.retention_days";

    for too_short in ["1", "0", "29", "-5"] {
        let html = save(&h, key, too_short).await;
        assert!(html.contains("must be at least 30 days"), "{too_short}");
        assert_eq!(stored(&h, key).await, "365");
    }

    save(&h, key, "30").await;
    assert_eq!(stored(&h, key).await, "30");
}

#[tokio::test]
async fn a_text_setting_on_this_page_still_saves() {
    let h = harness().await;

    save(&h, "org.name", "Lockpick Club").await;

    assert_eq!(stored(&h, "org.name").await, "Lockpick Club");
}
