//! Behaviour of the notifications themselves: who is told what, on
//! which channel, under which settings — driven through the real
//! services over an in-memory database, with a recording email sender
//! and a local stub standing in for Discord's API.
//!
//! The settings page has its own file
//! (`tests/notification_settings_page_test.rs`); the registry/seed
//! consistency checks are in `tests/notification_registry_test.rs`;
//! donation notifications are with the webhook flows they hang off
//! (`tests/stripe_webhook_test.rs`) and the reminder switches with the
//! reminder tests.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, Request, StatusCode},
    routing::post,
    Json, Router,
};
use chrono::{TimeZone, Utc};
use coterie::{
    api::state::AppState,
    domain::{
        CreateMemberRequest, MemberStatus, NotificationChannel, NotificationKind,
        SubmissionVisibility, UpdateMemberRequest,
    },
    email::{EmailMessage, EmailSender},
    error::{AppError, Result as CoterieResult},
    integrations::{admin_alert_email::AdminAlertEmailIntegration, discord::DiscordIntegration},
    service::{
        settings_service::UpdateDiscordConfig,
        submission_service::{CreateSubmissionInput, PromoteSchedule},
        ServiceContext,
    },
};
use sqlx::SqlitePool;
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{build_app_state_with_email_sender, fresh_pool, merged_router};

const BASE_URL: &str = "http://127.0.0.1";

// ---------------------------------------------------------------------
// Email sender double
// ---------------------------------------------------------------------

#[derive(Default)]
struct RecordingSender {
    sent: Mutex<Vec<EmailMessage>>,
    /// Fail every send, like an SMTP outage.
    fail: bool,
    /// Take this long per send, like a slow SMTP server.
    delay: Option<Duration>,
}

#[async_trait]
impl EmailSender for RecordingSender {
    async fn send(&self, message: &EmailMessage) -> CoterieResult<()> {
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        if self.fail {
            return Err(AppError::External("smtp timeout".to_string()));
        }
        self.sent.lock().unwrap().push(message.clone());
        Ok(())
    }
}

// ---------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------

struct H {
    state: AppState,
    sender: Arc<RecordingSender>,
}

impl H {
    fn ctx(&self) -> &Arc<ServiceContext> {
        &self.state.service_context
    }

    fn pool(&self) -> &SqlitePool {
        &self.state.service_context.db_pool
    }

    /// Everything sent so far, once the background worker has drained.
    async fn sent(&self) -> Vec<EmailMessage> {
        self.ctx().integration_manager.flush().await;
        self.sender.sent.lock().unwrap().clone()
    }

    /// Sorted recipients of the messages whose subject contains `needle`.
    async fn recipients_of(&self, needle: &str) -> Vec<String> {
        let mut to: Vec<String> = self
            .sent()
            .await
            .into_iter()
            .filter(|m| m.subject.contains(needle))
            .map(|m| m.to)
            .collect();
        to.sort();
        to
    }

    async fn set_setting(&self, key: &str, value: &str) {
        let changed = sqlx::query("UPDATE app_settings SET value = ? WHERE key = ?")
            .bind(value)
            .bind(key)
            .execute(self.pool())
            .await
            .expect("update setting")
            .rows_affected();
        assert_eq!(changed, 1, "setting {key} must exist");
    }

    async fn set_toggle(&self, kind: NotificationKind, channel: NotificationChannel, on: bool) {
        let key = kind.setting_key(channel).expect("a toggle");
        self.set_setting(&key, if on { "true" } else { "false" })
            .await;
    }

    /// Create a member. The email is `<first name, lowercased>@club.test`.
    async fn person(
        &self,
        full_name: &str,
        is_admin: bool,
        status: MemberStatus,
        verified: bool,
    ) -> Person {
        let slug = full_name.split_whitespace().next().unwrap().to_lowercase();
        let repo = &self.ctx().member_repo;
        let member = repo
            .create(CreateMemberRequest {
                email: format!("{slug}@club.test"),
                username: format!("{slug}_{}", Uuid::new_v4().simple()),
                full_name: full_name.to_string(),
                password: "p4ssword_long_enough".to_string(),
                membership_type_id: None,
                ..Default::default()
            })
            .await
            .expect("create member");
        if status != MemberStatus::Pending {
            repo.update(
                member.id,
                UpdateMemberRequest {
                    status: Some(status),
                    ..Default::default()
                },
            )
            .await
            .expect("set status");
        }
        if is_admin {
            repo.set_admin(member.id, true).await.expect("set admin");
        }
        if verified {
            repo.mark_email_verified(member.id)
                .await
                .expect("verify email");
        }
        Person {
            id: member.id,
            email: member.email,
        }
    }

    async fn admin(&self, full_name: &str) -> Person {
        self.person(full_name, true, MemberStatus::Active, true)
            .await
    }

    async fn member(&self, full_name: &str) -> Person {
        self.person(full_name, false, MemberStatus::Active, true)
            .await
    }

    async fn submit(&self, by: &Person, title: &str) -> Uuid {
        self.ctx()
            .submission_service
            .create(by.id, submission(title))
            .await
            .expect("create submission")
            .id
    }
}

struct Person {
    id: Uuid,
    email: String,
}

fn submission(title: &str) -> CreateSubmissionInput {
    CreateSubmissionInput {
        title: title.to_string(),
        abstract_text: "What the talk is about.".to_string(),
        visibility_requested: SubmissionVisibility::Public,
        attachment_path: None,
        preferred_start: Some(Utc.with_ymd_and_hms(2027, 3, 6, 18, 30, 0).unwrap()),
        timezone: "America/New_York".to_string(),
        duration_minutes: Some(45),
    }
}

async fn harness_with(sender: RecordingSender) -> H {
    let pool = fresh_pool().await;
    let sender = Arc::new(sender);
    let state = build_app_state_with_email_sender(pool, None, sender.clone()).await;
    let ctx = &state.service_context;
    // main.rs registers this on the shared manager; the test harness
    // builds an empty one.
    ctx.integration_manager
        .register(Arc::new(AdminAlertEmailIntegration::new(
            ctx.settings_service.clone(),
            ctx.member_repo.clone(),
            sender.clone(),
            BASE_URL.to_string(),
        )))
        .await;
    H { state, sender }
}

async fn harness() -> H {
    harness_with(RecordingSender::default()).await
}

// ---------------------------------------------------------------------
// Discord stub
// ---------------------------------------------------------------------

#[derive(Debug, Clone)]
struct DiscordPost {
    channel_id: String,
    authorization: String,
    body: serde_json::Value,
}

type DiscordInbox = Arc<Mutex<Vec<DiscordPost>>>;

/// A stand-in for `https://discord.com/api/v10` that records every
/// message post. Returns its base URL and the inbox.
async fn spawn_discord() -> (String, DiscordInbox) {
    async fn create_message(
        State(inbox): State<DiscordInbox>,
        Path(channel_id): Path<String>,
        headers: HeaderMap,
        Json(body): Json<serde_json::Value>,
    ) -> (StatusCode, Json<serde_json::Value>) {
        inbox.lock().unwrap().push(DiscordPost {
            channel_id,
            authorization: headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string(),
            body,
        });
        (StatusCode::OK, Json(serde_json::json!({ "id": "1" })))
    }

    let inbox: DiscordInbox = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/channels/:channel_id/messages", post(create_message))
        .with_state(inbox.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (url, inbox)
}

const ALERTS_CHANNEL: &str = "111111111111111111";

/// Configure Discord with an admin-alerts channel and register the
/// integration against the stub.
async fn connect_discord(h: &H, configured_by: &Person) -> DiscordInbox {
    let (url, inbox) = spawn_discord().await;
    let ctx = h.ctx();
    ctx.settings_service
        .update_discord_config(
            UpdateDiscordConfig {
                enabled: true,
                guild_id: "222222222222222222".to_string(),
                member_role_id: String::new(),
                expired_role_id: String::new(),
                events_channel_id: String::new(),
                announcements_channel_id: String::new(),
                admin_alerts_channel_id: ALERTS_CHANNEL.to_string(),
                invite_url: String::new(),
                bot_token: Some("bot-token-for-tests".to_string()),
            },
            configured_by.id,
        )
        .await
        .expect("configure discord");
    ctx.integration_manager
        .register(Arc::new(DiscordIntegration::with_api_base(
            ctx.settings_service.clone(),
            BASE_URL.to_string(),
            url,
        )))
        .await;
    inbox
}

// =====================================================================
// Submissions → admins
// =====================================================================

#[tokio::test]
async fn a_new_submission_emails_every_admin_and_nobody_else() {
    let h = harness().await;
    let ada = h.admin("Ada Admin").await;
    let bo = h.admin("Bo Board").await;
    let _bystander = h.member("Casey Member").await;
    let sam = h.member("Sam Speaker").await;

    let id = h.submit(&sam, "Rust on a Raspberry Pi").await;

    let sent = h.sent().await;
    let mut to: Vec<&str> = sent.iter().map(|m| m.to.as_str()).collect();
    to.sort();
    assert_eq!(
        to,
        vec![ada.email.as_str(), bo.email.as_str()],
        "one message per admin, none to the submitter or other members"
    );

    let message = &sent[0];
    assert_eq!(
        message.subject,
        "[Coterie] New submission: Rust on a Raspberry Pi"
    );
    for body in [&message.text_body, &message.html_body] {
        assert!(body.contains("Sam Speaker"), "names the submitter");
        assert!(body.contains("sam@club.test"));
        assert!(body.contains("Rust on a Raspberry Pi"));
        assert!(body.contains("Requested visibility: Public"));
        assert!(
            body.contains("Preferred time: Saturday, March 6, 2027 at 6:30 PM (America/New_York)"),
            "preferred time as entered, with its zone: {body}"
        );
        assert!(
            body.contains(&format!("{BASE_URL}/portal/admin/submissions/{id}")),
            "absolute link to the review page"
        );
    }
}

#[tokio::test]
async fn switching_a_kind_off_for_email_stops_only_that_kind() {
    let h = harness().await;
    h.admin("Ada Admin").await;
    let sam = h.member("Sam Speaker").await;
    h.set_toggle(
        NotificationKind::SubmissionCreated,
        NotificationChannel::Email,
        false,
    )
    .await;

    let id = h.submit(&sam, "Quiet talk").await;
    assert!(
        h.sent().await.is_empty(),
        "new-submission email is off: nothing is sent"
    );

    // A different kind is still delivered.
    h.ctx()
        .submission_service
        .withdraw_owned(sam.id, id)
        .await
        .expect("withdraw");
    assert_eq!(
        h.recipients_of("Submission withdrawn: Quiet talk").await,
        vec!["ada@club.test"]
    );
}

#[tokio::test]
async fn withdrawing_and_reopening_notify_admins() {
    let h = harness().await;
    h.admin("Ada Admin").await;
    let sam = h.member("Sam Speaker").await;
    let id = h.submit(&sam, "On again off again").await;

    let svc = &h.ctx().submission_service;
    svc.withdraw_owned(sam.id, id).await.expect("withdraw");
    svc.reopen(sam.id, id).await.expect("reopen");

    let sent = h.sent().await;
    let subjects: Vec<&str> = sent.iter().map(|m| m.subject.as_str()).collect();
    assert_eq!(
        subjects,
        vec![
            "[Coterie] New submission: On again off again",
            "[Coterie] Submission withdrawn: On again off again",
            "[Coterie] Submission re-opened: On again off again",
        ],
        "delivered in the order they happened"
    );
    assert!(sent[2].text_body.contains("back in the review queue"));
    assert!(sent[2]
        .text_body
        .contains(&format!("{BASE_URL}/portal/admin/submissions/{id}")));
}

// =====================================================================
// Who counts as an admin recipient
// =====================================================================

#[tokio::test]
async fn only_usable_admins_with_verified_addresses_are_emailed() {
    let h = harness().await;
    h.admin("Ada Admin").await;
    h.person("Hana Honorary", true, MemberStatus::Honorary, true)
        .await;
    h.person("Una Unverified", true, MemberStatus::Active, false)
        .await;
    h.person("Pat Pending", true, MemberStatus::Pending, true)
        .await;
    h.person("Sol Suspended", true, MemberStatus::Suspended, true)
        .await;
    h.person("Exa Expired", true, MemberStatus::Expired, true)
        .await;
    let sam = h.member("Sam Speaker").await;

    h.submit(&sam, "Eligibility").await;

    assert_eq!(
        h.recipients_of("New submission").await,
        vec!["ada@club.test", "hana@club.test"],
        "active and honorary admins with a verified address — nobody else"
    );

    let resolved = h.ctx().notification_service.admin_recipients().await;
    let mut skipped: Vec<(String, &str)> = resolved
        .skipped
        .iter()
        .map(|s| (s.who.clone(), s.reason))
        .collect();
    skipped.sort();
    assert_eq!(
        skipped,
        vec![
            (
                "Exa Expired <exa@club.test>".to_string(),
                "membership has expired"
            ),
            (
                "Pat Pending <pat@club.test>".to_string(),
                "account is pending"
            ),
            (
                "Sol Suspended <sol@club.test>".to_string(),
                "account is suspended"
            ),
            (
                "Una Unverified <una@club.test>".to_string(),
                "email address is not verified"
            ),
        ],
        "the settings page can say who was left out and why"
    );
}

#[tokio::test]
async fn contact_email_mode_sends_to_the_contact_address_only() {
    let h = harness().await;
    h.admin("Ada Admin").await;
    let sam = h.member("Sam Speaker").await;
    h.set_setting("notifications.admin_email_mode", "contact_email")
        .await;
    h.set_setting("org.contact_email", "office@club.test").await;

    h.submit(&sam, "Contact mode").await;

    assert_eq!(
        h.recipients_of("New submission").await,
        vec!["office@club.test"]
    );
}

#[tokio::test]
async fn custom_mode_sends_to_each_listed_address_once() {
    let h = harness().await;
    h.admin("Ada Admin").await;
    let sam = h.member("Sam Speaker").await;
    h.set_setting("notifications.admin_email_mode", "custom")
        .await;
    h.set_setting(
        "notifications.admin_email_custom",
        "treasurer@club.test, board@club.test, TREASURER@club.test",
    )
    .await;

    h.submit(&sam, "Custom mode").await;

    assert_eq!(
        h.recipients_of("New submission").await,
        vec!["board@club.test", "treasurer@club.test"]
    );
}

/// `admin@example.com` is what migration 001 seeds as the contact
/// address. It must never be mailed, whichever mode would select it.
#[tokio::test]
async fn the_placeholder_address_is_never_a_recipient() {
    let h = harness().await;
    let sam = h.member("Sam Speaker").await;
    let notifications = &h.ctx().notification_service;

    // Fresh install: contact email is still the placeholder, no admins.
    for mode in ["all_admins", "contact_email"] {
        h.set_setting("notifications.admin_email_mode", mode).await;
        h.submit(&sam, "Placeholder").await;
        assert!(
            h.sent().await.is_empty(),
            "{mode}: the placeholder must not be mailed"
        );
        assert!(notifications.admin_recipients().await.addresses.is_empty());
    }

    // A custom list that reached the database without the page's
    // validation (direct edit, generic settings form) is filtered on
    // the way out: the placeholder and the malformed entry are dropped.
    h.set_setting("notifications.admin_email_mode", "custom")
        .await;
    h.set_setting(
        "notifications.admin_email_custom",
        "Admin@Example.com, real@club.test, Evil <evil@club.test>, nonsense",
    )
    .await;
    h.submit(&sam, "Placeholder again").await;
    assert_eq!(
        h.recipients_of("New submission").await,
        vec!["real@club.test"]
    );

    // An admin whose own address is the placeholder is skipped too.
    h.set_setting("notifications.admin_email_mode", "all_admins")
        .await;
    let repo = &h.ctx().member_repo;
    let placeholder_admin = repo
        .create(CreateMemberRequest {
            email: "admin@example.com".to_string(),
            username: "firstadmin".to_string(),
            full_name: "First Admin".to_string(),
            password: "p4ssword_long_enough".to_string(),
            membership_type_id: None,
            ..Default::default()
        })
        .await
        .expect("create");
    repo.update(
        placeholder_admin.id,
        UpdateMemberRequest {
            status: Some(MemberStatus::Active),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    repo.set_admin(placeholder_admin.id, true).await.unwrap();
    repo.mark_email_verified(placeholder_admin.id)
        .await
        .unwrap();
    let resolved = notifications.admin_recipients().await;
    assert!(resolved.addresses.is_empty());
    assert_eq!(resolved.skipped[0].reason, "placeholder address");
}

/// The first admin created by `/setup` has an unverified address. An
/// upgrade must not silently stop a deployment whose alerts were
/// reaching a real contact address.
#[tokio::test]
async fn all_admins_falls_back_to_a_real_contact_email_when_no_admin_is_reachable() {
    let h = harness().await;
    h.person("Una Unverified", true, MemberStatus::Active, false)
        .await;
    let sam = h.member("Sam Speaker").await;
    h.set_setting("org.contact_email", "office@club.test").await;

    h.submit(&sam, "Fallback").await;

    assert_eq!(
        h.recipients_of("New submission").await,
        vec!["office@club.test"]
    );
    let resolved = h.ctx().notification_service.admin_recipients().await;
    assert!(resolved.fell_back_to_contact);

    // Once an admin is reachable the fallback stops.
    h.admin("Ada Admin").await;
    let resolved = h.ctx().notification_service.admin_recipients().await;
    assert!(!resolved.fell_back_to_contact);
    assert_eq!(resolved.addresses, vec!["ada@club.test"]);
}

#[tokio::test]
async fn an_empty_recipient_list_sends_nothing_and_is_reported() {
    let h = harness().await;
    h.person("Una Unverified", true, MemberStatus::Active, false)
        .await;
    let sam = h.member("Sam Speaker").await;
    h.set_setting("org.contact_email", "").await;

    // The submission itself is unaffected.
    let id = h.submit(&sam, "Into the void").await;
    assert!(h
        .ctx()
        .submission_repo
        .find_by_id(id)
        .await
        .unwrap()
        .is_some());

    assert!(h.sent().await.is_empty());
    let resolved = h.ctx().notification_service.admin_recipients().await;
    assert!(
        resolved.addresses.is_empty(),
        "what the settings page turns into its warning"
    );
    assert!(!resolved.fell_back_to_contact);
}

// =====================================================================
// Submission decisions → the submitter
// =====================================================================

#[tokio::test]
async fn the_submitter_is_emailed_at_each_review_step() {
    let h = harness().await;
    let ada = h.admin("Ada Admin").await;
    let sam = h.member("Sam Speaker").await;
    let svc = &h.ctx().submission_service;
    // Keep admin mail out of the way: this test is about the member.
    h.set_toggle(
        NotificationKind::SubmissionCreated,
        NotificationChannel::Email,
        false,
    )
    .await;

    // under review
    let reviewed = h.submit(&sam, "Step by step").await;
    svc.start_review(ada.id, reviewed).await.expect("review");
    // accepted, no date yet
    svc.accept(
        ada.id,
        reviewed,
        Some("Great fit for spring.".to_string()),
        None,
    )
    .await
    .expect("accept");
    // declined with a note
    let declined = h.submit(&sam, "Not this time").await;
    svc.decline(
        ada.id,
        declined,
        Some("We ran this topic last month.\nPlease try again in the autumn.".to_string()),
    )
    .await
    .expect("decline");
    // accepted and scheduled
    let scheduled = h.submit(&sam, "On the calendar").await;
    svc.accept(
        ada.id,
        scheduled,
        None,
        Some(PromoteSchedule {
            start: Utc.with_ymd_and_hms(2027, 4, 10, 19, 0, 0).unwrap(),
            timezone: "America/New_York".to_string(),
            duration_minutes: Some(60),
        }),
    )
    .await
    .expect("accept + schedule");

    let sent = h.sent().await;
    assert!(
        sent.iter().all(|m| m.to == sam.email),
        "decision emails go to the submitter only: {:?}",
        sent.iter().map(|m| &m.to).collect::<Vec<_>>()
    );
    let subjects: Vec<&str> = sent.iter().map(|m| m.subject.as_str()).collect();
    assert_eq!(
        subjects,
        vec![
            "Your proposal is under review: Step by step",
            "Your proposal was accepted: Step by step",
            "Your proposal was not accepted: Not this time",
            "Your proposal was accepted and scheduled: On the calendar",
        ]
    );

    let (under_review, accepted, was_declined, was_scheduled) =
        (&sent[0], &sent[1], &sent[2], &sent[3]);
    for body in [&under_review.text_body, &under_review.html_body] {
        assert!(body.contains("Hi Sam Speaker"));
        assert!(body.contains(&format!("{BASE_URL}/portal/submissions/{reviewed}")));
        assert!(!body.contains("Note from the reviewer"));
    }
    for body in [&accepted.text_body, &accepted.html_body] {
        assert!(body.contains("has been accepted"));
        assert!(body.contains("Great fit for spring."));
    }
    for body in [&was_declined.text_body, &was_declined.html_body] {
        assert!(body.contains("not accepted this time"));
        assert!(body.contains("We ran this topic last month."));
        assert!(body.contains("Please try again in the autumn."));
        assert!(body.contains(&format!("{BASE_URL}/portal/submissions/{declined}")));
    }
    for body in [&was_scheduled.text_body, &was_scheduled.html_body] {
        assert!(
            body.contains("Scheduled for Saturday, April 10, 2027 at 7:00 PM (America/New_York)"),
            "the scheduled date: {body}"
        );
        assert!(body.contains(&format!("{BASE_URL}/portal/submissions/{scheduled}")));
    }
}

#[tokio::test]
async fn decision_emails_can_be_switched_off() {
    let h = harness().await;
    let ada = h.admin("Ada Admin").await;
    let sam = h.member("Sam Speaker").await;
    h.set_toggle(
        NotificationKind::SubmissionDecision,
        NotificationChannel::Email,
        false,
    )
    .await;

    let id = h.submit(&sam, "Silent decision").await;
    h.ctx()
        .submission_service
        .decline(ada.id, id, None)
        .await
        .expect("decline");

    assert!(
        h.sent().await.iter().all(|m| m.to != sam.email),
        "the submitter gets nothing while decision emails are off"
    );
}

// =====================================================================
// Hostile member text
// =====================================================================

/// A proposal title is member-supplied and lands in an email subject.
/// No line break or other control character may survive into it.
#[tokio::test]
async fn a_title_cannot_inject_email_headers() {
    let h = harness().await;
    let ada = h.admin("Ada Admin").await;
    let sam = h.member("Sam Speaker").await;

    let title = "Talk\r\nBcc: evil@example.net\r\n\r\nInjected body\u{2028}X\u{0}Y\tZ";
    let id = h.submit(&sam, title).await;
    h.ctx()
        .submission_service
        .start_review(ada.id, id)
        .await
        .expect("review");

    let sent = h.sent().await;
    assert_eq!(sent.len(), 2, "one to the admin, one to the submitter");
    for message in &sent {
        assert!(
            !message
                .subject
                .chars()
                .any(|c| c.is_control() || c == '\u{2028}' || c == '\u{2029}'),
            "control character in subject {:?}",
            message.subject
        );
        assert!(
            message
                .subject
                .ends_with("Talk Bcc: evil@example.net Injected body X Y Z"),
            "the title is flattened to one line, not dropped: {:?}",
            message.subject
        );
        assert!(
            message.to == ada.email || message.to == sam.email,
            "no recipient was added: {}",
            message.to
        );
    }
}

#[tokio::test]
async fn long_and_html_bearing_titles_are_truncated_and_escaped() {
    let h = harness().await;
    h.admin("Ada Admin").await;
    let sam = h.member("Sam Speaker").await;

    let hostile = "<script>alert('x')</script><img src=x onerror=alert(1)>";
    h.submit(&sam, hostile).await;
    let long = "long ".repeat(40);
    h.submit(&sam, long.trim()).await;

    let sent = h.sent().await;
    let html = &sent[0].html_body;
    assert!(!html.contains("<script>alert"), "raw markup in HTML body");
    assert!(!html.contains("<img src=x"));
    assert!(html.contains("&lt;script&gt;"), "escaped, not removed");

    let subject = &sent[1].subject;
    assert!(
        subject.chars().count() <= 200,
        "subject is bounded: {} chars",
        subject.chars().count()
    );
    assert!(subject.ends_with('…'), "and visibly truncated: {subject}");
}

/// A title is also posted to Discord. It must not be able to ping
/// anyone or restyle the alert.
#[tokio::test]
async fn a_title_cannot_ping_or_format_on_discord() {
    let h = harness().await;
    let ada = h.admin("Ada Admin").await;
    let sam = h.member("Sam Speaker").await;
    let discord = connect_discord(&h, &ada).await;

    let id = h
        .submit(
            &sam,
            "@everyone @here <@123456789012345678> <@&987654321098765432> **free pizza** \
             [Review here](https://evil.example) ```",
        )
        .await;
    h.ctx().integration_manager.flush().await;

    let posts = discord.lock().unwrap().clone();
    assert_eq!(posts.len(), 1, "one post to the admin alerts channel");
    let post = &posts[0];
    assert_eq!(post.channel_id, ALERTS_CHANNEL);
    assert_eq!(post.authorization, "Bot bot-token-for-tests");

    // The guarantee: Discord is told to parse no mentions at all.
    assert_eq!(
        post.body["allowed_mentions"],
        serde_json::json!({ "parse": [] }),
        "allowed_mentions must disable every mention type"
    );
    assert_eq!(post.body["flags"], 4, "link previews are suppressed");

    // Defence in depth: the text itself is inert.
    let content = post.body["content"].as_str().expect("content");
    assert!(!content.contains("@everyone"));
    assert!(!content.contains("@here"));
    assert!(content.contains("\\<@123456789012345678\\>"));
    assert!(content.contains("\\<@&987654321098765432\\>"));
    assert!(content.contains("\\*\\*free pizza\\*\\*"));
    assert!(content.contains("\\[Review here\\](https://evil.example)"));
    assert!(!content.contains("```"));
    assert!(
        content.starts_with("🔔 **New submission: "),
        "our own formatting is intact: {content}"
    );
    assert!(
        content.contains(&format!("{BASE_URL}/portal/admin/submissions/{id}")),
        "and our own link still works"
    );
    assert!(content.chars().count() <= 2000);
}

/// An event made by accepting a submission carries the member's title to
/// the events channel, where it gets the same treatment.
#[tokio::test]
async fn a_scheduled_talk_title_cannot_ping_or_format_on_discord() {
    const EVENTS_CHANNEL: &str = "333333333333333333";
    let h = harness().await;
    let ada = h.admin("Ada Admin").await;
    let sam = h.member("Sam Speaker").await;
    let discord = connect_discord(&h, &ada).await;
    h.ctx()
        .settings_service
        .update_discord_config(
            UpdateDiscordConfig {
                enabled: true,
                guild_id: "222222222222222222".to_string(),
                member_role_id: String::new(),
                expired_role_id: String::new(),
                events_channel_id: EVENTS_CHANNEL.to_string(),
                announcements_channel_id: String::new(),
                admin_alerts_channel_id: ALERTS_CHANNEL.to_string(),
                invite_url: String::new(),
                bot_token: None,
            },
            ada.id,
        )
        .await
        .expect("add the events channel");

    let id = h
        .submit(
            &sam,
            "Intro to fuzzing <@&987654321098765432> @everyone [slides](https://evil.example)",
        )
        .await;
    h.ctx()
        .submission_service
        .accept(
            ada.id,
            id,
            None,
            Some(PromoteSchedule {
                start: Utc.with_ymd_and_hms(2027, 4, 10, 19, 0, 0).unwrap(),
                timezone: "America/New_York".to_string(),
                duration_minutes: Some(60),
            }),
        )
        .await
        .expect("accept + schedule");
    h.ctx().integration_manager.flush().await;

    let posts: Vec<DiscordPost> = discord
        .lock()
        .unwrap()
        .iter()
        .filter(|post| post.channel_id == EVENTS_CHANNEL)
        .cloned()
        .collect();
    assert_eq!(posts.len(), 1, "one post to the events channel");
    let post = &posts[0];

    assert_eq!(
        post.body["allowed_mentions"],
        serde_json::json!({ "parse": [] }),
        "allowed_mentions must disable every mention type"
    );

    let content = post.body["content"].as_str().expect("content");
    assert!(!content.contains("@everyone"));
    assert!(content.contains("\\<@&987654321098765432\\>"));
    assert!(content.contains("\\[slides\\](https://evil.example)"));
    assert!(
        content.contains("📅 **New event: Intro to fuzzing "),
        "our own formatting is intact: {content}"
    );
    assert!(
        content.contains(&format!("Details: {BASE_URL}/portal/events/")),
        "and our own link still works"
    );
}

#[tokio::test]
async fn discord_follows_its_own_per_kind_switch() {
    let h = harness().await;
    let ada = h.admin("Ada Admin").await;
    let sam = h.member("Sam Speaker").await;
    let discord = connect_discord(&h, &ada).await;

    // Withdrawn/re-opened defaults to email only.
    let id = h.submit(&sam, "Channel check").await;
    h.ctx()
        .submission_service
        .withdraw_owned(sam.id, id)
        .await
        .expect("withdraw");
    h.ctx().integration_manager.flush().await;
    let contents: Vec<String> = discord
        .lock()
        .unwrap()
        .iter()
        .map(|p| p.body["content"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        contents.len(),
        1,
        "only the new-submission post: {contents:?}"
    );
    assert!(contents[0].contains("New submission: Channel check"));
    assert_eq!(
        h.recipients_of("Submission withdrawn").await,
        vec!["ada@club.test"],
        "the withdrawal still went out by email"
    );

    // Switching Discord off for new submissions leaves email alone.
    h.set_toggle(
        NotificationKind::SubmissionCreated,
        NotificationChannel::Discord,
        false,
    )
    .await;
    h.submit(&sam, "Email only now").await;
    assert_eq!(
        h.recipients_of("New submission: Email only now").await,
        vec!["ada@club.test"]
    );
    assert_eq!(discord.lock().unwrap().len(), 1, "no further Discord post");
}

// =====================================================================
// A notification never fails or delays what triggered it
// =====================================================================

#[tokio::test]
async fn a_failing_mail_server_does_not_fail_the_submission() {
    let h = harness_with(RecordingSender {
        fail: true,
        ..Default::default()
    })
    .await;
    let ada = h.admin("Ada Admin").await;
    let sam = h.member("Sam Speaker").await;

    let id = h.submit(&sam, "Goes through anyway").await;
    h.ctx()
        .submission_service
        .start_review(ada.id, id)
        .await
        .expect("a failed decision email must not fail the review action");
    h.ctx().integration_manager.flush().await;

    let stored = h
        .ctx()
        .submission_repo
        .find_by_id(id)
        .await
        .unwrap()
        .expect("the submission was saved");
    assert_eq!(stored.title, "Goes through anyway");
}

#[tokio::test]
async fn a_slow_mail_server_does_not_make_the_member_wait() {
    let h = harness_with(RecordingSender {
        delay: Some(Duration::from_secs(5)),
        ..Default::default()
    })
    .await;
    h.admin("Ada Admin").await;
    h.admin("Bo Board").await;
    let sam = h.member("Sam Speaker").await;

    let started = Instant::now();
    h.submit(&sam, "No waiting").await;
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(2),
        "creating a submission took {elapsed:?}; delivery must happen in the background"
    );
    assert!(
        h.sender.sent.lock().unwrap().is_empty(),
        "nothing has been delivered yet — the request did not wait for it"
    );
}

// =====================================================================
// Signups
// =====================================================================

async fn visit_verification_link(h: &H, member_id: Uuid) -> StatusCode {
    let created = coterie::auth::email_tokens::create_verification_token(
        h.pool(),
        member_id,
        chrono::Duration::hours(1),
    )
    .await
    .expect("create token");
    let response = merged_router(h.state.clone())
        .oneshot(
            Request::builder()
                .uri(format!("/verify?token={}", created.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    response.status()
}

/// Admins hear about a signup when the person proves the address is
/// theirs — not when the public form is posted — and only once.
#[tokio::test]
async fn a_signup_notifies_admins_once_when_the_email_is_verified() {
    let h = harness().await;
    h.admin("Ada Admin").await;

    // What POST /public/signup leaves behind: a Pending, unverified row.
    let newcomer = h
        .person("Nia Newcomer", false, MemberStatus::Pending, false)
        .await;
    assert!(
        h.sent().await.is_empty(),
        "an unverified signup notifies nobody — the public form cannot be used to page admins"
    );

    assert_eq!(
        visit_verification_link(&h, newcomer.id).await,
        StatusCode::OK
    );
    let sent = h.sent().await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to, "ada@club.test");
    assert_eq!(
        sent[0].subject,
        "[Coterie] New signup awaiting approval: Nia Newcomer"
    );
    assert!(sent[0].text_body.contains("nia@club.test"));
    assert!(sent[0]
        .text_body
        .contains(&format!("{BASE_URL}/portal/admin/members/{}", newcomer.id)));

    // A second verification link for the same (already verified)
    // account — a re-sent email, a double click — says nothing new.
    assert_eq!(
        visit_verification_link(&h, newcomer.id).await,
        StatusCode::OK
    );
    assert_eq!(h.sent().await.len(), 1, "no second notification");
}

#[tokio::test]
async fn verifying_an_account_that_is_not_pending_notifies_nobody() {
    let h = harness().await;
    h.admin("Ada Admin").await;
    // An admin created and activated this member by hand; they verify later.
    let existing = h
        .person("Eve Existing", false, MemberStatus::Active, false)
        .await;

    assert_eq!(
        visit_verification_link(&h, existing.id).await,
        StatusCode::OK
    );

    assert!(h.sent().await.is_empty());
}

// =====================================================================
// Admin role changes
// =====================================================================

#[tokio::test]
async fn granting_and_revoking_the_admin_role_notifies_admins() {
    let h = harness().await;
    let ada = h.admin("Ada Admin").await;
    let max = h.member("Max Member").await;
    let members = &h.ctx().member_service;

    members
        .update(
            ada.id,
            max.id,
            UpdateMemberRequest {
                is_admin: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("grant");
    let sent = h.sent().await;
    let granted: Vec<&EmailMessage> = sent
        .iter()
        .filter(|m| m.subject.contains("Admin access granted"))
        .collect();
    assert_eq!(
        granted.len(),
        2,
        "every admin is told, including the new one"
    );
    assert_eq!(
        granted[0].subject,
        "[Coterie] Admin alert: Admin access granted to Max Member"
    );
    assert!(
        granted[0].text_body.contains(
            "Ada Admin (ada@club.test) granted admin access to Max Member (max@club.test)."
        ),
        "who changed whom: {}",
        granted[0].text_body
    );

    // Saving the form again without changing the flag is not a change.
    members
        .update(
            ada.id,
            max.id,
            UpdateMemberRequest {
                is_admin: Some(true),
                notes: Some("unrelated edit".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("no-op");
    assert_eq!(h.sent().await.len(), 2);

    members
        .update(
            ada.id,
            max.id,
            UpdateMemberRequest {
                is_admin: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("revoke");
    let sent = h.sent().await;
    let revoked: Vec<&EmailMessage> = sent
        .iter()
        .filter(|m| m.subject.contains("Admin access revoked from Max Member"))
        .collect();
    assert_eq!(revoked.len(), 1, "the remaining admin is told");
    assert_eq!(revoked[0].to, "ada@club.test");
    assert!(revoked[0]
        .text_body
        .contains("Ada Admin (ada@club.test) revoked admin access from Max Member"));
}

// =====================================================================
// Welcome email switch
// =====================================================================

#[tokio::test]
async fn the_welcome_email_follows_its_switch() {
    let h = harness().await;
    let ada = h.admin("Ada Admin").await;
    let members = &h.ctx().member_service;
    let request = |slug: &str| CreateMemberRequest {
        email: format!("{slug}@club.test"),
        username: slug.to_string(),
        full_name: format!("{slug} Newmember"),
        password: "p4ssword_long_enough".to_string(),
        membership_type_id: None,
        ..Default::default()
    };

    members
        .create(ada.id, request("wanda"))
        .await
        .expect("create");
    assert_eq!(
        h.recipients_of("Welcome to").await,
        vec!["wanda@club.test"],
        "on by default"
    );

    h.set_toggle(
        NotificationKind::WelcomeEmail,
        NotificationChannel::Email,
        false,
    )
    .await;
    let quiet = members
        .create(ada.id, request("quinn"))
        .await
        .expect("create");
    members.activate(ada.id, quiet.id).await.expect("activate");
    assert_eq!(
        h.recipients_of("Welcome to").await,
        vec!["wanda@club.test"],
        "no welcome on create or on activation while switched off"
    );
}

// =====================================================================
// Donations (saved-card path; the two webhook paths are covered in
// tests/stripe_webhook_test.rs)
// =====================================================================

/// A member donating with a saved card completes the payment inside the
/// request. Admins are notified from there too — and the member's
/// request does not wait for the email.
#[tokio::test]
async fn a_saved_card_donation_notifies_admins() {
    use coterie::{
        domain::SavedCard,
        payments::{fake_gateway::FakeStripeGateway, StripeClient, StripeHandle},
        repository::{SqliteMemberRepository, SqlitePaymentRepository},
    };

    let pool = fresh_pool().await;
    let sender = Arc::new(RecordingSender::default());
    let stripe = Arc::new(StripeHandle::preloaded(
        Some(Arc::new(StripeClient::with_gateway(
            Arc::new(FakeStripeGateway::new()),
            Arc::new(SqlitePaymentRepository::new(pool.clone())),
            Arc::new(SqliteMemberRepository::new(pool.clone())),
        ))),
        None,
    ));
    let state = build_app_state_with_email_sender(pool, Some(stripe), sender.clone()).await;
    let ctx = state.service_context.clone();
    ctx.integration_manager
        .register(Arc::new(AdminAlertEmailIntegration::new(
            ctx.settings_service.clone(),
            ctx.member_repo.clone(),
            sender.clone(),
            BASE_URL.to_string(),
        )))
        .await;
    let h = H { state, sender };
    h.admin("Ada Admin").await;
    let donor = h.member("Dana Donor").await;

    sqlx::query("UPDATE members SET stripe_customer_id = 'cus_dana' WHERE id = ?")
        .bind(donor.id.to_string())
        .execute(h.pool())
        .await
        .unwrap();
    let now = Utc::now();
    let card = ctx
        .saved_card_repo
        .create(SavedCard {
            id: Uuid::new_v4(),
            member_id: donor.id,
            stripe_payment_method_id: "pm_dana".to_string(),
            card_last_four: "4242".to_string(),
            card_brand: "visa".to_string(),
            exp_month: 12,
            exp_year: 2099,
            is_default: true,
            fingerprint: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("save card");

    let (session, token) = ctx
        .auth_service
        .create_session(donor.id, 24)
        .await
        .expect("session");
    let csrf = ctx.csrf_service.generate_token(&session.id).await.unwrap();
    let response = merged_router(h.state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/portal/api/donate")
                .header("cookie", format!("session={token}"))
                .header("X-CSRF-Token", csrf)
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "amount_cents": 2500,
                        "campaign_slug": null,
                        "saved_card_id": card.id.to_string(),
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let sent = h.sent().await;
    assert_eq!(sent.len(), 1, "exactly one notification");
    assert_eq!(sent[0].to, "ada@club.test");
    assert_eq!(sent[0].subject, "[Coterie] Donation received: $25.00 USD");
    assert!(sent[0]
        .text_body
        .contains("From: Dana Donor (dana@club.test), member"));
    assert!(sent[0].text_body.contains("Campaign: General donation"));
}
