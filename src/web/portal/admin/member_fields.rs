//! Admin management of org-defined member fields
//! (`/portal/admin/settings/member-fields`) — see the
//! member-custom-fields capability spec. Value editing lives on the
//! member detail page (admins) and the profile page (members).

use std::sync::Arc;

use askama::Template;
use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response},
    Extension, Form,
};
use serde::Deserialize;

use crate::{
    api::middleware::auth::CurrentUser,
    domain::{CreateMemberFieldRequest, FieldWithValue, UpdateMemberFieldRequest},
    error::AppError,
    service::member_field_service::MemberFieldService,
    web::{
        portal::form_page::{self, Missing, Viewer},
        templates::BaseContext,
    },
};

const MISSING: Missing = Missing {
    what: "member field",
    back_href: "/portal/admin/settings/member-fields",
    back_label: "Back to member fields",
};

/// Row shape shared by the management page, the admin member card, and
/// the profile card.
#[derive(Clone)]
pub struct FieldRow {
    pub id: String,
    pub name: String,
    pub field_key: String,
    pub field_type: String,
    pub member_editable: bool,
    pub sort_order: i32,
    pub is_active: bool,
    /// Set for the value-editing cards; empty on the management page.
    pub value: String,
}

pub fn field_rows_with_values(fields: &[FieldWithValue]) -> Vec<FieldRow> {
    fields
        .iter()
        .map(|f| FieldRow {
            id: f.definition.id.to_string(),
            name: f.definition.name.clone(),
            field_key: f.definition.field_key.clone(),
            field_type: f.definition.field_type.as_str().to_string(),
            member_editable: f.definition.member_editable,
            sort_order: f.definition.sort_order,
            is_active: f.definition.is_active,
            value: f.value.clone().unwrap_or_default(),
        })
        .collect()
}

#[derive(Template)]
#[template(path = "admin/member_fields.html")]
pub struct AdminMemberFieldsTemplate {
    pub base: BaseContext,
    pub fields: Vec<FieldRow>,
    pub success_message: Option<String>,
    pub error_message: Option<String>,
    /// What the "Add a field" form shows: blank defaults, or the
    /// submission that was just refused.
    pub new_field: NewFieldInput,
}

pub struct NewFieldInput {
    pub name: String,
    pub field_key: String,
    pub field_type: String,
    pub sort_order: String,
    pub member_editable: bool,
}

impl Default for NewFieldInput {
    fn default() -> Self {
        Self {
            name: String::new(),
            field_key: String::new(),
            field_type: "text".to_string(),
            sort_order: "0".to_string(),
            member_editable: true,
        }
    }
}

/// How an action on this page turned out. A refusal is answered 422 and
/// carries what was typed back into the form it came from.
enum Outcome {
    Viewed,
    Saved(String),
    CreateRefused(String, NewFieldInput),
    /// The typed row, and its sort order when that could be read.
    UpdateRefused(String, FieldRow, Option<i32>),
    Refused(String),
}

async fn render_page(
    member_field_service: &MemberFieldService,
    viewer: &Viewer,
    outcome: Outcome,
) -> Response {
    let mut fields: Vec<FieldRow> = match member_field_service.list_definitions(true).await {
        Ok(defs) => defs
            .into_iter()
            .map(|d| FieldRow {
                id: d.id.to_string(),
                name: d.name,
                field_key: d.field_key,
                field_type: d.field_type.as_str().to_string(),
                member_editable: d.member_editable,
                sort_order: d.sort_order,
                is_active: d.is_active,
                value: String::new(),
            })
            .collect(),
        Err(e) => {
            tracing::error!("Failed to list member field definitions: {}", e);
            Vec::new()
        }
    };

    let (success_message, error_message, new_field) = match outcome {
        Outcome::Viewed => (None, None, NewFieldInput::default()),
        Outcome::Saved(message) => (Some(message), None, NewFieldInput::default()),
        Outcome::CreateRefused(message, typed) => (None, Some(message), typed),
        Outcome::UpdateRefused(message, typed, sort_order) => {
            if let Some(row) = fields.iter_mut().find(|row| row.id == typed.id) {
                *row = FieldRow {
                    field_key: std::mem::take(&mut row.field_key),
                    sort_order: sort_order.unwrap_or(row.sort_order),
                    ..typed
                };
            }
            (None, Some(message), NewFieldInput::default())
        }
        Outcome::Refused(message) => (None, Some(message), NewFieldInput::default()),
    };

    let failed = error_message.is_some();
    form_page::page(
        AdminMemberFieldsTemplate {
            base: viewer.base().await,
            fields,
            success_message,
            error_message,
            new_field,
        },
        failed,
    )
}

/// A sort-order input: blank means 0.
fn parse_sort_order(raw: &str) -> Result<i32, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(0);
    }
    raw.parse()
        .map_err(|_| "Sort order must be a whole number".to_string())
}

pub async fn admin_member_fields_page(
    State(member_field_service): State<Arc<MemberFieldService>>,
    viewer: Viewer,
) -> Response {
    render_page(&member_field_service, &viewer, Outcome::Viewed).await
}

// Every field defaults (and sort order arrives as text) so a missing or
// blank one is reported on the page instead of being rejected by the
// extractor as a bare 422.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct CreateFieldForm {
    pub name: String,
    pub field_key: String,
    pub field_type: String,
    pub member_editable: Option<String>,
    pub sort_order: String,
}

pub async fn admin_create_member_field(
    State(member_field_service): State<Arc<MemberFieldService>>,
    viewer: Viewer,
    Form(form): Form<CreateFieldForm>,
) -> Response {
    let member_editable = form.member_editable.is_some();
    let result = match parse_sort_order(&form.sort_order) {
        Ok(sort_order) => {
            let request = CreateMemberFieldRequest {
                name: form.name.clone(),
                field_key: Some(form.field_key.clone()).filter(|s| !s.trim().is_empty()),
                field_type: form.field_type.clone(),
                member_editable,
                sort_order,
            };
            member_field_service
                .create_definition(viewer.current_user.member.id, request)
                .await
                .map_err(|e| form_page::user_message(&e))
        }
        Err(message) => Err(message),
    };
    let outcome = match result {
        Ok(def) => Outcome::Saved(format!("Field '{}' created.", def.name)),
        Err(message) => Outcome::CreateRefused(
            format!("Create failed: {}", message),
            NewFieldInput {
                name: form.name,
                field_key: form.field_key,
                field_type: form.field_type,
                sort_order: form.sort_order,
                member_editable,
            },
        ),
    };
    render_page(&member_field_service, &viewer, outcome).await
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct UpdateFieldForm {
    pub name: String,
    pub field_type: String,
    pub sort_order: String,
    pub member_editable: Option<String>,
    pub is_active: Option<String>,
}

pub async fn admin_update_member_field(
    State(member_field_service): State<Arc<MemberFieldService>>,
    viewer: Viewer,
    Path(id): Path<String>,
    Form(form): Form<UpdateFieldForm>,
) -> Response {
    let Ok(field_id) = uuid::Uuid::parse_str(&id) else {
        return viewer.missing(MISSING).await;
    };
    let member_editable = form.member_editable.is_some();
    let is_active = form.is_active.is_some();
    let sort_order = parse_sort_order(&form.sort_order);

    let result = match &sort_order {
        Ok(sort_order) => {
            let request = UpdateMemberFieldRequest {
                name: Some(form.name.clone()),
                field_type: Some(form.field_type.clone()),
                member_editable: Some(member_editable),
                sort_order: Some(*sort_order),
                is_active: Some(is_active),
            };
            member_field_service
                .update_definition(viewer.current_user.member.id, field_id, request)
                .await
        }
        Err(message) => Err(AppError::BadRequest(message.clone())),
    };
    let outcome = match result {
        Ok(def) => Outcome::Saved(format!("Field '{}' updated.", def.name)),
        Err(AppError::NotFound(_)) => return viewer.missing(MISSING).await,
        Err(e) => Outcome::UpdateRefused(
            format!("Update failed: {}", form_page::user_message(&e)),
            FieldRow {
                id,
                name: form.name,
                field_key: String::new(),
                field_type: form.field_type,
                member_editable,
                sort_order: 0,
                is_active,
                value: String::new(),
            },
            sort_order.ok(),
        ),
    };
    render_page(&member_field_service, &viewer, outcome).await
}

pub async fn admin_delete_member_field(
    State(member_field_service): State<Arc<MemberFieldService>>,
    viewer: Viewer,
    Path(id): Path<String>,
) -> Response {
    let Ok(field_id) = uuid::Uuid::parse_str(&id) else {
        return viewer.missing(MISSING).await;
    };
    let outcome = match member_field_service
        .delete_definition(viewer.current_user.member.id, field_id)
        .await
    {
        Ok(()) => Outcome::Saved("Field deleted (stored values removed with it).".to_string()),
        Err(AppError::NotFound(_)) => return viewer.missing(MISSING).await,
        Err(e) => Outcome::Refused(format!("Delete failed: {}", form_page::user_message(&e))),
    };
    render_page(&member_field_service, &viewer, outcome).await
}

/// Extract (key, value) pairs from a dynamic custom-fields form: inputs
/// are named `field_<field_key>`; everything else (csrf_token) is
/// dropped.
pub fn field_pairs(form: &[(String, String)]) -> Vec<(String, String)> {
    form.iter()
        .filter_map(|(k, v)| {
            k.strip_prefix("field_")
                .map(|key| (key.to_string(), v.clone()))
        })
        .collect()
}

/// Admin save of a member's custom field values (member detail page).
pub async fn admin_save_member_custom_fields(
    State(member_field_service): State<Arc<MemberFieldService>>,
    Extension(current_user): Extension<CurrentUser>,
    Path(member_id): Path<String>,
    Form(form): Form<Vec<(String, String)>>,
) -> Response {
    use crate::service::member_field_service::FieldScope;
    use crate::web::portal::admin::partials;

    let id = match uuid::Uuid::parse_str(&member_id) {
        Ok(id) => id,
        Err(_) => return partials::admin_alert("error", "Invalid member ID", false).into_response(),
    };
    let pairs = field_pairs(&form);
    match member_field_service
        .save_values(current_user.member.id, id, &pairs, FieldScope::Admin)
        .await
    {
        Ok(()) => partials::admin_alert("success", "Custom fields saved.", false).into_response(),
        Err(e) => {
            partials::admin_alert("error", &format!("Save failed: {}", e), false).into_response()
        }
    }
}
