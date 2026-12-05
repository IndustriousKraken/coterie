//! Incomplete drafts of the admin "new event" / "new announcement"
//! forms: the parts both kinds share. Each kind's own module owns its
//! form values and its create path; what a draft is, how it is listed,
//! kept, promoted and deleted is the same for both and lives here.
//!
//! A draft's `form_json` is untrusted input on the way back out: it is
//! parsed leniently and only ever rendered through Askama's escaping.

use std::sync::Arc;

use askama::Template;
use axum::{
    extract::{Path, State},
    http::HeaderMap,
    response::{Html, IntoResponse, Redirect, Response},
    Extension,
};
use uuid::Uuid;

use crate::{
    api::middleware::auth::{CurrentUser, SessionInfo},
    auth::CsrfService,
    config::Settings,
    domain::{FormDraft, FormDraftContent, FormDraftCounts, FormDraftKind},
    error::Result,
    service::form_draft_service::FormDraftService,
    web::{
        portal::admin::{
            forms::{self, Missing, SubmittedForm},
            partials,
        },
        templates::{BaseContext, HtmlTemplate},
        uploads::delete_if_upload,
    },
};

const TIMESTAMP: &str = "%b %d, %Y %H:%M";

fn noun(kind: FormDraftKind) -> &'static str {
    kind.as_str()
}

/// The admin list page a kind's drafts are shown on.
pub fn list_url(kind: FormDraftKind) -> &'static str {
    match kind {
        FormDraftKind::Event => "/portal/admin/events",
        FormDraftKind::Announcement => "/portal/admin/announcements",
    }
}

pub fn draft_url(kind: FormDraftKind, id: Uuid) -> String {
    format!("{}/drafts/{}", list_url(kind), id)
}

fn started_by(draft: &FormDraft) -> String {
    draft
        .created_by_name
        .clone()
        .unwrap_or_else(|| "a former member".to_string())
}

/// One line of the drafts section on an admin list page.
pub struct DraftRow {
    pub url: String,
    pub title: String,
    pub started_by: String,
    pub updated_at: String,
    pub problems: usize,
}

/// The drafts of `kind`, for the section above that kind's admin list.
/// A lookup that fails shows no section rather than failing the list.
pub async fn rows(service: &FormDraftService, kind: FormDraftKind) -> Vec<DraftRow> {
    service
        .list(kind)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|draft| DraftRow {
            url: draft_url(kind, draft.id),
            title: title_of(&draft.form_json),
            started_by: started_by(&draft),
            updated_at: draft.updated_at.format(TIMESTAMP).to_string(),
            problems: draft.errors.len(),
        })
        .collect()
}

/// A draft's title for listing, whatever state its JSON is in.
fn title_of(form_json: &str) -> String {
    serde_json::from_str::<serde_json::Value>(form_json)
        .ok()
        .and_then(|form| Some(form.get("title")?.as_str()?.trim().to_string()))
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "Untitled".to_string())
}

/// The draft a form page is showing: what its banner and its image
/// field need.
pub struct DraftView {
    pub url: String,
    pub errors: Vec<String>,
    pub image_url: Option<String>,
    pub started_by: String,
    pub updated_at: String,
}

impl DraftView {
    /// The image the draft a form page is showing already holds.
    pub fn image_of(draft: &Option<DraftView>) -> Option<&str> {
        draft.as_ref()?.image_url.as_deref()
    }

    pub fn of(draft: &FormDraft) -> Self {
        Self {
            url: draft_url(draft.kind, draft.id),
            errors: draft.errors.clone(),
            image_url: draft.image_url.clone(),
            started_by: started_by(draft),
            updated_at: draft.updated_at.format(TIMESTAMP).to_string(),
        }
    }
}

/// What a draft-page request names: nothing usable, a well-formed id
/// with no draft behind it, or a draft.
pub enum Lookup {
    Malformed,
    Missing,
    Found(Box<FormDraft>),
}

pub async fn lookup(service: &FormDraftService, kind: FormDraftKind, raw_id: &str) -> Lookup {
    let Ok(id) = Uuid::parse_str(raw_id) else {
        return Lookup::Malformed;
    };
    match service.find(kind, id).await {
        Ok(Some(draft)) => Lookup::Found(Box::new(draft)),
        Ok(None) => Lookup::Missing,
        Err(e) => {
            tracing::error!("could not load {} draft {}: {}", noun(kind), id, e);
            Lookup::Missing
        }
    }
}

pub fn not_found(base: BaseContext, kind: FormDraftKind) -> Response {
    const DETAIL: &str =
        "It may have been deleted, or already finished and saved. Check the list for it.";
    let missing = match kind {
        FormDraftKind::Event => Missing {
            what: "Incomplete draft",
            detail: DETAIL,
            ..forms::MISSING_EVENT
        },
        FormDraftKind::Announcement => Missing {
            what: "Incomplete draft",
            detail: DETAIL,
            ..forms::MISSING_ANNOUNCEMENT
        },
    };
    forms::not_found(base, &missing)
}

#[derive(Template)]
#[template(path = "admin/draft_unreadable.html")]
struct UnreadableDraftTemplate {
    base: BaseContext,
    noun: &'static str,
    list_url: &'static str,
    draft: DraftView,
}

/// The page for a draft whose stored values cannot be parsed: it says
/// so and offers the delete, instead of failing.
pub fn unreadable(base: BaseContext, draft: &FormDraft) -> Response {
    HtmlTemplate(UnreadableDraftTemplate {
        base,
        noun: noun(draft.kind),
        list_url: list_url(draft.kind),
        draft: DraftView::of(draft),
    })
    .into_response()
}

/// The image a submission to a draft page ends up with: a new upload,
/// else the one the draft already holds unless the admin ticked
/// "remove".
pub fn image_for(submitted: &SubmittedForm, draft: Option<&FormDraft>) -> Option<String> {
    submitted.image_url().map(str::to_string).or_else(|| {
        draft
            .and_then(|draft| draft.image_url.clone())
            .filter(|_| !submitted.checked("remove_image"))
    })
}

/// A submission that did not become a real item.
pub struct Unsaved<'a> {
    pub kind: FormDraftKind,
    /// The draft the form was showing, if any.
    pub draft: Option<&'a FormDraft>,
    pub form_json: String,
    pub image_url: Option<String>,
    pub errors: Vec<String>,
}

/// Keep `unsaved` as an incomplete draft and answer with the redirect to
/// it. `Err` hands the problems back for the caller's own form page:
/// either nothing arrived that is worth keeping, or keeping it failed.
/// The submission's upload is discarded then, since nothing stored
/// points at it; an image the existing draft holds is the draft's and
/// stays.
pub async fn keep_or_report(
    service: &FormDraftService,
    uploads_dir: &str,
    actor_id: Uuid,
    submitted: &mut SubmittedForm,
    unsaved: Unsaved<'_>,
) -> std::result::Result<Response, Vec<String>> {
    let Unsaved {
        kind,
        draft,
        form_json,
        image_url,
        mut errors,
    } = unsaved;

    if !submitted.is_empty() {
        let content = FormDraftContent {
            form_json,
            image_url,
            errors: submitted.draft_errors(errors.clone()),
        };
        match keep(service, uploads_dir, actor_id, kind, draft, content).await {
            Ok(id) => return Ok(Redirect::to(&draft_url(kind, id)).into_response()),
            Err(e) => {
                tracing::error!(
                    "could not keep a submission as a {} draft: {}",
                    noun(kind),
                    e
                );
                errors.push("It could not be saved as an incomplete draft either".to_string());
            }
        }
    }
    submitted.discard_image(uploads_dir).await;
    Err(errors)
}

/// Save `content` over `existing` when it is still there, as a new draft
/// otherwise — a draft someone else deleted meanwhile must not take this
/// admin's work with it. Returns the id of the draft holding the content.
async fn keep(
    service: &FormDraftService,
    uploads_dir: &str,
    actor_id: Uuid,
    kind: FormDraftKind,
    existing: Option<&FormDraft>,
    mut content: FormDraftContent,
) -> Result<Uuid> {
    if let Some(existing) = existing {
        if let Some(update) = service
            .update(actor_id, kind, existing.id, content.clone())
            .await?
        {
            delete_if_upload(uploads_dir, update.orphaned_image.as_deref()).await;
            return Ok(update.draft.id);
        }
        // The deleted draft's own image was removed with it.
        if content.image_url == existing.image_url {
            content.image_url = None;
        }
    }
    Ok(service.save_new(actor_id, kind, content).await?.id)
}

/// Retire `draft` now that its content is the saved item `created_id`,
/// removing its image unless the item took it over. The item exists
/// either way, so a failure here is logged, not surfaced: the worst
/// case is a stale draft an admin can delete.
pub async fn promoted(
    service: &FormDraftService,
    uploads_dir: &str,
    actor_id: Uuid,
    draft: &FormDraft,
    created_id: Uuid,
) {
    match service
        .promoted(actor_id, draft.kind, draft.id, created_id)
        .await
    {
        Ok(orphaned_image) => delete_if_upload(uploads_dir, orphaned_image.as_deref()).await,
        Err(e) => tracing::error!(
            "{} {} was created but its draft {} could not be removed: {}",
            noun(draft.kind),
            created_id,
            draft.id,
            e
        ),
    }
}

async fn delete(
    kind: FormDraftKind,
    settings: &Settings,
    service: &FormDraftService,
    base: BaseContext,
    actor_id: Uuid,
    headers: &HeaderMap,
    raw_id: &str,
) -> Response {
    let Ok(id) = Uuid::parse_str(raw_id) else {
        return not_found(base, kind);
    };
    match service.delete(actor_id, kind, id).await {
        // Already gone is the outcome that was asked for.
        Ok(deleted) => {
            let orphaned_image = deleted.flatten();
            delete_if_upload(&settings.server.uploads_path(), orphaned_image.as_deref()).await;
            forms::redirect(headers, list_url(kind))
        }
        Err(e) => partials::admin_alert(
            "error",
            &format!("Error deleting incomplete draft: {}", e),
            false,
        )
        .into_response(),
    }
}

pub async fn admin_delete_event_draft(
    State(settings): State<Arc<Settings>>,
    State(service): State<Arc<FormDraftService>>,
    State(csrf_service): State<Arc<CsrfService>>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
    headers: HeaderMap,
    Path(draft_id): Path<String>,
) -> Response {
    let base = BaseContext::for_member(&csrf_service, &current_user, &session_info).await;
    delete(
        FormDraftKind::Event,
        &settings,
        &service,
        base,
        current_user.member.id,
        &headers,
        &draft_id,
    )
    .await
}

pub async fn admin_delete_announcement_draft(
    State(settings): State<Arc<Settings>>,
    State(service): State<Arc<FormDraftService>>,
    State(csrf_service): State<Arc<CsrfService>>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
    headers: HeaderMap,
    Path(draft_id): Path<String>,
) -> Response {
    let base = BaseContext::for_member(&csrf_service, &current_user, &session_info).await;
    delete(
        FormDraftKind::Announcement,
        &settings,
        &service,
        base,
        current_user.member.id,
        &headers,
        &draft_id,
    )
    .await
}

#[derive(Template)]
#[template(path = "admin/_drafts_notice.html")]
struct DraftsNoticeTemplate {
    counts: FormDraftCounts,
}

/// The "you have incomplete drafts" notice the dashboard loads for
/// admins. Empty when there are none.
pub async fn admin_drafts_notice(State(service): State<Arc<FormDraftService>>) -> Response {
    let counts = service.counts().await.unwrap_or_default();
    if counts.total() == 0 {
        return Html(String::new()).into_response();
    }
    HtmlTemplate(DraftsNoticeTemplate { counts }).into_response()
}

#[cfg(test)]
mod tests {
    use super::title_of;

    #[test]
    fn a_title_is_read_from_any_state_of_stored_json() {
        assert_eq!(title_of(r#"{"title":"  Spring Social "}"#), "Spring Social");
        assert_eq!(title_of(r#"{"title":"<b>x</b>"}"#), "<b>x</b>");
        for json in [
            r#"{"title":"   "}"#,
            r#"{"title":7}"#,
            "{}",
            "[]",
            "not json",
            "",
        ] {
            assert_eq!(title_of(json), "Untitled", "{json:?}");
        }
    }
}
