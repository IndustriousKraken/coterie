//! Admin review surface for member proposal submissions: the review
//! queue, per-submission detail, and the audited status transitions
//! (`review` / `accept` / `decline`). Accept may carry a schedule, which
//! promotes the proposal to a standard `Event` via the existing event
//! path.
//!
//! Member-supplied `title` / `abstract` / `reviewer_note` are rendered
//! through Askama auto-escaping in the templates (no `|safe`), so a
//! script-bearing title is inert in the reviewer's authenticated origin.

use std::sync::Arc;

use askama::Template;
use axum::{
    extract::{Path, State},
    response::{IntoResponse, Redirect, Response},
    Extension, Form,
};
use serde::Deserialize;

use crate::{
    api::middleware::auth::{CurrentUser, SessionInfo},
    auth::CsrfService,
    domain::{Submission, SubmissionStatus},
    error::AppError,
    repository::{MemberRepository, SubmissionRepository},
    service::settings_service::SettingsService,
    service::submission_service::{PromoteSchedule, SubmissionService},
    web::{
        portal::form_page::{self, Missing, Viewer},
        templates::{BaseContext, HtmlTemplate},
    },
};

const MISSING: Missing = Missing {
    what: "submission",
    back_href: "/portal/admin/submissions",
    back_label: "Back to the review queue",
};

pub struct AdminSubmissionRow {
    pub id: String,
    pub title: String,
    pub submitter_name: String,
    pub status_label: String,
    pub visibility: String,
    pub created_at: String,
    pub has_attachment: bool,
}

#[derive(Template)]
#[template(path = "admin/submissions.html")]
pub struct AdminSubmissionsTemplate {
    pub base: BaseContext,
    pub submissions: Vec<AdminSubmissionRow>,
}

pub struct AdminSubmissionDetail {
    pub id: String,
    pub submitter_name: String,
    pub submitter_email: String,
    pub title: String,
    pub abstract_text: String,
    pub visibility: String,
    pub status_label: String,
    pub is_submitted: bool,
    pub is_decidable: bool,
    pub reviewer_note: Option<String>,
    pub attachment_path: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub event_id: Option<String>,
}

#[derive(Template)]
#[template(path = "admin/submission_detail.html")]
pub struct AdminSubmissionDetailTemplate {
    pub base: BaseContext,
    pub submission: AdminSubmissionDetail,
    pub form: ReviewInput,
    pub error_message: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct DecisionForm {
    // The form's `csrf_token` field is validated by the top-level CSRF
    // middleware before the handler runs; `serde_urlencoded` ignores the
    // extra body field, so it is intentionally absent from this struct.
    pub reviewer_note: Option<String>,
    /// Present on the accept form only: an optional `datetime-local`
    /// schedule. When non-empty, the accepted proposal is promoted to an
    /// Event.
    pub schedule_start: Option<String>,
    pub duration_minutes: Option<String>,
}

async fn submitter_name(
    member_repo: &Arc<dyn MemberRepository>,
    s: &Submission,
) -> (String, String) {
    match member_repo.find_by_id(s.submitter_member_id).await {
        Ok(Some(m)) => (m.full_name, m.email),
        _ => ("(unknown member)".to_string(), String::new()),
    }
}

pub async fn admin_submissions_page(
    State(submission_repo): State<Arc<dyn SubmissionRepository>>,
    State(member_repo): State<Arc<dyn MemberRepository>>,
    State(csrf_service): State<Arc<CsrfService>>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session): Extension<SessionInfo>,
) -> Response {
    // Surface a DB failure as a 500 rather than an empty queue — a broken
    // query silently rendering "no submissions" hides an outage from ops.
    let rows = match submission_repo.list_for_review().await {
        Ok(rows) => rows,
        Err(e) => return e.into_response(),
    };
    let base = BaseContext::for_member(&csrf_service, &current_user, &session).await;
    let mut submissions = Vec::with_capacity(rows.len());
    for s in rows {
        let (name, _) = submitter_name(&member_repo, &s).await;
        submissions.push(AdminSubmissionRow {
            id: s.id.to_string(),
            title: s.title,
            submitter_name: name,
            status_label: s.status.label().to_string(),
            visibility: s.visibility_requested.as_wire().to_string(),
            created_at: s.created_at.format("%b %d, %Y").to_string(),
            has_attachment: s.attachment_path.is_some(),
        });
    }
    HtmlTemplate(AdminSubmissionsTemplate { base, submissions }).into_response()
}

/// What the accept / decline forms show: the member's preferred slot and
/// blank notes, or what the reviewer typed when a decision was refused.
#[derive(Default)]
pub struct ReviewInput {
    pub schedule_start: String,
    pub duration_minutes: String,
    pub accept_note: String,
    pub decline_note: String,
}

impl ReviewInput {
    fn stored(submission: &Submission) -> Self {
        Self {
            schedule_start: submission
                .preferred_start
                .map(|dt| dt.format("%Y-%m-%dT%H:%M").to_string())
                .unwrap_or_default(),
            duration_minutes: submission
                .duration_minutes
                .map(|d| d.to_string())
                .unwrap_or_default(),
            ..Self::default()
        }
    }
}

/// Which form a refused review action came from, with what was typed in
/// it. The other form keeps what a fresh page shows.
enum Typed {
    Nothing,
    Accept(ReviewInput),
    DeclineNote(String),
}

/// The review page of a submission, or the not-found page. With a
/// `refusal` it is the 422 answer to a review action that did nothing,
/// showing what the reviewer typed.
async fn detail_page(
    submission_service: &SubmissionService,
    member_repo: &Arc<dyn MemberRepository>,
    viewer: &Viewer,
    id: uuid::Uuid,
    refusal: Option<(String, Typed)>,
) -> Response {
    // Admins are exempt from ownership — pass is_admin so review works.
    let s = match submission_service
        .get_authorized(viewer.current_user.member.id, true, id)
        .await
    {
        Ok(s) => s,
        Err(AppError::NotFound(_)) => return viewer.missing(MISSING).await,
        Err(e) => return e.into_response(),
    };
    let (name, email) = submitter_name(member_repo, &s).await;
    let failed = refusal.is_some();
    let (error_message, typed) = match refusal {
        Some((message, typed)) => (Some(message), typed),
        None => (None, Typed::Nothing),
    };
    let form = match typed {
        Typed::Nothing => ReviewInput::stored(&s),
        Typed::Accept(typed) => typed,
        Typed::DeclineNote(decline_note) => ReviewInput {
            decline_note,
            ..ReviewInput::stored(&s)
        },
    };
    let detail = AdminSubmissionDetail {
        id: s.id.to_string(),
        submitter_name: name,
        submitter_email: email,
        title: s.title,
        abstract_text: s.abstract_text,
        visibility: s.visibility_requested.as_wire().to_string(),
        status_label: s.status.label().to_string(),
        is_submitted: s.status == SubmissionStatus::Submitted,
        is_decidable: matches!(
            s.status,
            SubmissionStatus::Submitted | SubmissionStatus::UnderReview
        ),
        reviewer_note: s.reviewer_note,
        attachment_path: s.attachment_path,
        created_at: s.created_at.format("%b %d, %Y %H:%M").to_string(),
        updated_at: s.updated_at.format("%b %d, %Y %H:%M").to_string(),
        event_id: s.event_id.map(|e| e.to_string()),
    };
    form_page::page(
        AdminSubmissionDetailTemplate {
            base: viewer.base().await,
            submission: detail,
            form,
            error_message,
        },
        failed,
    )
}

/// What a review action answers: back to the page on success, the page
/// with the reason (422) when the service refuses.
async fn action_response(
    result: Result<Submission, AppError>,
    submission_service: &SubmissionService,
    member_repo: &Arc<dyn MemberRepository>,
    viewer: &Viewer,
    id: uuid::Uuid,
    typed: Typed,
) -> Response {
    match result {
        Ok(_) => Redirect::to(&format!("/portal/admin/submissions/{}", id)).into_response(),
        Err(AppError::NotFound(_)) => viewer.missing(MISSING).await,
        Err(e) => {
            let refusal = Some((form_page::user_message(&e), typed));
            detail_page(submission_service, member_repo, viewer, id, refusal).await
        }
    }
}

pub async fn admin_submission_detail_page(
    State(submission_service): State<Arc<SubmissionService>>,
    State(member_repo): State<Arc<dyn MemberRepository>>,
    viewer: Viewer,
    Path(id): Path<String>,
) -> Response {
    let Ok(id) = uuid::Uuid::parse_str(&id) else {
        return viewer.missing(MISSING).await;
    };
    detail_page(&submission_service, &member_repo, &viewer, id, None).await
}

pub async fn admin_start_review(
    State(submission_service): State<Arc<SubmissionService>>,
    State(member_repo): State<Arc<dyn MemberRepository>>,
    viewer: Viewer,
    Path(id): Path<String>,
) -> Response {
    let Ok(id) = uuid::Uuid::parse_str(&id) else {
        return viewer.missing(MISSING).await;
    };
    let result = submission_service
        .start_review(viewer.current_user.member.id, id)
        .await;
    action_response(
        result,
        &submission_service,
        &member_repo,
        &viewer,
        id,
        Typed::Nothing,
    )
    .await
}

pub async fn admin_accept_submission(
    State(submission_service): State<Arc<SubmissionService>>,
    State(member_repo): State<Arc<dyn MemberRepository>>,
    State(settings_service): State<Arc<SettingsService>>,
    viewer: Viewer,
    Path(id): Path<String>,
    Form(form): Form<DecisionForm>,
) -> Response {
    let Ok(id) = uuid::Uuid::parse_str(&id) else {
        return viewer.missing(MISSING).await;
    };
    let typed = ReviewInput {
        schedule_start: form.schedule_start.unwrap_or_default(),
        duration_minutes: form.duration_minutes.unwrap_or_default(),
        accept_note: form.reviewer_note.unwrap_or_default(),
        decline_note: String::new(),
    };
    let reviewer_note = Some(typed.accept_note.clone()).filter(|s| !s.trim().is_empty());

    // Build a schedule only when the admin supplied a start time.
    let schedule = match parse_local_datetime(&typed.schedule_start) {
        Some(start) => {
            let timezone = settings_service.org_timezone().await.name().to_string();
            let duration_minutes = typed
                .duration_minutes
                .trim()
                .parse::<i32>()
                .ok()
                .filter(|d| *d > 0);
            Some(PromoteSchedule {
                start,
                timezone,
                duration_minutes,
            })
        }
        None => None,
    };

    let result = submission_service
        .accept(viewer.current_user.member.id, id, reviewer_note, schedule)
        .await;
    action_response(
        result,
        &submission_service,
        &member_repo,
        &viewer,
        id,
        Typed::Accept(typed),
    )
    .await
}

pub async fn admin_decline_submission(
    State(submission_service): State<Arc<SubmissionService>>,
    State(member_repo): State<Arc<dyn MemberRepository>>,
    viewer: Viewer,
    Path(id): Path<String>,
    Form(form): Form<DecisionForm>,
) -> Response {
    let Ok(id) = uuid::Uuid::parse_str(&id) else {
        return viewer.missing(MISSING).await;
    };
    let typed = form.reviewer_note.unwrap_or_default();
    let reviewer_note = Some(typed.clone()).filter(|s| !s.trim().is_empty());
    let result = submission_service
        .decline(viewer.current_user.member.id, id, reviewer_note)
        .await;
    action_response(
        result,
        &submission_service,
        &member_repo,
        &viewer,
        id,
        Typed::DeclineNote(typed),
    )
    .await
}

/// Parse an HTML `datetime-local` value into a naive-wall-clock
/// `DateTime<Utc>` container. Empty/invalid → None.
fn parse_local_datetime(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S"))
        .ok()?;
    Some(chrono::DateTime::from_naive_utc_and_offset(
        parsed,
        chrono::Utc,
    ))
}
