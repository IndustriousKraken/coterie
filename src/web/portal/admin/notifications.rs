//! Admin UI for notification settings: who receives admin
//! notifications, which kinds go to which channel, the member-email
//! switches and reminder lead times, and a "send test" button.
//!
//! The grid is rendered from `NotificationKind::ALL`, so a kind added
//! to the registry appears here without touching this file or the
//! template. Validation, persistence and the audit entry live in
//! `NotificationService`; this module only maps the form to and from
//! it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use askama::Template;
use axum::{
    extract::State,
    response::{Html, IntoResponse, Response},
    Extension, Form,
};

use crate::{
    api::middleware::auth::{CurrentUser, SessionInfo},
    auth::CsrfService,
    domain::{
        ChannelRule, NotificationAudience, NotificationChannel, NotificationGroup, NotificationKind,
    },
    service::{
        notification_service::{
            policy, NotificationConfigInput, NotificationService, SaveError,
            DUES_REMINDER_DAYS_RANGE, EVENT_REMINDER_HOURS_RANGE,
        },
        settings_service::SettingsService,
    },
    web::{
        portal::admin::test_result::test_result_html,
        templates::{BaseContext, HtmlTemplate},
    },
};

const FIELD_MODE: &str = "admin_email_mode";
const FIELD_CUSTOM: &str = "admin_email_custom";
const FIELD_DUES_DAYS: &str = "dues_reminder_days";
const FIELD_EVENT_HOURS: &str = "event_reminder_hours";

/// One channel's cell in a grid row.
pub struct ChannelCell {
    /// The form field name — the toggle's setting key. Empty unless
    /// `toggle`.
    pub name: String,
    pub toggle: bool,
    pub checked: bool,
    pub always_on: bool,
}

/// A reminder lead-time number field.
pub struct LeadField {
    pub name: &'static str,
    pub label: &'static str,
    pub value: String,
    pub min: i64,
    pub max: i64,
}

pub struct KindRow {
    pub label: &'static str,
    pub email: ChannelCell,
    pub discord: ChannelCell,
}

pub struct GroupSection {
    pub label: &'static str,
    pub rows: Vec<KindRow>,
}

pub struct SkippedView {
    pub who: String,
    pub reason: &'static str,
}

#[derive(Template)]
#[template(path = "admin/notification_settings.html")]
pub struct NotificationSettingsTemplate {
    pub base: BaseContext,
    pub flash_success: Option<String>,
    pub flash_error: Option<String>,

    /// Who admin email reaches right now, under the saved settings.
    pub recipients: Vec<String>,
    pub skipped: Vec<SkippedView>,
    pub fell_back_to_contact: bool,
    pub email_configured: bool,
    /// Why Discord can't deliver admin notifications; `None` = it can.
    pub discord_gap: Option<&'static str>,
    /// Last-test status: "never", "ok", or "failed".
    pub last_test_status: String,
    pub last_test_at: String,
    pub last_test_error: String,

    pub mode: String,
    pub custom: String,
    pub contact_email: String,
    pub contact_email_usable: bool,
    pub max_custom_addresses: usize,

    pub admin_groups: Vec<GroupSection>,
    pub member_rows: Vec<KindRow>,
    pub lead_fields: Vec<LeadField>,
}

fn cell(
    kind: NotificationKind,
    channel: NotificationChannel,
    input: &NotificationConfigInput,
) -> ChannelCell {
    let rule = kind.rule(channel);
    let toggle = matches!(rule, ChannelRule::Toggle { .. });
    ChannelCell {
        name: kind.setting_key(channel).unwrap_or_default(),
        toggle,
        checked: toggle && input.enabled.contains(&(kind, channel)),
        always_on: matches!(rule, ChannelRule::AlwaysOn),
    }
}

fn row(kind: NotificationKind, input: &NotificationConfigInput) -> KindRow {
    KindRow {
        label: kind.info().label,
        email: cell(kind, NotificationChannel::Email, input),
        discord: cell(kind, NotificationChannel::Discord, input),
    }
}

fn lead_fields(input: &NotificationConfigInput) -> Vec<LeadField> {
    vec![
        LeadField {
            name: FIELD_DUES_DAYS,
            label: "Send the dues reminder this many days before dues lapse",
            value: input.dues_reminder_days.clone(),
            min: *DUES_REMINDER_DAYS_RANGE.start(),
            max: *DUES_REMINDER_DAYS_RANGE.end(),
        },
        LeadField {
            name: FIELD_EVENT_HOURS,
            label: "Send the event reminder this many hours before the event starts",
            value: input.event_reminder_hours.clone(),
            min: *EVENT_REMINDER_HOURS_RANGE.start(),
            max: *EVENT_REMINDER_HOURS_RANGE.end(),
        },
    ]
}

async fn render_page(
    notifications: &NotificationService,
    settings_service: &SettingsService,
    csrf_service: &CsrfService,
    current_user: &CurrentUser,
    session_info: &SessionInfo,
    input: NotificationConfigInput,
    flash_success: Option<String>,
    flash_error: Option<String>,
) -> Response {
    let base = BaseContext::for_member(csrf_service, current_user, session_info).await;
    let resolved = notifications.admin_recipients().await;
    let contact_email = notifications.contact_email().await;
    let contact_email_usable =
        policy::parse_address(&contact_email).is_ok() && !policy::is_placeholder(&contact_email);

    let admin_groups = NotificationGroup::ADMIN
        .into_iter()
        .map(|group| GroupSection {
            label: group.label(),
            rows: NotificationKind::ALL
                .into_iter()
                .filter(|kind| kind.info().group == group)
                .map(|kind| row(kind, &input))
                .collect(),
        })
        .collect();
    let member_rows = NotificationKind::ALL
        .into_iter()
        .filter(|kind| kind.info().audience == NotificationAudience::Member)
        .map(|kind| row(kind, &input))
        .collect();
    let lead_fields = lead_fields(&input);

    let last_test = notifications.last_test().await;
    let last_test_status = if last_test.at.is_empty() {
        "never"
    } else if last_test.ok {
        "ok"
    } else {
        "failed"
    }
    .to_string();

    HtmlTemplate(NotificationSettingsTemplate {
        base,
        flash_success,
        flash_error,
        recipients: resolved.addresses,
        skipped: resolved
            .skipped
            .into_iter()
            .map(|s| SkippedView {
                who: s.who,
                reason: s.reason,
            })
            .collect(),
        fell_back_to_contact: resolved.fell_back_to_contact,
        email_configured: settings_service.is_email_configured().await,
        discord_gap: notifications.discord_gap().await,
        last_test_status,
        last_test_at: last_test.at,
        last_test_error: last_test.error,
        mode: input.admin_email_mode,
        custom: input.admin_email_custom,
        contact_email,
        contact_email_usable,
        max_custom_addresses: policy::MAX_CUSTOM_ADDRESSES,
        admin_groups,
        member_rows,
        lead_fields,
    })
    .into_response()
}

async fn saved_input(notifications: &NotificationService) -> NotificationConfigInput {
    let config = notifications.load_config().await;
    NotificationConfigInput {
        admin_email_mode: config.admin_email_mode.as_wire().to_string(),
        admin_email_custom: config.admin_email_custom,
        enabled: config.enabled,
        dues_reminder_days: config.dues_reminder_days.to_string(),
        event_reminder_hours: config.event_reminder_hours.to_string(),
    }
}

pub async fn notification_settings_page(
    State(notifications): State<Arc<NotificationService>>,
    State(settings_service): State<Arc<SettingsService>>,
    State(csrf_service): State<Arc<CsrfService>>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
) -> Response {
    let input = saved_input(&notifications).await;
    render_page(
        &notifications,
        &settings_service,
        &csrf_service,
        &current_user,
        &session_info,
        input,
        None,
        None,
    )
    .await
}

/// Read the submitted form. Checkboxes are named by their setting key
/// and are looked up from the registry — a field this page did not
/// render is ignored, so the form cannot write an arbitrary setting.
fn parse_form(fields: &HashMap<String, String>) -> NotificationConfigInput {
    let text = |name: &str| fields.get(name).cloned().unwrap_or_default();
    let enabled: HashSet<_> = crate::service::notification_service::all_toggles()
        .filter(|(kind, channel)| {
            kind.setting_key(*channel)
                .is_some_and(|key| fields.contains_key(&key))
        })
        .collect();
    NotificationConfigInput {
        admin_email_mode: text(FIELD_MODE),
        admin_email_custom: text(FIELD_CUSTOM),
        enabled,
        dues_reminder_days: text(FIELD_DUES_DAYS),
        event_reminder_hours: text(FIELD_EVENT_HOURS),
    }
}

pub async fn update_notification_settings(
    State(notifications): State<Arc<NotificationService>>,
    State(settings_service): State<Arc<SettingsService>>,
    State(csrf_service): State<Arc<CsrfService>>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    let fields: HashMap<String, String> = pairs.into_iter().collect();
    let input = parse_form(&fields);

    // Belt-and-suspenders CSRF (the middleware already validated).
    let csrf_valid = csrf_service
        .validate_token(
            &session_info.session_id,
            fields.get("csrf_token").map(String::as_str).unwrap_or(""),
        )
        .await
        .unwrap_or(false);
    if !csrf_valid {
        return render_page(
            &notifications,
            &settings_service,
            &csrf_service,
            &current_user,
            &session_info,
            input,
            None,
            Some("Invalid CSRF token. Reload and try again.".to_string()),
        )
        .await;
    }

    let (input, flash_success, flash_error) = match notifications
        .save_config(current_user.member.id, input.clone())
        .await
    {
        Ok(true) => (
            saved_input(&notifications).await,
            Some("Notification settings saved.".to_string()),
            None,
        ),
        Ok(false) => (
            saved_input(&notifications).await,
            Some("No changes to save.".to_string()),
            None,
        ),
        Err(SaveError::Invalid(problems)) => (
            input,
            None,
            Some(format!("Nothing was saved. {}", problems.join(" "))),
        ),
        Err(SaveError::Failed(e)) => {
            tracing::error!("Couldn't save notification settings: {}", e);
            (input, None, Some(format!("Failed to save: {}", e)))
        }
    };
    render_page(
        &notifications,
        &settings_service,
        &csrf_service,
        &current_user,
        &session_info,
        input,
        flash_success,
        flash_error,
    )
    .await
}

/// HTMX endpoint behind "Send test notification". Returns one result
/// line per channel inside the swap target.
pub async fn send_test_notification(
    State(notifications): State<Arc<NotificationService>>,
    Extension(current_user): Extension<CurrentUser>,
) -> Html<String> {
    let report = notifications.send_test(current_user.member.id).await;
    let (email_ok, email_detail) = report.email_line();
    let (discord_ok, discord_detail) = report.discord_line();
    Html(format!(
        r#"<div id="notification-test-result">{}{}</div>"#,
        test_result_html("notification-test-email", email_ok, &email_detail).0,
        test_result_html("notification-test-discord", discord_ok, &discord_detail).0,
    ))
}
