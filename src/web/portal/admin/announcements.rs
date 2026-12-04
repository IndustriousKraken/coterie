use std::sync::Arc;

use askama::Template;
use axum::{
    extract::{Multipart, Path, Query, State},
    response::{IntoResponse, Redirect, Response},
    Extension,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;

use crate::{
    api::{
        middleware::auth::{CurrentUser, SessionInfo},
        state::AnnouncementBasicTypeService,
    },
    auth::CsrfService,
    config::Settings,
    domain::{Announcement, AnnouncementType},
    integrations::public_site::{self as public_site_kind, PublicSiteNotifier},
    repository::AnnouncementRepository,
    service::announcement_admin_service::{
        AnnouncementAdminService, CreateAnnouncementInput, UpdateAnnouncementInput,
    },
    service::settings_service::SettingsService,
    web::portal::admin::forms::{
        self, FormErrors, FormFailure, SavedQuery, SubmittedForm, VisibilityNotice,
    },
    web::portal::admin::partials,
    web::templates::{BaseContext, HtmlTemplate},
};

/// Every field of the create/update announcement form exactly as
/// submitted. The "new" page renders from this — blank on a fresh page,
/// the admin's own input when a submission was not saved.
#[derive(Default)]
pub struct AnnouncementFormValues {
    pub title: String,
    pub content: String,
    pub announcement_type: String,
    pub is_public: bool,
    pub featured: bool,
    pub publish_now: bool,
    pub scheduled_publish_at: String,
}

/// The announcement form, validated. Shared by create and update.
struct AnnouncementFields {
    title: String,
    content: String,
    announcement_type: AnnouncementType,
    is_public: bool,
    featured: bool,
    /// A **local wall-clock** in the org timezone, kept naive in a
    /// `DateTime<Utc>` container and paired with a zone frozen on the
    /// row; the runner derives the true instant at compare time.
    scheduled_publish_at: Option<DateTime<Utc>>,
}

impl AnnouncementFormValues {
    fn from_submitted(form: &SubmittedForm) -> Self {
        Self {
            title: form.text("title").to_string(),
            content: form.text("content").to_string(),
            announcement_type: form.text("announcement_type").to_string(),
            is_public: form.checked("is_public"),
            featured: form.checked("featured"),
            publish_now: form.checked("publish_now"),
            scheduled_publish_at: form.text("scheduled_publish_at").to_string(),
        }
    }

    /// `content_required` follows the form being submitted: the create
    /// form marks the content field required, the edit form does not.
    fn fields(&self, content_required: bool) -> Result<AnnouncementFields, Vec<String>> {
        let mut errors = FormErrors::default();

        errors.required("Title", &self.title);
        if content_required {
            errors.required("Content", &self.content);
        }
        let scheduled_publish_at =
            errors.datetime("Schedule publish at", &self.scheduled_publish_at);

        let announcement_type = match self.announcement_type.as_str() {
            "News" => AnnouncementType::News,
            "Achievement" => AnnouncementType::Achievement,
            "Meeting" => AnnouncementType::Meeting,
            "CTFResult" => AnnouncementType::CTFResult,
            _ => AnnouncementType::General,
        };

        if !errors.is_empty() {
            return Err(errors.into_messages());
        }
        Ok(AnnouncementFields {
            title: self.title.clone(),
            content: self.content.clone(),
            announcement_type,
            is_public: self.is_public,
            featured: self.featured,
            scheduled_publish_at,
        })
    }
}

/// The scheduled wall-clock labeled with the org zone abbreviation
/// (e.g. "9:00 AM EDT"), not a mislabeled "UTC" — the value is a local
/// wall-clock, and its derived instant may be offset-hours from UTC.
fn scheduled_display(announcement: &Announcement) -> Option<String> {
    announcement.scheduled_publish_at.map(|at| {
        let abbr = announcement
            .scheduled_zone_abbr()
            .unwrap_or_else(|| "UTC".to_string());
        format!("{} {}", at.format("%b %d, %Y %H:%M"), abbr)
    })
}

/// Who can see `announcement` right now. `draft_lead` opens the sentence
/// for a plain draft, which reads differently straight after a save than
/// on a later visit.
fn visibility_notice(announcement: &Announcement, draft_lead: &str) -> VisibilityNotice {
    let (hidden, text) = if announcement.published_at.is_some() {
        let audience = if announcement.is_public {
            "members and on the public site"
        } else {
            "members"
        };
        (false, format!("Published — visible to {}.", audience))
    } else if let Some(at) = scheduled_display(announcement) {
        (
            true,
            format!(
                "Scheduled — will publish at {}. Not visible to anyone until then.",
                at
            ),
        )
    } else {
        (
            true,
            format!(
                "{} DRAFT — not visible to anyone until published.",
                draft_lead
            ),
        )
    };
    VisibilityNotice { hidden, text }
}

async fn announcement_type_options(service: &AnnouncementBasicTypeService) -> Vec<TypeOption> {
    service
        .0
        .list(false)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|t| TypeOption {
            id: t.id.to_string(),
            name: t.name,
            slug: t.slug,
            color: t.color,
        })
        .collect()
}

/// Simple struct for type options in dropdowns
#[derive(Clone)]
pub struct TypeOption {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub color: Option<String>,
}

#[derive(Template)]
#[template(path = "admin/announcements.html")]
pub struct AdminAnnouncementsTemplate {
    pub base: BaseContext,
    pub announcements: Vec<AdminAnnouncementInfo>,
    pub total_announcements: i64,
    pub current_page: i64,
    pub per_page: i64,
    pub total_pages: i64,
    pub search_query: String,
    pub type_filter: String,
    pub status_filter: String,
    pub sort_field: String,
    pub sort_order: String,
}

#[derive(Template)]
#[template(path = "admin/announcements_table.html")]
pub struct AdminAnnouncementsTableTemplate {
    pub announcements: Vec<AdminAnnouncementInfo>,
    pub total_announcements: i64,
    pub current_page: i64,
    pub per_page: i64,
    pub total_pages: i64,
    pub search_query: String,
    pub type_filter: String,
    pub status_filter: String,
    pub sort_field: String,
    pub sort_order: String,
}

pub struct AdminAnnouncementInfo {
    pub id: String,
    pub title: String,
    pub announcement_type: String,
    pub is_public: bool,
    pub featured: bool,
    pub published_at: Option<String>,
    pub is_published: bool,
    /// A draft with a publish time set — still not visible to anyone.
    pub is_scheduled: bool,
    pub created_at: String,
    pub content_preview: String,
    pub image_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AdminAnnouncementsQuery {
    pub q: Option<String>,
    #[serde(rename = "type")]
    pub announcement_type: Option<String>,
    pub status: Option<String>,
    pub page: Option<i64>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

pub async fn admin_announcements_page(
    State(announcement_repo): State<Arc<dyn AnnouncementRepository>>,
    State(csrf_service): State<Arc<CsrfService>>,
    headers: axum::http::HeaderMap,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
    Query(query): Query<AdminAnnouncementsQuery>,
) -> impl IntoResponse {
    let is_htmx = headers.get("HX-Request").is_some();

    let base = BaseContext::for_member(&csrf_service, &current_user, &session_info).await;

    let page = query.page.unwrap_or(1).max(1);
    let per_page: i64 = 20;

    let search_query = query.q.clone().unwrap_or_default().to_lowercase();
    let type_filter = query.announcement_type.clone().unwrap_or_default();
    let status_filter = query.status.clone().unwrap_or_default();
    let sort_field = query
        .sort
        .clone()
        .unwrap_or_else(|| "created_at".to_string());
    let sort_order = query.order.clone().unwrap_or_else(|| "desc".to_string());

    let all_announcements = announcement_repo.list(1000, 0).await.unwrap_or_default();

    let mut filtered_announcements: Vec<_> = all_announcements
        .into_iter()
        .filter(|a| {
            if !search_query.is_empty() {
                let matches = a.title.to_lowercase().contains(&search_query)
                    || a.content.to_lowercase().contains(&search_query);
                if !matches {
                    return false;
                }
            }
            if !type_filter.is_empty() && format!("{:?}", a.announcement_type) != type_filter {
                return false;
            }
            if !status_filter.is_empty() {
                let is_published = a.published_at.is_some();
                match status_filter.as_str() {
                    "published" => {
                        if !is_published {
                            return false;
                        }
                    }
                    "draft" => {
                        if is_published {
                            return false;
                        }
                    }
                    "featured" => {
                        if !a.featured {
                            return false;
                        }
                    }
                    "public" => {
                        if !a.is_public {
                            return false;
                        }
                    }
                    _ => {}
                }
            }
            true
        })
        .collect();

    match sort_field.as_str() {
        "title" => {
            filtered_announcements.sort_by(|a, b| {
                if sort_order == "asc" {
                    a.title.to_lowercase().cmp(&b.title.to_lowercase())
                } else {
                    b.title.to_lowercase().cmp(&a.title.to_lowercase())
                }
            });
        }
        "type" => {
            filtered_announcements.sort_by(|a, b| {
                let a_type = format!("{:?}", a.announcement_type);
                let b_type = format!("{:?}", b.announcement_type);
                if sort_order == "asc" {
                    a_type.cmp(&b_type)
                } else {
                    b_type.cmp(&a_type)
                }
            });
        }
        "published_at" => {
            filtered_announcements.sort_by(|a, b| {
                if sort_order == "asc" {
                    a.published_at.cmp(&b.published_at)
                } else {
                    b.published_at.cmp(&a.published_at)
                }
            });
        }
        _ => {
            filtered_announcements.sort_by(|a, b| {
                if sort_order == "asc" {
                    a.created_at.cmp(&b.created_at)
                } else {
                    b.created_at.cmp(&a.created_at)
                }
            });
        }
    }

    let total_announcements = filtered_announcements.len() as i64;
    let total_pages = (total_announcements + per_page - 1) / per_page;
    let offset = ((page - 1) * per_page) as usize;
    let paginated_announcements: Vec<AdminAnnouncementInfo> = filtered_announcements
        .into_iter()
        .skip(offset)
        .take(per_page as usize)
        .map(|a| {
            // Char-boundary-safe truncation: `&a.content[..100]` would panic
            // when byte index 100 lands inside a multi-byte UTF-8 character.
            let preview = crate::util::string::truncate_chars(&a.content, 100);
            let content_preview = if preview.len() < a.content.len() {
                format!("{}...", preview)
            } else {
                a.content.clone()
            };
            AdminAnnouncementInfo {
                id: a.id.to_string(),
                title: a.title,
                announcement_type: format!("{:?}", a.announcement_type),
                is_public: a.is_public,
                featured: a.featured,
                published_at: a
                    .published_at
                    .map(|dt| dt.format("%b %d, %Y %H:%M").to_string()),
                is_published: a.published_at.is_some(),
                is_scheduled: a.published_at.is_none() && a.scheduled_publish_at.is_some(),
                created_at: a.created_at.format("%b %d, %Y").to_string(),
                content_preview,
                image_url: a.image_url,
            }
        })
        .collect();

    let search_query_val = query.q.unwrap_or_default();
    let type_filter_val = query.announcement_type.unwrap_or_default();
    let status_filter_val = query.status.unwrap_or_default();

    if is_htmx {
        HtmlTemplate(AdminAnnouncementsTableTemplate {
            announcements: paginated_announcements,
            total_announcements,
            current_page: page,
            per_page,
            total_pages,
            search_query: search_query_val,
            type_filter: type_filter_val,
            status_filter: status_filter_val,
            sort_field,
            sort_order,
        })
        .into_response()
    } else {
        HtmlTemplate(AdminAnnouncementsTemplate {
            base,
            announcements: paginated_announcements,
            total_announcements,
            current_page: page,
            per_page,
            total_pages,
            search_query: search_query_val,
            type_filter: type_filter_val,
            status_filter: status_filter_val,
            sort_field,
            sort_order,
        })
        .into_response()
    }
}

#[derive(Template)]
#[template(path = "admin/announcement_detail.html")]
pub struct AdminAnnouncementDetailTemplate {
    pub base: BaseContext,
    pub announcement: AdminAnnouncementDetail,
    pub announcement_types: Vec<TypeOption>,
    /// Whether a companion public site is configured. Gates the resend
    /// control entirely — see `AdminEventDetailTemplate`.
    pub public_site_configured: bool,
    /// Who can see the announcement: always shown for one nobody can
    /// see yet, and right after a create for any.
    pub notice: Option<VisibilityNotice>,
}

pub struct AdminAnnouncementDetail {
    pub id: String,
    pub title: String,
    /// Raw Markdown source of truth — shown in the edit textarea.
    pub content: String,
    /// Server-rendered sanitized HTML preview of `content` (read-only). The
    /// textarea edits the raw Markdown; this shows how it will display.
    pub content_html: String,
    pub announcement_type: String,
    pub is_public: bool,
    pub featured: bool,
    pub image_url: Option<String>,
    pub published_at: Option<String>,
    pub is_published: bool,
    pub created_at: String,
    pub updated_at: String,
    /// Form-input value for the `datetime-local` field — empty string
    /// if not scheduled, else the `YYYY-MM-DDTHH:MM` org-local wall-clock.
    pub scheduled_publish_at_input: String,
    /// Human-friendly display for the sidebar — None if not scheduled.
    pub scheduled_publish_at_display: Option<String>,
}

// Eight extractors, all of them state or request context — the count is
// axum's calling convention, not a signature that wants splitting.
#[allow(clippy::too_many_arguments)]
pub async fn admin_announcement_detail_page(
    State(announcement_repo): State<Arc<dyn AnnouncementRepository>>,
    State(announcement_type_service): State<AnnouncementBasicTypeService>,
    State(csrf_service): State<Arc<CsrfService>>,
    State(public_site): State<Arc<PublicSiteNotifier>>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
    Path(announcement_id): Path<String>,
    Query(query): Query<SavedQuery>,
) -> impl IntoResponse {
    let id = match uuid::Uuid::parse_str(&announcement_id) {
        Ok(id) => id,
        Err(_) => {
            return partials::admin_alert("error", "Invalid announcement ID", false).into_response()
        }
    };

    let announcement = match announcement_repo.find_by_id(id).await {
        Ok(Some(a)) => a,
        Ok(None) => {
            return partials::admin_alert("error", "Announcement not found", false).into_response()
        }
        Err(_) => {
            return partials::admin_alert("error", "Error loading announcement", false)
                .into_response()
        }
    };

    let base = BaseContext::for_member(&csrf_service, &current_user, &session_info).await;

    let scheduled_publish_at_input = announcement
        .scheduled_publish_at
        .map(|dt| dt.format("%Y-%m-%dT%H:%M").to_string())
        .unwrap_or_default();
    let scheduled_publish_at_display = scheduled_display(&announcement);
    let notice = if query.just_saved() {
        Some(visibility_notice(&announcement, "Saved as a"))
    } else {
        Some(visibility_notice(&announcement, "This is a")).filter(|notice| notice.hidden)
    };

    let content_html = crate::util::markdown::render_markdown(&announcement.content);
    let detail = AdminAnnouncementDetail {
        id: announcement.id.to_string(),
        title: announcement.title,
        content: announcement.content,
        content_html,
        announcement_type: format!("{:?}", announcement.announcement_type),
        is_public: announcement.is_public,
        featured: announcement.featured,
        image_url: announcement.image_url,
        published_at: announcement
            .published_at
            .map(|dt| dt.format("%b %d, %Y %H:%M").to_string()),
        is_published: announcement.published_at.is_some(),
        created_at: announcement
            .created_at
            .format("%b %d, %Y %H:%M")
            .to_string(),
        updated_at: announcement
            .updated_at
            .format("%b %d, %Y %H:%M")
            .to_string(),
        scheduled_publish_at_input,
        scheduled_publish_at_display,
    };

    HtmlTemplate(AdminAnnouncementDetailTemplate {
        base,
        announcement: detail,
        announcement_types: announcement_type_options(&announcement_type_service).await,
        public_site_configured: public_site.is_configured().await,
        notice,
    })
    .into_response()
}

#[derive(Template)]
#[template(path = "admin/announcement_new.html")]
pub struct AdminNewAnnouncementTemplate {
    pub base: BaseContext,
    pub announcement_types: Vec<TypeOption>,
    pub form: AnnouncementFormValues,
    /// Set when this page is the answer to a submission that was not
    /// saved.
    pub failure: Option<FormFailure>,
}

pub async fn admin_new_announcement_page(
    State(announcement_type_service): State<AnnouncementBasicTypeService>,
    State(csrf_service): State<Arc<CsrfService>>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
) -> impl IntoResponse {
    HtmlTemplate(AdminNewAnnouncementTemplate {
        base: BaseContext::for_member(&csrf_service, &current_user, &session_info).await,
        announcement_types: announcement_type_options(&announcement_type_service).await,
        form: AnnouncementFormValues::default(),
        failure: None,
    })
    .into_response()
}

// Eight extractors, all of them state or request context — the count is
// axum's calling convention, not a signature that wants splitting.
#[allow(clippy::too_many_arguments)]
pub async fn admin_create_announcement(
    State(settings): State<Arc<Settings>>,
    State(settings_service): State<Arc<SettingsService>>,
    State(announcement_admin_service): State<Arc<AnnouncementAdminService>>,
    State(announcement_type_service): State<AnnouncementBasicTypeService>,
    State(csrf_service): State<Arc<CsrfService>>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
    mut multipart: Multipart,
) -> Response {
    let uploads_dir = settings.server.uploads_path();
    let mut submitted = SubmittedForm::read(&mut multipart, &uploads_dir).await;
    let form = AnnouncementFormValues::from_submitted(&submitted);

    let mut errors = submitted.read_errors();
    let fields = submitted.validated(&mut errors, || form.fields(true));

    if let Some(fields) = fields.filter(|_| errors.is_empty()) {
        let input = CreateAnnouncementInput {
            title: fields.title,
            content: fields.content,
            announcement_type: fields.announcement_type,
            announcement_type_id: None,
            is_public: fields.is_public,
            featured: fields.featured,
            image_url: submitted.image_url().map(str::to_string),
            publish_now: form.publish_now,
            scheduled_publish_at: fields.scheduled_publish_at,
            // Freeze the schedule's zone from the current org setting.
            // The naive form input is stored as-is (no conversion); the
            // zone is what lets the runner derive the correct publish
            // instant. Mirrors event create.
            scheduled_publish_timezone: settings_service.org_timezone().await.name().to_string(),
        };

        match announcement_admin_service
            .create(current_user.member.id, input)
            .await
        {
            Ok(created) => {
                return Redirect::to(&format!(
                    "/portal/admin/announcements/{}{}",
                    created.id,
                    SavedQuery::SUFFIX
                ))
                .into_response()
            }
            Err(e) => errors.push(format!("Error creating announcement: {}", e)),
        }
    }
    submitted.discard_image(&uploads_dir).await;

    forms::unprocessable(AdminNewAnnouncementTemplate {
        base: BaseContext::for_member(&csrf_service, &current_user, &session_info).await,
        announcement_types: announcement_type_options(&announcement_type_service).await,
        failure: Some(submitted.failure(errors)),
        form,
    })
}

pub async fn admin_update_announcement(
    State(settings): State<Arc<Settings>>,
    State(settings_service): State<Arc<SettingsService>>,
    State(announcement_repo): State<Arc<dyn AnnouncementRepository>>,
    State(announcement_admin_service): State<Arc<AnnouncementAdminService>>,
    Extension(current_user): Extension<CurrentUser>,
    Path(announcement_id): Path<String>,
    mut multipart: Multipart,
) -> impl IntoResponse {
    let id = match uuid::Uuid::parse_str(&announcement_id) {
        Ok(id) => id,
        Err(_) => {
            return partials::admin_alert("error", "Invalid announcement ID", false).into_response()
        }
    };

    let existing = match announcement_repo.find_by_id(id).await {
        Ok(Some(a)) => a,
        Ok(None) => {
            return partials::admin_alert("error", "Announcement not found", false).into_response()
        }
        Err(_) => {
            return partials::admin_alert("error", "Error loading announcement", false)
                .into_response()
        }
    };

    let uploads_dir = settings.server.uploads_path();
    let mut submitted = SubmittedForm::read(&mut multipart, &uploads_dir).await;
    let mut errors = submitted.read_errors();
    let fields = submitted.validated(&mut errors, || {
        AnnouncementFormValues::from_submitted(&submitted).fields(false)
    });
    let Some(fields) = fields.filter(|_| errors.is_empty()) else {
        submitted.discard_image(&uploads_dir).await;
        return partials::admin_alert("error", &errors.join(". "), false).into_response();
    };

    // Determine final image_url: new upload > remove > keep existing.
    // Capture the old URL so we can delete it from disk after save.
    let old_image = existing.image_url.clone();
    let image_url = match submitted.image_url() {
        Some(uploaded) => Some(uploaded.to_string()),
        None if submitted.checked("remove_image") => None,
        None => old_image.clone(),
    };
    let image_to_delete = old_image.filter(|old| image_url.as_ref() != Some(old));

    let input = UpdateAnnouncementInput {
        title: fields.title,
        content: fields.content,
        announcement_type: fields.announcement_type,
        announcement_type_id: existing.announcement_type_id,
        is_public: fields.is_public,
        featured: fields.featured,
        image_url,
        scheduled_publish_at: fields.scheduled_publish_at,
        // Re-freeze the schedule's zone from the current org setting on
        // each submission (the edit form re-submits the schedule
        // wall-clock too).
        scheduled_publish_timezone: settings_service.org_timezone().await.name().to_string(),
    };

    match announcement_admin_service
        .update(current_user.member.id, id, input)
        .await
    {
        Ok((updated, public_site)) => {
            crate::web::uploads::delete_if_upload(&uploads_dir, image_to_delete.as_deref()).await;
            let mut msg = format!(
                "Announcement updated successfully. {}",
                visibility_notice(&updated, "This is a").text
            );
            // When the edit withdrew the announcement from the public
            // API, the admin is told plainly whether the public site
            // kept up, and where to retry when it did not.
            if let Some(note) = public_site.admin_note() {
                msg.push(' ');
                msg.push_str(&note);
            }
            let level = if public_site.is_failed() {
                "warning"
            } else {
                "success"
            };
            partials::admin_alert(level, &msg, false).into_response()
        }
        Err(e) => {
            submitted.discard_image(&uploads_dir).await;
            partials::admin_alert(
                "error",
                &format!("Error updating announcement: {}", e),
                false,
            )
            .into_response()
        }
    }
}

pub async fn admin_delete_announcement(
    State(settings): State<Arc<Settings>>,
    State(announcement_repo): State<Arc<dyn AnnouncementRepository>>,
    State(announcement_admin_service): State<Arc<AnnouncementAdminService>>,
    Extension(current_user): Extension<CurrentUser>,
    Path(announcement_id): Path<String>,
) -> impl IntoResponse {
    let id = match uuid::Uuid::parse_str(&announcement_id) {
        Ok(id) => id,
        Err(_) => {
            return partials::admin_alert("error", "Invalid announcement ID", false).into_response()
        }
    };

    let image_to_delete = announcement_repo
        .find_by_id(id)
        .await
        .ok()
        .flatten()
        .and_then(|a| a.image_url);

    match announcement_admin_service
        .delete(current_user.member.id, id)
        .await
    {
        Ok(public_site) => {
            crate::web::uploads::delete_if_upload(
                &settings.server.uploads_path(),
                image_to_delete.as_deref(),
            )
            .await;
            partials::redirect_or_warn(
                "/portal/admin/announcements",
                &public_site,
                "Announcement deleted.",
            )
        }
        Err(e) => partials::admin_alert(
            "error",
            &format!("Error deleting announcement: {}", e),
            false,
        )
        .into_response(),
    }
}

pub async fn admin_publish_announcement(
    State(announcement_admin_service): State<Arc<AnnouncementAdminService>>,
    Extension(current_user): Extension<CurrentUser>,
    Path(announcement_id): Path<String>,
) -> impl IntoResponse {
    let id = match uuid::Uuid::parse_str(&announcement_id) {
        Ok(id) => id,
        Err(_) => {
            return partials::admin_alert("error", "Invalid announcement ID", false).into_response()
        }
    };

    match announcement_admin_service
        .publish(current_user.member.id, id)
        .await
    {
        Ok(_) => axum::response::Redirect::to(&format!("/portal/admin/announcements/{}", id))
            .into_response(),
        Err(e) => partials::admin_alert(
            "error",
            &format!("Error publishing announcement: {}", e),
            false,
        )
        .into_response(),
    }
}

pub async fn admin_unpublish_announcement(
    State(announcement_admin_service): State<Arc<AnnouncementAdminService>>,
    Extension(current_user): Extension<CurrentUser>,
    Path(announcement_id): Path<String>,
) -> impl IntoResponse {
    let id = match uuid::Uuid::parse_str(&announcement_id) {
        Ok(id) => id,
        Err(_) => {
            return partials::admin_alert("error", "Invalid announcement ID", false).into_response()
        }
    };

    match announcement_admin_service
        .unpublish(current_user.member.id, id)
        .await
    {
        // Unpublishing is the archetypal withdrawal: the admin gets a
        // plain answer about whether the public site is up to date, and
        // stays on a page that carries the resend control when it is not.
        Ok((_, public_site)) if public_site.is_failed() => partials::admin_alert(
            "warning",
            &format!(
                "Announcement unpublished. {}",
                public_site.admin_note().unwrap_or_default()
            ),
            false,
        )
        .into_response(),
        Ok(_) => axum::response::Redirect::to(&format!("/portal/admin/announcements/{}", id))
            .into_response(),
        Err(e) => partials::admin_alert(
            "error",
            &format!("Error unpublishing announcement: {}", e),
            false,
        )
        .into_response(),
    }
}

/// Resend this announcement's current state to the configured public
/// site. Mirrors the event resend control — same purpose, same
/// independence from the rest of the capability working.
pub async fn admin_resend_announcement_to_public_site(
    State(public_site): State<Arc<PublicSiteNotifier>>,
    Path(announcement_id): Path<String>,
) -> impl IntoResponse {
    let Ok(id) = uuid::Uuid::parse_str(&announcement_id) else {
        return partials::admin_alert("error", "Invalid announcement ID", false);
    };
    partials::resend_result(
        public_site
            .resend(public_site_kind::KIND_ANNOUNCEMENT, id)
            .await,
    )
}
