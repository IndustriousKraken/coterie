use std::sync::Arc;

use askama::Template;
use axum::{
    extract::State,
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;

use crate::{
    domain::{CreateMemberRequest, MemberStatus, UpdateMemberRequest},
    service::{member_service::MemberService, membership_type_service::MembershipTypeService},
    web::{
        portal::form_page::{self, Viewer},
        templates::{BaseContext, HtmlTemplate},
    },
};

use super::MembershipTypeOption;

#[derive(Template)]
#[template(path = "admin/member_new.html")]
pub struct AdminNewMemberTemplate {
    pub base: BaseContext,
    pub type_options: Vec<MembershipTypeOption>,
    pub form: AdminCreateMemberForm,
    pub errors: Vec<String>,
}

async fn type_options(service: &MembershipTypeService) -> Vec<MembershipTypeOption> {
    service
        .list(false)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|t| MembershipTypeOption {
            id: t.id.to_string(),
            slug: t.slug,
            name: t.name,
        })
        .collect()
}

pub async fn admin_new_member_page(
    State(membership_type_service): State<Arc<MembershipTypeService>>,
    viewer: Viewer,
) -> Response {
    HtmlTemplate(AdminNewMemberTemplate {
        base: viewer.base().await,
        type_options: type_options(&membership_type_service).await,
        form: AdminCreateMemberForm::default(),
        errors: Vec::new(),
    })
    .into_response()
}

// Every field defaults so a missing one is reported on the page rather
// than rejected by the extractor as a bare 422.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AdminCreateMemberForm {
    pub email: String,
    pub username: String,
    pub full_name: String,
    pub password: String,
    pub membership_type_id: String,
    pub status: String,
    pub notes: String,
}

pub async fn admin_create_member(
    State(member_service): State<Arc<MemberService>>,
    State(membership_type_service): State<Arc<MembershipTypeService>>,
    viewer: Viewer,
    axum::Form(mut form): axum::Form<AdminCreateMemberForm>,
) -> Response {
    let actor = viewer.current_user.member.id;
    // Taken out of the form so a re-rendered page can never carry the
    // password back; the admin types it again.
    let password = std::mem::take(&mut form.password);

    let created = async {
        let membership_type_id = uuid::Uuid::parse_str(&form.membership_type_id)
            .map_err(|_| "Choose a membership type".to_string())?;
        // The form's `minlength` is only a hint to the browser; the
        // password policy is enforced here like everywhere else one is set.
        crate::auth::validate_password_logged(&password, None, None)
            .map_err(|rule| rule.message())?;
        member_service
            .create(
                actor,
                CreateMemberRequest {
                    email: form.email.clone(),
                    username: form.username.clone(),
                    full_name: form.full_name.clone(),
                    password,
                    membership_type_id: Some(membership_type_id),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| {
                if form_page::is_duplicate(&e) {
                    "Email or username already exists".to_string()
                } else {
                    form_page::user_message(&e)
                }
            })
    }
    .await;

    let member = match created {
        Ok(member) => member,
        Err(message) => {
            return form_page::page(
                AdminNewMemberTemplate {
                    base: viewer.base().await,
                    type_options: type_options(&membership_type_service).await,
                    form,
                    errors: vec![message],
                },
                true,
            );
        }
    };

    // Pending is the default already set by `create`, so an empty /
    // "Pending" form value is a no-op — only override when the admin
    // picked a different status. Unknown values (typo, forged form) skip
    // the override rather than silently landing on a default.
    let status = match form.status.as_str() {
        "" | "Pending" => None,
        s => MemberStatus::from_str(s),
    };
    let notes = Some(form.notes).filter(|n| !n.is_empty());

    if status.is_some() || notes.is_some() {
        let update = UpdateMemberRequest {
            status,
            notes,
            ..Default::default()
        };
        if let Err(e) = member_service.update(actor, member.id, update).await {
            // Member was created but the status/notes follow-up failed.
            // The admin will see the detail page with the original
            // (Pending, no notes) state — not catastrophic but worth
            // logging so they know why the form values didn't take.
            tracing::error!(
                "Created member {} but follow-up status/notes update failed: {}",
                member.id,
                e
            );
        }
    }

    Redirect::to(&format!("/portal/admin/members/{}", member.id)).into_response()
}
