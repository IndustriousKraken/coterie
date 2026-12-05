//! Admin handlers for the three configurable type lists.
//!
//! Event and announcement types share one set of handlers parameterized by
//! `BasicTypeKind`; the kind comes from the URL path (`/types/:kind/...`).
//! Membership types keep their own handler set because membership has extra
//! fields (fee, billing period) and extra validation.
//!
//! Every form here is an ordinary full-page POST. A submission that is not
//! saved re-renders its page (422) with the errors and what was typed; a
//! record that is not there answers with the not-found page.

use std::sync::Arc;

use askama::Template;
use axum::{
    async_trait,
    extract::{FromRef, FromRequestParts, Path, State},
    http::request::Parts,
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    api::state::{AnnouncementBasicTypeService, AppState, EventBasicTypeService},
    domain::{
        BasicType, BasicTypeKind, CreateBasicTypeRequest, CreateMembershipTypeRequest,
        MembershipTypeConfig, UpdateBasicTypeRequest, UpdateMembershipTypeRequest,
    },
    error::AppError,
    service::{
        audit_service::AuditService, basic_type_service::BasicTypeService,
        membership_type_service::MembershipTypeService,
    },
    web::{
        portal::{
            admin::forms::FormErrors,
            form_page::{self, Missing, Viewer},
        },
        templates::BaseContext,
    },
};

const TYPES_PAGE: &str = "/portal/admin/types";
const BACK_TO_TYPES: &str = "Back to type management";

const MISSING_KIND: Missing = Missing {
    what: "page",
    back_href: TYPES_PAGE,
    back_label: BACK_TO_TYPES,
};
const MISSING_MEMBERSHIP_TYPE: Missing = Missing {
    what: "membership type",
    back_href: TYPES_PAGE,
    back_label: BACK_TO_TYPES,
};

fn missing_basic_type(kind: BasicTypeKind) -> Missing {
    Missing {
        what: kind.display_name(),
        back_href: TYPES_PAGE,
        back_label: BACK_TO_TYPES,
    }
}

fn non_blank(value: String) -> Option<String> {
    Some(value).filter(|v| !v.trim().is_empty())
}

// =============================================================================
// Type Info Structs for Templates
// =============================================================================

#[derive(Clone)]
pub struct TypeInfo {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub description: Option<String>,
    pub color: Option<String>,
    pub icon: Option<String>,
    pub sort_order: i32,
    pub is_active: bool,
    pub usage_count: i64,
}

impl From<BasicType> for TypeInfo {
    fn from(t: BasicType) -> Self {
        Self {
            id: t.id.to_string(),
            name: t.name,
            slug: t.slug,
            description: t.description,
            color: t.color,
            icon: t.icon,
            sort_order: t.sort_order,
            is_active: t.is_active,
            usage_count: 0,
        }
    }
}

#[derive(Clone)]
pub struct MembershipTypeInfo {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub description: Option<String>,
    pub color: Option<String>,
    pub icon: Option<String>,
    pub sort_order: i32,
    pub is_active: bool,
    pub fee_cents: i32,
    pub fee_dollars: String,
    pub billing_period: String,
    pub usage_count: i64,
}

impl From<MembershipTypeConfig> for MembershipTypeInfo {
    fn from(t: MembershipTypeConfig) -> Self {
        let fee_dollars = format!("{:.2}", t.fee_dollars());
        Self {
            id: t.id.to_string(),
            name: t.name,
            slug: t.slug,
            description: t.description,
            color: t.color,
            icon: t.icon,
            sort_order: t.sort_order,
            is_active: t.is_active,
            fee_cents: t.fee_cents,
            fee_dollars,
            billing_period: t.billing_period,
            usage_count: 0,
        }
    }
}

// =============================================================================
// Types Overview Page (lists all three type categories)
// =============================================================================

#[derive(Template)]
#[template(path = "admin/types/index.html")]
pub struct AdminTypesTemplate {
    pub base: BaseContext,
    pub event_types: Vec<TypeInfo>,
    pub announcement_types: Vec<TypeInfo>,
    pub membership_types: Vec<MembershipTypeInfo>,
    pub error_message: Option<String>,
}

/// Everything a handler needs to render one of this module's pages.
pub struct TypesPage {
    viewer: Viewer,
    event_type_service: Arc<BasicTypeService>,
    announcement_type_service: Arc<BasicTypeService>,
    membership_type_service: Arc<MembershipTypeService>,
}

impl TypesPage {
    async fn base(&self) -> BaseContext {
        self.viewer.base().await
    }

    fn actor(&self) -> Uuid {
        self.viewer.current_user.member.id
    }

    fn basic_service(&self, kind: BasicTypeKind) -> &BasicTypeService {
        match kind {
            BasicTypeKind::Event => &self.event_type_service,
            BasicTypeKind::Announcement => &self.announcement_type_service,
        }
    }

    async fn missing(&self, missing: Missing) -> Response {
        self.viewer.missing(missing).await
    }

    /// The overview, optionally under a banner saying why a delete was
    /// refused.
    async fn overview(&self, error_message: Option<String>) -> Response {
        let failed = error_message.is_some();
        let page = AdminTypesTemplate {
            base: self.base().await,
            event_types: basic_type_rows(&self.event_type_service).await,
            announcement_types: basic_type_rows(&self.announcement_type_service).await,
            membership_types: membership_type_rows(&self.membership_type_service).await,
            error_message,
        };
        form_page::page(page, failed)
    }

    async fn basic_form(
        &self,
        kind: BasicTypeKind,
        type_info: Option<TypeInfo>,
        is_edit: bool,
        errors: Vec<String>,
    ) -> Response {
        let base = self.base().await;
        let failed = !errors.is_empty();
        match kind {
            BasicTypeKind::Event => form_page::page(
                EventTypeFormTemplate {
                    base,
                    event_type: type_info,
                    is_edit,
                    errors,
                },
                failed,
            ),
            BasicTypeKind::Announcement => form_page::page(
                AnnouncementTypeFormTemplate {
                    base,
                    announcement_type: type_info,
                    is_edit,
                    errors,
                },
                failed,
            ),
        }
    }

    async fn membership_form(
        &self,
        membership_type: Option<MembershipTypeInfo>,
        is_edit: bool,
        errors: Vec<String>,
    ) -> Response {
        let failed = !errors.is_empty();
        form_page::page(
            MembershipTypeFormTemplate {
                base: self.base().await,
                membership_type,
                is_edit,
                errors,
            },
            failed,
        )
    }
}

#[async_trait]
impl FromRequestParts<AppState> for TypesPage {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Response> {
        Ok(Self {
            viewer: Viewer::from_request_parts(parts, state).await?,
            event_type_service: EventBasicTypeService::from_ref(state).0,
            announcement_type_service: AnnouncementBasicTypeService::from_ref(state).0,
            membership_type_service: Arc::<MembershipTypeService>::from_ref(state),
        })
    }
}

pub async fn admin_types_page(page: TypesPage) -> Response {
    page.overview(None).await
}

// =============================================================================
// Basic Types (Event + Announcement) Management
// =============================================================================
//
// Two Askama template structs exist because the two form templates use
// different field names (`event_type` vs `announcement_type`). The handler
// code is shared and dispatches on `BasicTypeKind` at the very edge.

#[derive(Template)]
#[template(path = "admin/types/event_type_form.html")]
pub struct EventTypeFormTemplate {
    pub base: BaseContext,
    pub event_type: Option<TypeInfo>,
    pub is_edit: bool,
    pub errors: Vec<String>,
}

#[derive(Template)]
#[template(path = "admin/types/announcement_type_form.html")]
pub struct AnnouncementTypeFormTemplate {
    pub base: BaseContext,
    pub announcement_type: Option<TypeInfo>,
    pub is_edit: bool,
    pub errors: Vec<String>,
}

fn parse_kind(kind_str: &str) -> Option<BasicTypeKind> {
    match kind_str {
        "event" => Some(BasicTypeKind::Event),
        "announcement" => Some(BasicTypeKind::Announcement),
        _ => None,
    }
}

fn audit_strings_for_kind(kind: BasicTypeKind, op: &'static str) -> (String, &'static str) {
    let entity_type = match kind {
        BasicTypeKind::Event => "event_type",
        BasicTypeKind::Announcement => "announcement_type",
    };
    (format!("{op}_{entity_type}"), entity_type)
}

pub async fn admin_new_basic_type_page(page: TypesPage, Path(kind_str): Path<String>) -> Response {
    let Some(kind) = parse_kind(&kind_str) else {
        return page.missing(MISSING_KIND).await;
    };
    page.basic_form(kind, None, false, Vec::new()).await
}

pub async fn admin_edit_basic_type_page(
    page: TypesPage,
    Path((kind_str, type_id)): Path<(String, String)>,
) -> Response {
    let Some(kind) = parse_kind(&kind_str) else {
        return page.missing(MISSING_KIND).await;
    };
    match find_basic_type(page.basic_service(kind), &type_id).await {
        Ok(Some(found)) => {
            page.basic_form(kind, Some(found.into()), true, Vec::new())
                .await
        }
        Ok(None) => page.missing(missing_basic_type(kind)).await,
        Err(e) => e.into_response(),
    }
}

async fn find_basic_type(
    service: &BasicTypeService,
    type_id: &str,
) -> Result<Option<BasicType>, AppError> {
    match Uuid::parse_str(type_id) {
        Ok(id) => service.get(id).await,
        Err(_) => Ok(None),
    }
}

// Form body for both event-type and announcement-type create/update.
// Every field defaults so a missing one is reported in the page rather
// than rejected by the extractor as a bare 422.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BasicTypeForm {
    pub name: String,
    pub slug: String,
    pub description: String,
    pub color: String,
    pub icon: String,
    pub is_active: Option<String>,
}

impl BasicTypeForm {
    fn errors(&self) -> FormErrors {
        let mut errors = FormErrors::default();
        errors.required("Name", &self.name);
        errors
    }

    /// The submission as the form template reads it, so a re-rendered
    /// page shows what was typed.
    fn into_info(self, id: String, is_active: bool) -> TypeInfo {
        TypeInfo {
            id,
            name: self.name,
            slug: self.slug,
            description: Some(self.description),
            color: non_blank(self.color),
            icon: Some(self.icon),
            sort_order: 0,
            is_active,
            usage_count: 0,
        }
    }
}

pub async fn admin_create_basic_type(
    page: TypesPage,
    State(audit_service): State<Arc<AuditService>>,
    Path(kind_str): Path<String>,
    axum::Form(form): axum::Form<BasicTypeForm>,
) -> Response {
    let Some(kind) = parse_kind(&kind_str) else {
        return page.missing(MISSING_KIND).await;
    };

    let mut errors = form.errors();
    if errors.is_empty() {
        let request = CreateBasicTypeRequest {
            name: form.name.clone(),
            slug: non_blank(form.slug.clone()),
            description: non_blank(form.description.clone()),
            color: non_blank(form.color.clone()),
            icon: non_blank(form.icon.clone()),
        };
        match page.basic_service(kind).create(request).await {
            Ok(created) => {
                let (action, entity_type) = audit_strings_for_kind(kind, "create");
                audit_service
                    .log(
                        Some(page.actor()),
                        &action,
                        entity_type,
                        &created.id.to_string(),
                        None,
                        Some(&created.name),
                        None,
                    )
                    .await;
                return Redirect::to(TYPES_PAGE).into_response();
            }
            Err(e) => errors.push(form_page::user_message(&e)),
        }
    }

    let typed = form.into_info(String::new(), true);
    page.basic_form(kind, Some(typed), false, errors.into_messages())
        .await
}

pub async fn admin_update_basic_type(
    page: TypesPage,
    State(audit_service): State<Arc<AuditService>>,
    Path((kind_str, type_id)): Path<(String, String)>,
    axum::Form(form): axum::Form<BasicTypeForm>,
) -> Response {
    let Some(kind) = parse_kind(&kind_str) else {
        return page.missing(MISSING_KIND).await;
    };
    let service = page.basic_service(kind);

    // The existing name is captured BEFORE mutating so the audit row's
    // old_value carries the pre-change name.
    let existing = match find_basic_type(service, &type_id).await {
        Ok(Some(found)) => found,
        Ok(None) => return page.missing(missing_basic_type(kind)).await,
        Err(e) => return e.into_response(),
    };

    let is_active = form.is_active.is_some();
    let mut errors = form.errors();
    if errors.is_empty() {
        // A blank colour means "leave it": the service rejects "" as an
        // invalid colour, which made a type without one unsaveable.
        let request = UpdateBasicTypeRequest {
            name: Some(form.name.clone()),
            description: Some(form.description.clone()),
            color: non_blank(form.color.clone()),
            icon: Some(form.icon.clone()),
            sort_order: None,
            is_active: Some(is_active),
        };
        match service.update(existing.id, request).await {
            Ok(updated) => {
                let (action, entity_type) = audit_strings_for_kind(kind, "update");
                audit_service
                    .log(
                        Some(page.actor()),
                        &action,
                        entity_type,
                        &existing.id.to_string(),
                        Some(&existing.name),
                        Some(&updated.name),
                        None,
                    )
                    .await;
                return Redirect::to(TYPES_PAGE).into_response();
            }
            Err(e) => errors.push(form_page::user_message(&e)),
        }
    }

    let typed = form.into_info(existing.id.to_string(), is_active);
    page.basic_form(kind, Some(typed), true, errors.into_messages())
        .await
}

pub async fn admin_delete_basic_type(
    page: TypesPage,
    State(audit_service): State<Arc<AuditService>>,
    Path((kind_str, type_id)): Path<(String, String)>,
) -> Response {
    let Some(kind) = parse_kind(&kind_str) else {
        return page.missing(MISSING_KIND).await;
    };
    let service = page.basic_service(kind);

    // The name is captured BEFORE deleting so the audit row records what
    // was removed.
    let existing = match find_basic_type(service, &type_id).await {
        Ok(Some(found)) => found,
        Ok(None) => return page.missing(missing_basic_type(kind)).await,
        Err(e) => return e.into_response(),
    };

    match service.delete(existing.id).await {
        Ok(()) => {
            let (action, entity_type) = audit_strings_for_kind(kind, "delete");
            audit_service
                .log(
                    Some(page.actor()),
                    &action,
                    entity_type,
                    &existing.id.to_string(),
                    Some(&existing.name),
                    None,
                    None,
                )
                .await;
            Redirect::to(TYPES_PAGE).into_response()
        }
        Err(e) => page.overview(Some(form_page::user_message(&e))).await,
    }
}

// =============================================================================
// Membership Types Management
// =============================================================================

#[derive(Template)]
#[template(path = "admin/types/membership_type_form.html")]
pub struct MembershipTypeFormTemplate {
    pub base: BaseContext,
    pub membership_type: Option<MembershipTypeInfo>,
    pub is_edit: bool,
    pub errors: Vec<String>,
}

pub async fn admin_new_membership_type_page(page: TypesPage) -> Response {
    page.membership_form(None, false, Vec::new()).await
}

pub async fn admin_edit_membership_type_page(
    page: TypesPage,
    Path(type_id): Path<String>,
) -> Response {
    match find_membership_type(&page.membership_type_service, &type_id).await {
        Ok(Some(found)) => {
            page.membership_form(Some(found.into()), true, Vec::new())
                .await
        }
        Ok(None) => page.missing(MISSING_MEMBERSHIP_TYPE).await,
        Err(e) => e.into_response(),
    }
}

async fn find_membership_type(
    service: &MembershipTypeService,
    type_id: &str,
) -> Result<Option<MembershipTypeConfig>, AppError> {
    match Uuid::parse_str(type_id) {
        Ok(id) => service.get(id).await,
        Err(_) => Ok(None),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct MembershipTypeForm {
    pub name: String,
    pub slug: String,
    pub description: String,
    pub color: String,
    pub icon: String,
    pub fee_dollars: String,
    pub billing_period: String,
    pub is_active: Option<String>,
}

impl MembershipTypeForm {
    /// Validate what the handler owns (the service checks the rest),
    /// returning the fee in cents when it parsed.
    fn validate(&self) -> (FormErrors, Option<i32>) {
        let mut errors = FormErrors::default();
        errors.required("Name", &self.name);
        let fee_cents = match self.fee_dollars.trim().parse::<f64>() {
            Ok(dollars) if dollars.is_finite() && (0.0..=999_999.99).contains(&dollars) => {
                Some((dollars * 100.0).round() as i32)
            }
            Ok(_) => {
                errors.push("Fee must be between $0.00 and $999,999.99");
                None
            }
            Err(_) => {
                errors.push("Fee must be a dollar amount, like 25.00");
                None
            }
        };
        (errors, fee_cents)
    }

    fn into_info(self, id: String, is_active: bool) -> MembershipTypeInfo {
        MembershipTypeInfo {
            id,
            name: self.name,
            slug: self.slug,
            description: Some(self.description),
            color: non_blank(self.color),
            icon: Some(self.icon),
            sort_order: 0,
            is_active,
            fee_cents: 0,
            fee_dollars: self.fee_dollars,
            billing_period: self.billing_period,
            usage_count: 0,
        }
    }
}

pub async fn admin_create_membership_type(
    page: TypesPage,
    State(audit_service): State<Arc<AuditService>>,
    axum::Form(form): axum::Form<MembershipTypeForm>,
) -> Response {
    let (mut errors, fee_cents) = form.validate();
    if let (true, Some(fee_cents)) = (errors.is_empty(), fee_cents) {
        let request = CreateMembershipTypeRequest {
            name: form.name.clone(),
            slug: non_blank(form.slug.clone()),
            description: non_blank(form.description.clone()),
            color: non_blank(form.color.clone()),
            icon: non_blank(form.icon.clone()),
            fee_cents,
            billing_period: form.billing_period.clone(),
        };
        match page.membership_type_service.create(request).await {
            Ok(created) => {
                audit_service
                    .log(
                        Some(page.actor()),
                        "create_membership_type",
                        "membership_type",
                        &created.id.to_string(),
                        None,
                        Some(&created.name),
                        None,
                    )
                    .await;
                return Redirect::to(TYPES_PAGE).into_response();
            }
            Err(e) => errors.push(form_page::user_message(&e)),
        }
    }

    let typed = form.into_info(String::new(), true);
    page.membership_form(Some(typed), false, errors.into_messages())
        .await
}

pub async fn admin_update_membership_type(
    page: TypesPage,
    State(audit_service): State<Arc<AuditService>>,
    Path(type_id): Path<String>,
    axum::Form(form): axum::Form<MembershipTypeForm>,
) -> Response {
    // The existing name is captured BEFORE mutating, for the audit row.
    let existing = match find_membership_type(&page.membership_type_service, &type_id).await {
        Ok(Some(found)) => found,
        Ok(None) => return page.missing(MISSING_MEMBERSHIP_TYPE).await,
        Err(e) => return e.into_response(),
    };

    let is_active = form.is_active.is_some();
    let (mut errors, fee_cents) = form.validate();
    if let (true, Some(fee_cents)) = (errors.is_empty(), fee_cents) {
        let request = UpdateMembershipTypeRequest {
            name: Some(form.name.clone()),
            description: Some(form.description.clone()),
            color: non_blank(form.color.clone()),
            icon: Some(form.icon.clone()),
            sort_order: None,
            is_active: Some(is_active),
            fee_cents: Some(fee_cents),
            billing_period: Some(form.billing_period.clone()),
        };
        match page
            .membership_type_service
            .update(existing.id, request)
            .await
        {
            Ok(updated) => {
                audit_service
                    .log(
                        Some(page.actor()),
                        "update_membership_type",
                        "membership_type",
                        &existing.id.to_string(),
                        Some(&existing.name),
                        Some(&updated.name),
                        None,
                    )
                    .await;
                return Redirect::to(TYPES_PAGE).into_response();
            }
            Err(e) => errors.push(form_page::user_message(&e)),
        }
    }

    let typed = form.into_info(existing.id.to_string(), is_active);
    page.membership_form(Some(typed), true, errors.into_messages())
        .await
}

pub async fn admin_delete_membership_type(
    page: TypesPage,
    State(audit_service): State<Arc<AuditService>>,
    Path(type_id): Path<String>,
) -> Response {
    // The name is captured BEFORE deleting so we record what was removed.
    let existing = match find_membership_type(&page.membership_type_service, &type_id).await {
        Ok(Some(found)) => found,
        Ok(None) => return page.missing(MISSING_MEMBERSHIP_TYPE).await,
        Err(e) => return e.into_response(),
    };

    match page.membership_type_service.delete(existing.id).await {
        Ok(()) => {
            audit_service
                .log(
                    Some(page.actor()),
                    "delete_membership_type",
                    "membership_type",
                    &existing.id.to_string(),
                    Some(&existing.name),
                    None,
                    None,
                )
                .await;
            Redirect::to(TYPES_PAGE).into_response()
        }
        Err(e) => page.overview(Some(form_page::user_message(&e))).await,
    }
}

// =============================================================================
// Helper Functions
// =============================================================================

async fn basic_type_rows(service: &BasicTypeService) -> Vec<TypeInfo> {
    service
        .list(true)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(TypeInfo::from)
        .collect()
}

async fn membership_type_rows(service: &MembershipTypeService) -> Vec<MembershipTypeInfo> {
    service
        .list(true)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(MembershipTypeInfo::from)
        .collect()
}
