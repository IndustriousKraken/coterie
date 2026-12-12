//! Member-facing proposal submissions: list own, create, view/edit,
//! withdraw, and the authorization-gated attachment download.
//!
//! Every member-supplied field is rendered through Askama auto-escaping
//! in the templates (no `|safe`), so a `<script>`-bearing title is inert
//! in the reviewer's origin — the primary threat this feature guards.
//! Ownership is enforced in the service (`get_authorized` / `update_owned`
//! / `withdraw_owned`), which denies non-owners without disclosure.
//!
//! Every form here is an ordinary full-page POST. A submission that is
//! not saved re-renders its page (422) with the reason and what was
//! typed; a submission the caller may not see answers with the not-found
//! page.

use std::path::PathBuf;
use std::sync::Arc;

use askama::Template;
use axum::{
    body::Body,
    extract::{Multipart, Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use tokio::fs;
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::{
    config::Settings,
    domain::{Submission, SubmissionStatus, SubmissionVisibility},
    error::AppError,
    repository::SubmissionRepository,
    service::settings_service::SettingsService,
    service::submission_service::{
        CreateSubmissionInput, SubmissionService, UpdateSubmissionInput,
    },
    web::{
        portal::{
            admin::forms::FormErrors,
            form_page::{self, Missing, Viewer},
        },
        templates::{BaseContext, HtmlTemplate},
        uploads::{delete_if_upload, save_uploaded_document},
    },
};

const MISSING: Missing = Missing {
    what: "submission",
    back_href: "/portal/submissions",
    back_label: "Back to my submissions",
};

const INTERRUPTED: &str =
    "The upload was interrupted or too large, so the form did not arrive complete";
const ATTACHMENT_NOT_KEPT: &str =
    "The file you attached was not kept. Select it again before saving.";
const ATTACHMENT_MAYBE_LOST: &str = "If you attached a file, select it again before saving.";

// --- View models ---------------------------------------------------------

pub struct SubmissionRow {
    pub id: String,
    pub title: String,
    pub status_label: String,
    pub visibility: String,
    pub created_at: String,
    pub has_attachment: bool,
    /// Owner may delete (terminal `withdrawn`/`declined`).
    pub can_delete: bool,
    /// Owner may re-open (`withdrawn` only).
    pub can_reopen: bool,
    /// Owner may withdraw (still open: `submitted`/`under_review`).
    pub can_withdraw: bool,
}

#[derive(Template)]
#[template(path = "portal/submissions.html")]
pub struct SubmissionsTemplate {
    pub base: BaseContext,
    pub submissions: Vec<SubmissionRow>,
}

/// Detail view. Title/abstract/reviewer_note are rendered through Askama
/// auto-escaping in the template — never `|safe`.
pub struct SubmissionDetail {
    pub id: String,
    pub title: String,
    pub abstract_text: String,
    pub visibility: String,
    pub status_label: String,
    pub is_editable: bool,
    pub is_open: bool,
    pub can_delete: bool,
    pub can_reopen: bool,
    pub reviewer_note: Option<String>,
    pub attachment_path: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub event_id: Option<String>,
}

/// The editable fields as text, exactly as a form shows them: blank for
/// a new submission, the stored values on the edit form, or what was
/// typed when a save was refused.
#[derive(Default)]
pub struct SubmissionInput {
    pub title: String,
    pub abstract_text: String,
    pub visibility: String,
    pub preferred_start: String,
    pub duration_minutes: String,
}

impl SubmissionInput {
    fn stored(submission: &Submission) -> Self {
        Self {
            title: submission.title.clone(),
            abstract_text: submission.abstract_text.clone(),
            visibility: submission.visibility_requested.as_wire().to_string(),
            preferred_start: submission
                .preferred_start
                .map(|dt| dt.format("%Y-%m-%dT%H:%M").to_string())
                .unwrap_or_default(),
            duration_minutes: submission
                .duration_minutes
                .map(|d| d.to_string())
                .unwrap_or_default(),
        }
    }
}

/// Why a page is being shown again instead of the redirect that follows
/// a successful action.
#[derive(Default)]
pub struct Refusal {
    /// Problems with a submitted form, one per line.
    pub errors: Vec<String>,
    /// Shown under the errors when an attachment has to be chosen again.
    pub attachment_note: Option<&'static str>,
    /// Why a button on the page (withdraw, re-open, delete) did nothing.
    pub action_message: Option<String>,
}

impl Refusal {
    fn action(error: &AppError) -> Self {
        Self {
            action_message: Some(form_page::user_message(error)),
            ..Self::default()
        }
    }

    fn is_some(&self) -> bool {
        !self.errors.is_empty() || self.action_message.is_some()
    }
}

#[derive(Template)]
#[template(path = "portal/submission_detail.html")]
pub struct SubmissionDetailTemplate {
    pub base: BaseContext,
    pub submission: SubmissionDetail,
    pub form: SubmissionInput,
    pub refusal: Refusal,
    pub earliest_preferred_start: String,
}

#[derive(Template)]
#[template(path = "portal/submission_new.html")]
pub struct NewSubmissionTemplate {
    pub base: BaseContext,
    pub form: SubmissionInput,
    pub refusal: Refusal,
    pub earliest_preferred_start: String,
}

/// The current wall-clock in `tz`, as a `datetime-local` value: the
/// `min` the preferred-time picker offers. A convenience for the member;
/// `SubmissionService` is what refuses a time that has passed.
fn earliest_preferred_start(tz: chrono_tz::Tz) -> String {
    chrono::Utc::now()
        .with_timezone(&tz)
        .format("%Y-%m-%dT%H:%M")
        .to_string()
}

// --- Helpers -------------------------------------------------------------

fn to_detail(s: Submission) -> SubmissionDetail {
    let is_editable = s.status == SubmissionStatus::Submitted;
    let is_open = s.is_open();
    let can_delete = s.status.is_deletable();
    let can_reopen = s.status.is_reopenable();
    SubmissionDetail {
        id: s.id.to_string(),
        title: s.title,
        abstract_text: s.abstract_text,
        visibility: s.visibility_requested.as_wire().to_string(),
        status_label: s.status.label().to_string(),
        is_editable,
        is_open,
        can_delete,
        can_reopen,
        reviewer_note: s.reviewer_note,
        attachment_path: s.attachment_path,
        created_at: s.created_at.format("%b %d, %Y %H:%M").to_string(),
        updated_at: s.updated_at.format("%b %d, %Y %H:%M").to_string(),
        event_id: s.event_id.map(|e| e.to_string()),
    }
}

/// A submission form as it arrived (create + edit share the shape).
///
/// Reading never fails outright: a body that stops early or a file the
/// uploader rejects is recorded, so the fields that did arrive survive
/// to be shown again.
struct SubmittedForm {
    input: SubmissionInput,
    /// Path of the attachment this request saved. The handler owns that
    /// file: unless a row ends up pointing at it, it must be discarded.
    attachment_path: Option<String>,
    attachment_attached: bool,
    upload_error: Option<String>,
    interrupted: bool,
}

/// The typed values of a [`SubmittedForm`] that passed validation.
struct TypedFields {
    visibility: SubmissionVisibility,
    preferred_start: Option<chrono::DateTime<chrono::Utc>>,
    duration_minutes: Option<i32>,
}

impl SubmittedForm {
    async fn read(multipart: &mut Multipart, uploads_dir: &str) -> Self {
        let mut form = Self {
            input: SubmissionInput::default(),
            attachment_path: None,
            attachment_attached: false,
            upload_error: None,
            interrupted: false,
        };

        loop {
            let field = match multipart.next_field().await {
                Ok(Some(field)) => field,
                Ok(None) => break,
                Err(_) => {
                    form.interrupted = true;
                    break;
                }
            };
            let name = field.name().unwrap_or_default().to_string();

            if name == "attachment" {
                // A file input left empty still sends a part, with an
                // empty filename and no bytes.
                let attached = field.file_name().is_some_and(|f| !f.is_empty());
                form.attachment_attached |= attached;
                let data = match field.bytes().await {
                    Ok(data) => data,
                    Err(_) => {
                        form.interrupted = true;
                        break;
                    }
                };
                if !attached || data.is_empty() {
                    continue;
                }
                match save_uploaded_document(uploads_dir, &data).await {
                    Ok(path) => {
                        let replaced = form.attachment_path.replace(path);
                        delete_if_upload(uploads_dir, replaced.as_deref()).await;
                    }
                    Err(e) => form.upload_error = Some(form_page::user_message(&e)),
                }
                continue;
            }

            let Ok(value) = field.text().await else {
                form.interrupted = true;
                break;
            };
            match name.as_str() {
                "title" => form.input.title = value,
                "abstract" => form.input.abstract_text = value,
                "visibility" => form.input.visibility = value,
                "preferred_start" => form.input.preferred_start = value,
                "duration_minutes" => form.input.duration_minutes = value,
                _ => {}
            }
        }

        form
    }

    /// Check everything the handler owns; the service checks the rest.
    /// A form that arrived incomplete reports only that — its gaps are
    /// not the member's mistakes.
    fn validate(&self) -> Result<TypedFields, Vec<String>> {
        if self.interrupted {
            return Err(vec![INTERRUPTED.to_string()]);
        }
        let mut errors = FormErrors::default();
        if let Some(upload_error) = &self.upload_error {
            errors.push(upload_error.clone());
        }
        let preferred_start = errors.datetime("Preferred date/time", &self.input.preferred_start);
        let duration_minutes = errors.number::<i32>("Duration", &self.input.duration_minutes);
        if duration_minutes.is_some_and(|minutes| minutes < 1) {
            errors.push("Duration must be at least 1 minute");
        }
        if !errors.is_empty() {
            return Err(errors.into_messages());
        }
        Ok(TypedFields {
            visibility: SubmissionVisibility::from_wire(&self.input.visibility),
            preferred_start,
            duration_minutes,
        })
    }

    /// Delete the attachment saved by [`Self::read`] and describe why the
    /// page is back. Browsers cannot re-populate a file input, so an
    /// attached file has to be chosen again — unless the uploader
    /// rejected it, where its own error already says what to change.
    async fn refused(mut self, uploads_dir: &str, errors: Vec<String>) -> (SubmissionInput, Refusal) {
        delete_if_upload(uploads_dir, self.attachment_path.take().as_deref()).await;
        let attachment_note = if self.upload_error.is_some() {
            None
        } else if self.attachment_attached {
            Some(ATTACHMENT_NOT_KEPT)
        } else if self.interrupted {
            Some(ATTACHMENT_MAYBE_LOST)
        } else {
            None
        };
        (
            self.input,
            Refusal {
                errors,
                attachment_note,
                action_message: None,
            },
        )
    }
}

/// The detail page of a submission the viewer may see, or the not-found
/// page. With a `refusal` it is the 422 answer to an action on that page
/// that did nothing, showing `form` in place of the stored values.
async fn detail_page(
    viewer: &Viewer,
    submission_service: &SubmissionService,
    id: Uuid,
    typed: Option<SubmissionInput>,
    refusal: Refusal,
) -> Response {
    let member = &viewer.current_user.member;
    let submission = match submission_service
        .get_authorized(member.id, member.is_admin, id)
        .await
    {
        Ok(submission) => submission,
        Err(AppError::NotFound(_)) => return viewer.missing(MISSING).await,
        Err(e) => return e.into_response(),
    };
    let mut refusal = refusal;
    if submission.status != SubmissionStatus::Submitted && !refusal.errors.is_empty() {
        // No edit form is shown any more, so "fix the following and
        // submit again" would point at nothing.
        refusal.action_message = Some(std::mem::take(&mut refusal.errors).join(" "));
        refusal.attachment_note = None;
    }
    let failed = refusal.is_some();
    form_page::page(
        SubmissionDetailTemplate {
            base: viewer.base().await,
            form: typed.unwrap_or_else(|| SubmissionInput::stored(&submission)),
            earliest_preferred_start: earliest_preferred_start(
                submission.timezone.parse().unwrap_or(chrono_tz::Tz::UTC),
            ),
            submission: to_detail(submission),
            refusal,
        },
        failed,
    )
}

/// What a button on the detail page answers when the service refuses.
async fn action_refused(
    viewer: &Viewer,
    submission_service: &SubmissionService,
    id: Uuid,
    error: AppError,
) -> Response {
    match error {
        AppError::NotFound(_) => viewer.missing(MISSING).await,
        error => {
            detail_page(
                viewer,
                submission_service,
                id,
                None,
                Refusal::action(&error),
            )
            .await
        }
    }
}

// --- Handlers ------------------------------------------------------------

pub async fn submissions_page(
    State(submission_repo): State<Arc<dyn SubmissionRepository>>,
    viewer: Viewer,
) -> Response {
    // Surface a DB failure as a 500 rather than an empty list — silently
    // showing "no submissions" would hide a real outage from the member.
    let rows = match submission_repo
        .list_for_member(viewer.current_user.member.id)
        .await
    {
        Ok(rows) => rows,
        Err(e) => return e.into_response(),
    };
    let submissions = rows
        .into_iter()
        .map(|s| SubmissionRow {
            can_withdraw: s.is_open(),
            id: s.id.to_string(),
            title: s.title,
            status_label: s.status.label().to_string(),
            visibility: s.visibility_requested.as_wire().to_string(),
            created_at: s.created_at.format("%b %d, %Y").to_string(),
            has_attachment: s.attachment_path.is_some(),
            can_delete: s.status.is_deletable(),
            can_reopen: s.status.is_reopenable(),
        })
        .collect();
    HtmlTemplate(SubmissionsTemplate {
        base: viewer.base().await,
        submissions,
    })
    .into_response()
}

pub async fn new_submission_page(
    State(settings_service): State<Arc<SettingsService>>,
    viewer: Viewer,
) -> Response {
    HtmlTemplate(NewSubmissionTemplate {
        base: viewer.base().await,
        form: SubmissionInput::default(),
        refusal: Refusal::default(),
        earliest_preferred_start: earliest_preferred_start(
            settings_service.org_timezone().await,
        ),
    })
    .into_response()
}

pub async fn create_submission(
    State(settings): State<Arc<Settings>>,
    State(settings_service): State<Arc<SettingsService>>,
    State(submission_service): State<Arc<SubmissionService>>,
    viewer: Viewer,
    mut multipart: Multipart,
) -> Response {
    let uploads_dir = settings.server.private_uploads_path();
    let submitted = SubmittedForm::read(&mut multipart, &uploads_dir).await;

    let errors = match submitted.validate() {
        Ok(typed) => {
            let input = CreateSubmissionInput {
                title: submitted.input.title.clone(),
                abstract_text: submitted.input.abstract_text.clone(),
                visibility_requested: typed.visibility,
                attachment_path: submitted.attachment_path.clone(),
                preferred_start: typed.preferred_start,
                timezone: settings_service.org_timezone().await.name().to_string(),
                duration_minutes: typed.duration_minutes,
            };
            match submission_service
                .create(viewer.current_user.member.id, input)
                .await
            {
                Ok(created) => {
                    return Redirect::to(&format!("/portal/submissions/{}", created.id))
                        .into_response()
                }
                Err(e) => vec![form_page::user_message(&e)],
            }
        }
        Err(errors) => errors,
    };

    let (form, refusal) = submitted.refused(&uploads_dir, errors).await;
    form_page::page(
        NewSubmissionTemplate {
            base: viewer.base().await,
            form,
            refusal,
            earliest_preferred_start: earliest_preferred_start(
                settings_service.org_timezone().await,
            ),
        },
        true,
    )
}

pub async fn submission_detail_page(
    State(submission_service): State<Arc<SubmissionService>>,
    viewer: Viewer,
    Path(id): Path<String>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id) else {
        return viewer.missing(MISSING).await;
    };
    detail_page(&viewer, &submission_service, id, None, Refusal::default()).await
}

pub async fn update_submission(
    State(settings): State<Arc<Settings>>,
    State(settings_service): State<Arc<SettingsService>>,
    State(submission_service): State<Arc<SubmissionService>>,
    viewer: Viewer,
    Path(id): Path<String>,
    mut multipart: Multipart,
) -> Response {
    let uploads_dir = settings.server.private_uploads_path();
    let submitted = SubmittedForm::read(&mut multipart, &uploads_dir).await;
    let Ok(id) = Uuid::parse_str(&id) else {
        submitted.refused(&uploads_dir, Vec::new()).await;
        return viewer.missing(MISSING).await;
    };

    let errors = match submitted.validate() {
        Ok(typed) => {
            let input = UpdateSubmissionInput {
                title: submitted.input.title.clone(),
                abstract_text: submitted.input.abstract_text.clone(),
                visibility_requested: typed.visibility,
                preferred_start: typed.preferred_start,
                timezone: settings_service.org_timezone().await.name().to_string(),
                duration_minutes: typed.duration_minutes,
                new_attachment_path: submitted.attachment_path.clone(),
            };
            match submission_service
                .update_owned(viewer.current_user.member.id, id, input, &uploads_dir)
                .await
            {
                Ok(_) => {
                    return Redirect::to(&format!("/portal/submissions/{}", id)).into_response()
                }
                // Not the caller's to edit (or not there at all): the same
                // page either way, and never the detail page — an admin
                // may view a member's submission but not edit it here.
                Err(AppError::NotFound(_)) => {
                    submitted.refused(&uploads_dir, Vec::new()).await;
                    return viewer.missing(MISSING).await;
                }
                Err(e) => vec![form_page::user_message(&e)],
            }
        }
        Err(errors) => errors,
    };

    let (form, refusal) = submitted.refused(&uploads_dir, errors).await;
    detail_page(&viewer, &submission_service, id, Some(form), refusal).await
}

#[derive(serde::Deserialize)]
pub struct WithdrawQuery {
    from: Option<String>,
}

pub async fn withdraw_submission(
    State(submission_service): State<Arc<SubmissionService>>,
    viewer: Viewer,
    Path(id): Path<String>,
    Query(query): Query<WithdrawQuery>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id) else {
        return viewer.missing(MISSING).await;
    };
    match submission_service
        .withdraw_owned(viewer.current_user.member.id, id)
        .await
    {
        Ok(_) if query.from.as_deref() == Some("list") => {
            Redirect::to("/portal/submissions").into_response()
        }
        Ok(_) => Redirect::to(&format!("/portal/submissions/{}", id)).into_response(),
        Err(e) => action_refused(&viewer, &submission_service, id, e).await,
    }
}

/// Owner deletes their own terminal (`withdrawn`/`declined`) submission.
/// Ownership + state guard live in the service; a refusal is shown on the
/// submission's page. On success the row is gone, so redirect to the list.
pub async fn delete_submission(
    State(settings): State<Arc<Settings>>,
    State(submission_service): State<Arc<SubmissionService>>,
    viewer: Viewer,
    Path(id): Path<String>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id) else {
        return viewer.missing(MISSING).await;
    };
    match submission_service
        .delete(
            viewer.current_user.member.id,
            id,
            &settings.server.private_uploads_path(),
        )
        .await
    {
        Ok(_) => Redirect::to("/portal/submissions").into_response(),
        Err(e) => action_refused(&viewer, &submission_service, id, e).await,
    }
}

/// Owner re-opens their own `withdrawn` submission back to `submitted`.
pub async fn reopen_submission(
    State(submission_service): State<Arc<SubmissionService>>,
    viewer: Viewer,
    Path(id): Path<String>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id) else {
        return viewer.missing(MISSING).await;
    };
    match submission_service
        .reopen(viewer.current_user.member.id, id)
        .await
    {
        Ok(_) => Redirect::to(&format!("/portal/submissions/{}", id)).into_response(),
        Err(e) => action_refused(&viewer, &submission_service, id, e).await,
    }
}

/// Authorization-gated attachment download. Permits the submitter and any
/// admin — OR anyone, if the submission was accepted with `public`
/// visibility. Always served `Content-Disposition: attachment` +
/// `X-Content-Type-Options: nosniff` so a PDF never renders inline in the
/// viewer's origin. Attachments live in the private uploads root, which
/// the public `/uploads/:filename` route is not mounted on — this is the
/// only route that can reach them at all.
///
/// Every refusal is the same not-found page, so a denial discloses
/// nothing about whether the submission or its file exists.
pub async fn download_attachment(
    State(settings): State<Arc<Settings>>,
    State(submission_repo): State<Arc<dyn SubmissionRepository>>,
    viewer: Viewer,
    Path(id): Path<String>,
) -> Response {
    let private_root = settings.server.private_uploads_path();
    match open_attachment(&submission_repo, &viewer, &id, &private_root).await {
        Some(file) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/pdf"),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"submission.pdf\"",
                ),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            Body::from_stream(ReaderStream::new(file)),
        )
            .into_response(),
        None => viewer.missing(MISSING).await,
    }
}

async fn open_attachment(
    submission_repo: &Arc<dyn SubmissionRepository>,
    viewer: &Viewer,
    id: &str,
    private_root: &str,
) -> Option<fs::File> {
    let id = Uuid::parse_str(id).ok()?;
    let submission = submission_repo.find_by_id(id).await.ok()??;

    let member = &viewer.current_user.member;
    let is_owner = submission.submitter_member_id == member.id;
    let accepted_public = matches!(
        submission.status,
        SubmissionStatus::Accepted | SubmissionStatus::Scheduled
    ) && submission.visibility_requested == SubmissionVisibility::Public;
    if !(is_owner || member.is_admin || accepted_public) {
        return None;
    }

    let stored = submission.attachment_path?;
    let filename = crate::web::uploads::upload_filename(&stored)?;
    // Always the private root: attachments live there, and a row still
    // carrying a pre-migration `uploads/` path simply resolves to nothing.
    fs::File::open(PathBuf::from(private_root).join(filename))
        .await
        .ok()
}
