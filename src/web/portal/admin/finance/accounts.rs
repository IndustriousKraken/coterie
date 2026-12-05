//! Expense-account CRUD handlers — same shape as `categories.rs`.
//!
//! Every action is a full-page POST: a refused save re-renders the form,
//! a refused row action re-renders the list, each with the reason.

use std::sync::Arc;

use askama::Template;
use axum::{
    extract::{Path, State},
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    domain::{CreateExpenseAccountRequest, UpdateExpenseAccountRequest},
    error::AppError,
    service::expense_account_service::ExpenseAccountService,
    web::{
        portal::form_page::{self, Missing, Viewer},
        templates::{BaseContext, HtmlTemplate},
    },
};

const LIST_PAGE: &str = "/portal/admin/finance/accounts";

const MISSING: Missing = Missing {
    what: "expense account",
    back_href: LIST_PAGE,
    back_label: "Back to expense accounts",
};

#[derive(Debug, Clone)]
pub struct AccountRow {
    pub id: String,
    pub name: String,
    pub is_active: bool,
}

#[derive(Template)]
#[template(path = "admin/finance/accounts_list.html")]
pub struct AccountsListTemplate {
    pub base: BaseContext,
    pub rows: Vec<AccountRow>,
    pub error_message: Option<String>,
}

#[derive(Template)]
#[template(path = "admin/finance/accounts_form.html")]
pub struct AccountFormTemplate {
    pub base: BaseContext,
    pub is_edit: bool,
    pub id: String,
    pub name: String,
    pub is_active: bool,
    pub errors: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AccountForm {
    pub name: String,
    pub is_active: Option<String>,
}

async fn list(
    service: &ExpenseAccountService,
    viewer: &Viewer,
    error_message: Option<String>,
) -> Response {
    let rows = service
        .list(true)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|a| AccountRow {
            id: a.id.to_string(),
            name: a.name,
            is_active: a.is_active,
        })
        .collect();
    let failed = error_message.is_some();
    form_page::page(
        AccountsListTemplate {
            base: viewer.base().await,
            rows,
            error_message,
        },
        failed,
    )
}

/// What a row action answers: back to the list, the list with the reason
/// it was refused, or not-found for a row that is gone.
async fn row_action_response(
    result: Result<(), AppError>,
    service: &ExpenseAccountService,
    viewer: &Viewer,
) -> Response {
    match result {
        Ok(()) => Redirect::to(LIST_PAGE).into_response(),
        Err(AppError::NotFound(_)) => viewer.missing(MISSING).await,
        Err(e) => list(service, viewer, Some(form_page::user_message(&e))).await,
    }
}

pub async fn list_page(
    State(service): State<Arc<ExpenseAccountService>>,
    viewer: Viewer,
) -> Response {
    list(&service, &viewer, None).await
}

pub async fn new_page(viewer: Viewer) -> Response {
    HtmlTemplate(AccountFormTemplate {
        base: viewer.base().await,
        is_edit: false,
        id: String::new(),
        name: String::new(),
        is_active: true,
        errors: Vec::new(),
    })
    .into_response()
}

pub async fn edit_page(
    State(service): State<Arc<ExpenseAccountService>>,
    viewer: Viewer,
    Path(id_str): Path<String>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id_str) else {
        return viewer.missing(MISSING).await;
    };
    match service.get(id).await {
        Ok(Some(account)) => HtmlTemplate(AccountFormTemplate {
            base: viewer.base().await,
            is_edit: true,
            id: account.id.to_string(),
            name: account.name,
            is_active: account.is_active,
            errors: Vec::new(),
        })
        .into_response(),
        Ok(None) => viewer.missing(MISSING).await,
        Err(e) => e.into_response(),
    }
}

pub async fn create(
    State(service): State<Arc<ExpenseAccountService>>,
    viewer: Viewer,
    axum::Form(form): axum::Form<AccountForm>,
) -> Response {
    let request = CreateExpenseAccountRequest {
        name: form.name.clone(),
    };
    match service.create(viewer.current_user.member.id, request).await {
        Ok(_) => Redirect::to(LIST_PAGE).into_response(),
        Err(e) => form_page::page(
            AccountFormTemplate {
                base: viewer.base().await,
                is_edit: false,
                id: String::new(),
                name: form.name,
                is_active: true,
                errors: vec![form_page::user_message(&e)],
            },
            true,
        ),
    }
}

pub async fn update(
    State(service): State<Arc<ExpenseAccountService>>,
    viewer: Viewer,
    Path(id_str): Path<String>,
    axum::Form(form): axum::Form<AccountForm>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id_str) else {
        return viewer.missing(MISSING).await;
    };
    let is_active = form.is_active.is_some();
    let request = UpdateExpenseAccountRequest {
        name: Some(form.name.clone()),
        sort_order: None,
        is_active: Some(is_active),
    };
    match service
        .update(viewer.current_user.member.id, id, request)
        .await
    {
        Ok(_) => Redirect::to(LIST_PAGE).into_response(),
        Err(AppError::NotFound(_)) => viewer.missing(MISSING).await,
        Err(e) => form_page::page(
            AccountFormTemplate {
                base: viewer.base().await,
                is_edit: true,
                id: id_str,
                name: form.name,
                is_active,
                errors: vec![form_page::user_message(&e)],
            },
            true,
        ),
    }
}

pub async fn delete(
    State(service): State<Arc<ExpenseAccountService>>,
    viewer: Viewer,
    Path(id_str): Path<String>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id_str) else {
        return viewer.missing(MISSING).await;
    };
    let result = service.delete(viewer.current_user.member.id, id).await;
    row_action_response(result, &service, &viewer).await
}

pub async fn activate(
    State(service): State<Arc<ExpenseAccountService>>,
    viewer: Viewer,
    Path(id_str): Path<String>,
) -> Response {
    set_active(&service, &viewer, &id_str, true).await
}

pub async fn deactivate(
    State(service): State<Arc<ExpenseAccountService>>,
    viewer: Viewer,
    Path(id_str): Path<String>,
) -> Response {
    set_active(&service, &viewer, &id_str, false).await
}

async fn set_active(
    service: &ExpenseAccountService,
    viewer: &Viewer,
    id_str: &str,
    is_active: bool,
) -> Response {
    let Ok(id) = Uuid::parse_str(id_str) else {
        return viewer.missing(MISSING).await;
    };
    let request = UpdateExpenseAccountRequest {
        name: None,
        sort_order: None,
        is_active: Some(is_active),
    };
    let result = service
        .update(viewer.current_user.member.id, id, request)
        .await
        .map(|_| ());
    row_action_response(result, service, viewer).await
}
