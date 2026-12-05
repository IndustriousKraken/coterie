//! The "new event" form and its incomplete drafts.
//!
//! A submission either becomes a real event or is kept as a draft — it
//! is never just dropped. The new-event route and the draft route run
//! the same [`submit`]; they differ only in whether a draft already
//! exists to save over.

use std::sync::Arc;

use askama::Template;
use axum::{
    extract::{Multipart, Path, State},
    response::{IntoResponse, Redirect, Response},
    Extension,
};

use crate::{
    api::{
        middleware::auth::{CurrentUser, SessionInfo},
        state::EventBasicTypeService,
    },
    auth::CsrfService,
    config::Settings,
    domain::{FormDraft, FormDraftKind},
    service::{
        event_admin_service::{CreateEventInput, EventAdminService},
        form_draft_service::FormDraftService,
        settings_service::SettingsService,
    },
    web::{
        portal::admin::{
            drafts::{self, DraftView, Lookup, Unsaved},
            forms::{self, FormFailure, SavedQuery, SubmittedForm, TypeOption},
        },
        templates::{BaseContext, HtmlTemplate},
    },
};

use super::EventFormValues;

const KIND: FormDraftKind = FormDraftKind::Event;

#[derive(Template)]
#[template(path = "admin/event_new.html")]
pub struct AdminNewEventTemplate {
    pub base: BaseContext,
    pub event_types: Vec<TypeOption>,
    pub form: EventFormValues,
    /// Set when this page is the answer to a submission that could be
    /// kept nowhere — neither as an event nor as a draft.
    pub failure: Option<FormFailure>,
    /// Set when the form is showing an incomplete draft.
    pub draft: Option<DraftView>,
}

impl AdminNewEventTemplate {
    fn kept_image(&self) -> Option<&str> {
        DraftView::image_of(&self.draft)
    }
}

/// Everything a submission of the form needs, gathered by the two
/// routes that accept one.
struct Submission {
    settings: Arc<Settings>,
    settings_service: Arc<SettingsService>,
    event_admin_service: Arc<EventAdminService>,
    event_type_service: EventBasicTypeService,
    draft_service: Arc<FormDraftService>,
    csrf_service: Arc<CsrfService>,
    current_user: CurrentUser,
    session_info: SessionInfo,
}

impl Submission {
    async fn base(&self) -> BaseContext {
        BaseContext::for_member(&self.csrf_service, &self.current_user, &self.session_info).await
    }

    async fn types(&self) -> Vec<TypeOption> {
        forms::type_options(&self.event_type_service.0, None).await
    }
}

pub async fn admin_new_event_page(
    State(event_type_service): State<EventBasicTypeService>,
    State(csrf_service): State<Arc<CsrfService>>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
) -> impl IntoResponse {
    HtmlTemplate(AdminNewEventTemplate {
        base: BaseContext::for_member(&csrf_service, &current_user, &session_info).await,
        event_types: forms::type_options(&event_type_service.0, None).await,
        form: EventFormValues::for_new(),
        failure: None,
        draft: None,
    })
    .into_response()
}

// Nine extractors, all of them state or request context — the count is
// axum's calling convention, not a signature that wants splitting.
#[allow(clippy::too_many_arguments)]
pub async fn admin_create_event(
    State(settings): State<Arc<Settings>>,
    State(settings_service): State<Arc<SettingsService>>,
    State(event_admin_service): State<Arc<EventAdminService>>,
    State(event_type_service): State<EventBasicTypeService>,
    State(draft_service): State<Arc<FormDraftService>>,
    State(csrf_service): State<Arc<CsrfService>>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
    multipart: Multipart,
) -> Response {
    let submission = Submission {
        settings,
        settings_service,
        event_admin_service,
        event_type_service,
        draft_service,
        csrf_service,
        current_user,
        session_info,
    };
    submit(submission, None, multipart).await
}

pub async fn admin_event_draft_page(
    State(event_type_service): State<EventBasicTypeService>,
    State(draft_service): State<Arc<FormDraftService>>,
    State(csrf_service): State<Arc<CsrfService>>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
    Path(draft_id): Path<String>,
) -> Response {
    let base = BaseContext::for_member(&csrf_service, &current_user, &session_info).await;
    let Lookup::Found(draft) = drafts::lookup(&draft_service, KIND, &draft_id).await else {
        return drafts::not_found(base, KIND);
    };
    let Some(form) = EventFormValues::from_json(&draft.form_json) else {
        return drafts::unreadable(base, &draft);
    };
    HtmlTemplate(AdminNewEventTemplate {
        base,
        event_types: forms::type_options(&event_type_service.0, None).await,
        form,
        failure: None,
        draft: Some(DraftView::of(&draft)),
    })
    .into_response()
}

// Ten extractors, all of them state or request context — the count is
// axum's calling convention, not a signature that wants splitting.
#[allow(clippy::too_many_arguments)]
pub async fn admin_submit_event_draft(
    State(settings): State<Arc<Settings>>,
    State(settings_service): State<Arc<SettingsService>>,
    State(event_admin_service): State<Arc<EventAdminService>>,
    State(event_type_service): State<EventBasicTypeService>,
    State(draft_service): State<Arc<FormDraftService>>,
    State(csrf_service): State<Arc<CsrfService>>,
    Extension(current_user): Extension<CurrentUser>,
    Extension(session_info): Extension<SessionInfo>,
    Path(draft_id): Path<String>,
    multipart: Multipart,
) -> Response {
    let submission = Submission {
        settings,
        settings_service,
        event_admin_service,
        event_type_service,
        draft_service,
        csrf_service,
        current_user,
        session_info,
    };
    // A draft another admin removed while this one was editing is not a
    // reason to refuse the edit: it is handled as a fresh submission.
    let draft = match drafts::lookup(&submission.draft_service, KIND, &draft_id).await {
        Lookup::Malformed => return drafts::not_found(submission.base().await, KIND),
        Lookup::Missing => None,
        Lookup::Found(draft) => Some(*draft),
    };
    submit(submission, draft, multipart).await
}

async fn submit(ctx: Submission, draft: Option<FormDraft>, mut multipart: Multipart) -> Response {
    let uploads_dir = ctx.settings.server.uploads_path();
    let actor_id = ctx.current_user.member.id;
    let mut submitted = SubmittedForm::read(&mut multipart, &uploads_dir).await;
    let form = EventFormValues::from_submitted(&submitted);
    let image_url = drafts::image_for(&submitted, draft.as_ref());
    let types = ctx.types().await;

    let mut errors = submitted.read_errors();
    if !submitted.wants_draft() {
        let fields = submitted.validated(&mut errors, || form.fields(&types, None));
        let series = submitted.validated(&mut errors, || form.series());

        if let (Some(fields), Some(series), true) = (fields, series, errors.is_empty()) {
            let input = CreateEventInput {
                title: fields.title,
                description: fields.description,
                event_type: fields.event_type,
                event_type_id: fields.event_type_id,
                visibility: fields.visibility,
                start_time: fields.start_time,
                end_time: fields.end_time,
                // Freeze the event's zone from the current org setting.
                // The naive form input is stored as-is (no conversion);
                // the zone is what makes the public/iCal read path derive
                // the correct instant.
                timezone: ctx.settings_service.org_timezone().await.name().to_string(),
                location: fields.location,
                max_attendees: fields.max_attendees,
                rsvp_required: fields.rsvp_required,
                member_price_cents: fields.member_price_cents,
                guest_price_cents: fields.guest_price_cents,
                guest_registration_enabled: fields.guest_registration_enabled,
                image_url: image_url.clone(),
                recurrence: series.recurrence,
                recurrence_until: series.until,
                series_pricing: series.pricing,
            };

            match ctx.event_admin_service.create(actor_id, input).await {
                Ok(created) => {
                    if let Some(draft) = &draft {
                        drafts::promoted(
                            &ctx.draft_service,
                            &uploads_dir,
                            actor_id,
                            draft,
                            created.id,
                        )
                        .await;
                    }
                    return Redirect::to(&format!(
                        "/portal/admin/events/{}{}",
                        created.id,
                        SavedQuery::SUFFIX
                    ))
                    .into_response();
                }
                Err(e) => errors.push(format!("Error creating event: {}", e)),
            }
        }
    }

    let unsaved = Unsaved {
        kind: KIND,
        draft: draft.as_ref(),
        form_json: form.to_json(),
        image_url,
        errors,
    };
    let errors = match drafts::keep_or_report(
        &ctx.draft_service,
        &uploads_dir,
        actor_id,
        &mut submitted,
        unsaved,
    )
    .await
    {
        Ok(to_draft) => return to_draft,
        Err(errors) => errors,
    };

    // An empty body says nothing about the draft it was sent to, so the
    // page shows that draft as stored, under this attempt's problems.
    let stored = draft
        .as_ref()
        .filter(|_| submitted.is_empty())
        .and_then(|draft| EventFormValues::from_json(&draft.form_json));
    forms::unprocessable(AdminNewEventTemplate {
        base: ctx.base().await,
        event_types: types,
        failure: Some(submitted.failure(errors)),
        form: stored.unwrap_or(form),
        draft: draft.as_ref().map(DraftView::of),
    })
}
