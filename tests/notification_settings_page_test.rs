//! The notification settings page at `/portal/admin/settings/notifications`,
//! exercised through the full merged router (setup gate + top-level CSRF
//! + admin gate), the way a browser reaches it.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{header, Request, StatusCode},
};
use coterie::{
    api::state::AppState,
    domain::{
        ChannelRule, CreateMemberRequest, MemberStatus, NotificationChannel, NotificationKind,
        UpdateMemberRequest,
    },
    email::{EmailMessage, EmailSender},
    error::Result as CoterieResult,
};
use sqlx::SqlitePool;
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{build_app_state_with_email_sender, fresh_pool, merged_router};

const PAGE: &str = "/portal/admin/settings/notifications";
const TEST_ENDPOINT: &str = "/portal/admin/settings/notifications/test";

#[derive(Default)]
struct RecordingSender {
    sent: Mutex<Vec<EmailMessage>>,
}

#[async_trait]
impl EmailSender for RecordingSender {
    async fn send(&self, message: &EmailMessage) -> CoterieResult<()> {
        self.sent.lock().unwrap().push(message.clone());
        Ok(())
    }
}

struct H {
    state: AppState,
    sender: Arc<RecordingSender>,
}

struct Session {
    member_id: Uuid,
    cookie: String,
    csrf: String,
}

impl H {
    fn pool(&self) -> &SqlitePool {
        &self.state.service_context.db_pool
    }

    /// An Active member with a session and a CSRF token bound to it.
    async fn session(&self, slug: &str, is_admin: bool, verified: bool) -> Session {
        let ctx = &self.state.service_context;
        let member = ctx
            .member_repo
            .create(CreateMemberRequest {
                email: format!("{slug}@club.test"),
                username: slug.to_string(),
                full_name: format!("{slug} person"),
                password: "p4ssword_long_enough".to_string(),
                membership_type_id: None,
                ..Default::default()
            })
            .await
            .expect("create member");
        ctx.member_repo
            .update(
                member.id,
                UpdateMemberRequest {
                    status: Some(MemberStatus::Active),
                    ..Default::default()
                },
            )
            .await
            .expect("activate");
        if is_admin {
            ctx.member_repo.set_admin(member.id, true).await.unwrap();
        }
        if verified {
            ctx.member_repo
                .mark_email_verified(member.id)
                .await
                .unwrap();
        }
        let (session, token) = ctx
            .auth_service
            .create_session(member.id, 24)
            .await
            .expect("create session");
        let csrf = ctx
            .csrf_service
            .generate_token(&session.id)
            .await
            .expect("csrf token");
        Session {
            member_id: member.id,
            cookie: format!("session={token}"),
            csrf,
        }
    }

    async fn admin(&self) -> Session {
        self.session("ada", true, true).await
    }

    async fn get(&self, session: Option<&Session>) -> (StatusCode, String) {
        let mut request = Request::builder().method("GET").uri(PAGE);
        if let Some(session) = session {
            request = request.header(header::COOKIE, &session.cookie);
        }
        self.send(request.body(Body::empty()).unwrap()).await
    }

    /// POST the settings form. `csrf` is sent as the form's hidden field
    /// when given.
    async fn post(
        &self,
        session: &Session,
        csrf: Option<&str>,
        fields: &[(&str, &str)],
    ) -> (StatusCode, String) {
        let mut pairs: Vec<(&str, &str)> = Vec::new();
        if let Some(csrf) = csrf {
            pairs.push(("csrf_token", csrf));
        }
        pairs.extend_from_slice(fields);
        let body = serde_urlencoded::to_string(&pairs).unwrap();
        let request = Request::builder()
            .method("POST")
            .uri(PAGE)
            .header(header::COOKIE, &session.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        self.send(request).await
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, String) {
        let response = merged_router(self.state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    async fn setting(&self, key: &str) -> String {
        sqlx::query_scalar("SELECT value FROM app_settings WHERE key = ?")
            .bind(key)
            .fetch_one(self.pool())
            .await
            .unwrap_or_else(|e| panic!("setting {key}: {e}"))
    }

    async fn all_notification_settings(&self) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT key, value FROM app_settings \
             WHERE key LIKE 'notifications.%' \
                OR key IN ('membership.reminder_days_before', 'events.reminder_lead_hours', 'org.name') \
             ORDER BY key",
        )
        .fetch_all(self.pool())
        .await
        .unwrap()
    }

    async fn audit_count(&self, action: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_logs WHERE action = ?")
            .bind(action)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }
}

async fn harness() -> H {
    let sender = Arc::new(RecordingSender::default());
    let state = build_app_state_with_email_sender(fresh_pool().await, None, sender.clone()).await;
    H { state, sender }
}

/// The `<input …>` tag whose name attribute is `name`.
fn input_tag<'a>(html: &'a str, name: &str) -> &'a str {
    let needle = format!("name=\"{name}\"");
    let at = html
        .find(&needle)
        .unwrap_or_else(|| panic!("no input named {name}"));
    let start = html[..at].rfind('<').unwrap();
    let end = at + html[at..].find('>').unwrap();
    &html[start..=end]
}

fn is_checked(html: &str, name: &str) -> bool {
    input_tag(html, name).contains("checked")
}

/// The form a browser would submit for the page's default state.
fn default_form() -> Vec<(String, String)> {
    let mut fields = vec![
        ("admin_email_mode".to_string(), "all_admins".to_string()),
        ("admin_email_custom".to_string(), String::new()),
        ("dues_reminder_days".to_string(), "7".to_string()),
        ("event_reminder_hours".to_string(), "24".to_string()),
    ];
    for kind in NotificationKind::ALL {
        for channel in NotificationChannel::ALL {
            if kind.rule(channel) == (ChannelRule::Toggle { default_on: true }) {
                fields.push((kind.setting_key(channel).unwrap(), "on".to_string()));
            }
        }
    }
    fields
}

fn with(mut fields: Vec<(String, String)>, name: &str, value: &str) -> Vec<(String, String)> {
    fields.retain(|(k, _)| k != name);
    fields.push((name.to_string(), value.to_string()));
    fields
}

fn without(mut fields: Vec<(String, String)>, name: &str) -> Vec<(String, String)> {
    fields.retain(|(k, _)| k != name);
    fields
}

fn borrowed(fields: &[(String, String)]) -> Vec<(&str, &str)> {
    fields
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect()
}

// ---------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------

#[tokio::test]
async fn the_page_shows_every_registered_kind_with_its_stored_state() {
    let h = harness().await;
    let admin = h.admin().await;

    let (status, html) = h.get(Some(&admin)).await;
    assert_eq!(status, StatusCode::OK);

    for kind in NotificationKind::ALL {
        let info = kind.info();
        assert!(
            !info.label.contains(['&', '<', '>', '"', '\'']),
            "{} needs escaping-aware matching in this test",
            info.key
        );
        assert!(
            html.contains(info.label),
            "the page must list \"{}\"",
            info.label
        );
        for channel in NotificationChannel::ALL {
            match kind.rule(channel) {
                ChannelRule::Toggle { default_on } => {
                    let name = kind.setting_key(channel).unwrap();
                    let tag = input_tag(&html, &name);
                    assert!(tag.contains("type=\"checkbox\""), "{name}: {tag}");
                    assert_eq!(
                        is_checked(&html, &name),
                        default_on,
                        "{name} must render its seeded default"
                    );
                }
                ChannelRule::AlwaysOn | ChannelRule::NotApplicable => {}
            }
        }
    }
    assert!(
        html.contains("Always on"),
        "verification/reset emails are shown as not switchable"
    );
    assert!(input_tag(&html, "dues_reminder_days").contains("value=\"7\""));
    assert!(input_tag(&html, "event_reminder_hours").contains("value=\"24\""));
    assert!(html.contains("value=\"all_admins\" checked"));
    assert!(html.contains("ada@club.test"), "lists who gets admin email");
    assert!(!html.contains("No one will receive admin emails"));

    // CSP: inline handlers do not run, so the page must not rely on any.
    for attribute in [" onclick=\"", " onchange=\"", " onsubmit=\"", " oninput=\""] {
        assert!(!html.contains(attribute), "inline handler {attribute}");
    }
    assert!(html.contains("href=\"/portal/admin/settings/notifications\""));
}

#[tokio::test]
async fn the_page_warns_when_nobody_would_receive_admin_email() {
    let h = harness().await;
    // The only admin never verified their address (as after /setup),
    // and the contact email is still the seeded placeholder.
    let admin = h.session("ada", true, false).await;

    let (status, html) = h.get(Some(&admin)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("No one will receive admin emails"));
    assert!(
        html.contains("email address is not verified"),
        "and says why the admin was skipped"
    );

    // With a real contact address the fallback applies and is flagged.
    sqlx::query(
        "UPDATE app_settings SET value = 'office@club.test' WHERE key = 'org.contact_email'",
    )
    .execute(h.pool())
    .await
    .unwrap();
    let (_, html) = h.get(Some(&admin)).await;
    assert!(!html.contains("No one will receive admin emails"));
    assert!(html.contains("No admin has a verified email address"));
    assert!(html.contains("office@club.test"));
}

// ---------------------------------------------------------------------
// Access control
// ---------------------------------------------------------------------

#[tokio::test]
async fn only_admins_can_see_or_change_the_page() {
    let h = harness().await;
    h.admin().await;
    let member = h.session("max", false, true).await;
    let before = h.all_notification_settings().await;

    let (status, html) = h.get(None).await;
    assert_ne!(
        status,
        StatusCode::OK,
        "signed-out visitors are turned away"
    );
    assert!(!html.contains("Notification settings"));

    let (status, html) = h.get(Some(&member)).await;
    assert_ne!(status, StatusCode::OK, "a non-admin member cannot view it");
    assert!(!html.contains("admin_email_mode"));

    // A member with a perfectly valid CSRF token for their own session
    // still cannot save or trigger a test.
    let form = with(default_form(), "admin_email_mode", "custom");
    let form = with(form, "admin_email_custom", "attacker@evil.test");
    let (status, _) = h.post(&member, Some(&member.csrf), &borrowed(&form)).await;
    assert_ne!(status, StatusCode::OK);

    let (status, _) = h
        .send(
            Request::builder()
                .method("POST")
                .uri(TEST_ENDPOINT)
                .header(header::COOKIE, &member.cookie)
                .header("X-CSRF-Token", &member.csrf)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_ne!(status, StatusCode::OK);

    assert_eq!(h.all_notification_settings().await, before);
    assert!(h.sender.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn posts_without_a_valid_csrf_token_are_rejected() {
    let h = harness().await;
    let admin = h.admin().await;
    let other_admin = h.session("bo", true, true).await;
    let before = h.all_notification_settings().await;
    let form = with(default_form(), "dues_reminder_days", "30");

    let (status, _) = h.post(&admin, None, &borrowed(&form)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "no token");

    let (status, _) = h.post(&admin, Some("forged"), &borrowed(&form)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "made-up token");

    let (status, _) = h
        .post(&admin, Some(&other_admin.csrf), &borrowed(&form))
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "another session's token is not valid for this one"
    );

    let (status, _) = h
        .send(
            Request::builder()
                .method("POST")
                .uri(TEST_ENDPOINT)
                .header(header::COOKIE, &admin.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "test button without a token");

    assert_eq!(h.all_notification_settings().await, before);
    assert!(h.sender.sent.lock().unwrap().is_empty());
    assert_eq!(h.audit_count("update_notification_settings").await, 0);
}

// ---------------------------------------------------------------------
// Saving
// ---------------------------------------------------------------------

#[tokio::test]
async fn saving_stores_every_field_audits_the_change_and_shows_it_back() {
    let h = harness().await;
    let admin = h.admin().await;

    let form = with(default_form(), "admin_email_mode", "custom");
    let form = with(
        form,
        "admin_email_custom",
        " Treasurer@club.test ,board@club.test, treasurer@CLUB.test ",
    );
    let form = with(form, "dues_reminder_days", "14");
    let form = with(form, "event_reminder_hours", "48");
    // Untick two boxes, tick one that defaults to off.
    let form = without(form, "notifications.submission_created.discord");
    let form = without(form, "notifications.welcome_email.email");
    let form = with(form, "notifications.donation_received.discord", "on");
    // Fields the page never rendered must not be writable through it.
    let form = with(form, "org.name", "Hacked");
    let form = with(form, "notifications.made_up_kind.email", "on");

    let (status, html) = h.post(&admin, Some(&admin.csrf), &borrowed(&form)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Notification settings saved."), "{html}");

    assert_eq!(h.setting("notifications.admin_email_mode").await, "custom");
    assert_eq!(
        h.setting("notifications.admin_email_custom").await,
        "Treasurer@club.test, board@club.test",
        "trimmed, de-duplicated, normalised"
    );
    assert_eq!(h.setting("membership.reminder_days_before").await, "14");
    assert_eq!(h.setting("events.reminder_lead_hours").await, "48");
    assert_eq!(
        h.setting("notifications.submission_created.discord").await,
        "false"
    );
    assert_eq!(
        h.setting("notifications.welcome_email.email").await,
        "false"
    );
    assert_eq!(
        h.setting("notifications.donation_received.discord").await,
        "true"
    );
    assert_eq!(
        h.setting("notifications.submission_created.email").await,
        "true",
        "untouched boxes keep their value"
    );
    assert_ne!(h.setting("org.name").await, "Hacked");
    let made_up: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM app_settings WHERE key = 'notifications.made_up_kind.email'",
    )
    .fetch_one(h.pool())
    .await
    .unwrap();
    assert_eq!(made_up, 0);

    // The response and a fresh GET both show the saved state.
    for page in [html, h.get(Some(&admin)).await.1] {
        assert!(page.contains("value=\"custom\" checked"));
        assert!(input_tag(&page, "admin_email_custom")
            .contains("value=\"Treasurer@club.test, board@club.test\""));
        assert!(input_tag(&page, "dues_reminder_days").contains("value=\"14\""));
        assert!(input_tag(&page, "event_reminder_hours").contains("value=\"48\""));
        assert!(!is_checked(
            &page,
            "notifications.submission_created.discord"
        ));
        assert!(!is_checked(&page, "notifications.welcome_email.email"));
        assert!(is_checked(&page, "notifications.donation_received.discord"));
        assert!(is_checked(&page, "notifications.submission_created.email"));
    }

    // One audit entry naming the actor and exactly what changed.
    let (actor, old_value, new_value): (Option<String>, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT actor_id, old_value, new_value FROM audit_logs \
             WHERE action = 'update_notification_settings'",
        )
        .fetch_one(h.pool())
        .await
        .expect("exactly one audit row");
    assert_eq!(actor.as_deref(), Some(admin.member_id.to_string().as_str()));
    let (old_value, new_value) = (old_value.unwrap(), new_value.unwrap());
    assert!(old_value.contains("notifications.admin_email_mode=all_admins"));
    assert!(new_value.contains("notifications.admin_email_mode=custom"));
    assert!(new_value.contains("membership.reminder_days_before=14"));
    assert!(new_value.contains("notifications.welcome_email.email=false"));
    assert!(
        !new_value.contains("notifications.submission_created.email"),
        "unchanged settings are not in the diff: {new_value}"
    );

    // Saving the same thing again changes nothing and audits nothing.
    let form = without(form, "org.name");
    let (status, html) = h.post(&admin, Some(&admin.csrf), &borrowed(&form)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("No changes to save."));
    assert_eq!(h.audit_count("update_notification_settings").await, 1);
}

#[tokio::test]
async fn invalid_input_saves_nothing_and_keeps_what_was_typed() {
    let h = harness().await;
    let admin = h.admin().await;
    let before = h.all_notification_settings().await;

    struct Case {
        field: &'static str,
        value: &'static str,
        expect_message: &'static str,
    }
    let cases = [
        Case {
            field: "admin_email_custom",
            value: "treasurer@club.test, not-an-address",
            expect_message: "is not a valid email address",
        },
        Case {
            field: "admin_email_custom",
            value: "a@club.test\r\nBcc: evil@evil.test",
            expect_message: "Addresses must be on one line",
        },
        Case {
            field: "admin_email_custom",
            value: "Treasurer <treasurer@club.test>",
            expect_message: "is not a single email address",
        },
        Case {
            field: "admin_email_custom",
            value: "admin@example.com",
            expect_message: "placeholder address",
        },
        Case {
            field: "admin_email_custom",
            value: "",
            expect_message: "Enter at least one address",
        },
        Case {
            field: "dues_reminder_days",
            value: "0",
            expect_message:
                "Dues reminder lead time must be a whole number of days between 1 and 90",
        },
        Case {
            field: "dues_reminder_days",
            value: "91",
            expect_message: "between 1 and 90",
        },
        Case {
            field: "dues_reminder_days",
            value: "seven",
            expect_message: "between 1 and 90",
        },
        Case {
            field: "event_reminder_hours",
            value: "337",
            expect_message:
                "Event reminder lead time must be a whole number of hours between 1 and 336",
        },
        Case {
            field: "event_reminder_hours",
            value: "-3",
            expect_message: "between 1 and 336",
        },
        Case {
            field: "event_reminder_hours",
            value: "",
            expect_message: "between 1 and 336",
        },
        Case {
            field: "admin_email_mode",
            value: "everyone_on_earth",
            expect_message: "Choose who receives admin notification emails",
        },
    ];

    for case in cases {
        // A valid change rides along with the invalid one; all-or-nothing
        // means it must not be saved either.
        let form = with(default_form(), "admin_email_mode", "custom");
        let form = with(form, "admin_email_custom", "ok@club.test");
        let form = with(form, "dues_reminder_days", "21");
        let form = without(form, "notifications.refund_issued.email");
        let form = with(form, case.field, case.value);

        let (status, html) = h.post(&admin, Some(&admin.csrf), &borrowed(&form)).await;
        let label = format!("{}={:?}", case.field, case.value);
        assert_eq!(status, StatusCode::OK, "{label}: re-renders the page");
        assert!(
            html.contains("Nothing was saved."),
            "{label}: says nothing was saved"
        );
        assert!(
            html.contains(case.expect_message),
            "{label}: expected \"{}\" in the error",
            case.expect_message
        );
        assert!(!html.contains("Notification settings saved."));
        assert_eq!(
            h.all_notification_settings().await,
            before,
            "{label}: nothing may be written"
        );

        // The page keeps what was entered, not what is stored.
        assert!(
            !is_checked(&html, "notifications.refund_issued.email"),
            "{label}: the unticked box stays unticked"
        );
        if case.field != "dues_reminder_days" {
            assert!(
                input_tag(&html, "dues_reminder_days").contains("value=\"21\""),
                "{label}: the typed number is kept"
            );
        }
        if case.field == "admin_email_custom" && !case.value.contains('\r') {
            let escaped = case.value.replace('<', "&lt;").replace('>', "&gt;");
            assert!(
                input_tag(&html, "admin_email_custom").contains(&format!("value=\"{escaped}\"")),
                "{label}: the typed addresses are kept (escaped): {}",
                input_tag(&html, "admin_email_custom")
            );
        }
        assert!(
            !html.contains("<treasurer@club.test>"),
            "{label}: submitted text is never echoed unescaped"
        );
    }
    assert_eq!(h.audit_count("update_notification_settings").await, 0);
}

// ---------------------------------------------------------------------
// Send test notification
// ---------------------------------------------------------------------

async fn press_test(h: &H, admin: &Session) -> (StatusCode, String) {
    h.send(
        Request::builder()
            .method("POST")
            .uri(TEST_ENDPOINT)
            .header(header::COOKIE, &admin.cookie)
            .header("X-CSRF-Token", &admin.csrf)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn the_test_button_reports_each_channel_and_who_it_reached() {
    let h = harness().await;
    let admin = h.admin().await;
    h.session("bo", true, true).await;
    // Switched-off kinds do not stop the test: it checks delivery.
    sqlx::query("UPDATE app_settings SET value = 'false' WHERE key LIKE 'notifications.%.email'")
        .execute(h.pool())
        .await
        .unwrap();

    let (status, html) = press_test(&h, &admin).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.starts_with("<div id=\"notification-test-result\">"),
        "the fragment replaces the swap target: {html}"
    );
    assert!(html.contains("Email: sent to "), "{html}");
    assert!(html.contains("ada@club.test") && html.contains("bo@club.test"));
    assert!(
        html.contains("Discord: not sent, because the Discord integration is disabled."),
        "{html}"
    );

    let sent = h.sender.sent.lock().unwrap().clone();
    let mut to: Vec<&str> = sent.iter().map(|m| m.to.as_str()).collect();
    to.sort();
    assert_eq!(to, vec!["ada@club.test", "bo@club.test"]);
    assert_eq!(sent[0].subject, "[Coterie] Test notification");
    assert!(sent[0].text_body.contains("This is a test"));

    assert_eq!(h.audit_count("send_test_notification").await, 1);
    assert_eq!(h.setting("notifications.last_test_ok").await, "true");
    let (_, page) = h.get(Some(&admin)).await;
    assert!(page.contains("✓ succeeded"), "the status card remembers it");
}

#[tokio::test]
async fn the_test_button_says_when_nobody_would_be_emailed() {
    let h = harness().await;
    let admin = h.admin().await;
    sqlx::query(
        "UPDATE app_settings SET value = 'contact_email' \
         WHERE key = 'notifications.admin_email_mode'",
    )
    .execute(h.pool())
    .await
    .unwrap();

    let (status, html) = press_test(&h, &admin).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains(
            "Email: not sent. No one will receive admin emails: the organization contact \
             email is not usable."
        ),
        "{html}"
    );
    assert!(h.sender.sent.lock().unwrap().is_empty());
    assert_eq!(h.setting("notifications.last_test_ok").await, "false");
    let (_, page) = h.get(Some(&admin)).await;
    assert!(page.contains("✗ failed"));
}
