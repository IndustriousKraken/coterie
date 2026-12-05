//! Expense-category CRUD handlers — list / new / edit / delete /
//! activate / deactivate. `categories.rs` has the same shape.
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
    domain::{CreateExpenseCategoryRequest, UpdateExpenseCategoryRequest},
    error::AppError,
    service::expense_category_service::ExpenseCategoryService,
    web::{
        portal::form_page::{self, Missing, Viewer},
        templates::{BaseContext, HtmlTemplate},
    },
};

const LIST_PAGE: &str = "/portal/admin/finance/categories";

const MISSING: Missing = Missing {
    what: "expense category",
    back_href: LIST_PAGE,
    back_label: "Back to expense categories",
};

#[derive(Debug, Clone)]
pub struct CategoryRow {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub is_active: bool,
}

#[derive(Template)]
#[template(path = "admin/finance/categories_list.html")]
pub struct CategoriesListTemplate {
    pub base: BaseContext,
    pub rows: Vec<CategoryRow>,
    pub error_message: Option<String>,
}

#[derive(Template)]
#[template(path = "admin/finance/categories_form.html")]
pub struct CategoryFormTemplate {
    pub base: BaseContext,
    pub is_edit: bool,
    pub id: String,
    pub name: String,
    pub slug: String,
    pub is_active: bool,
    pub errors: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct CategoryForm {
    pub name: String,
    pub slug: String,
    pub is_active: Option<String>,
}

async fn list(
    service: &ExpenseCategoryService,
    viewer: &Viewer,
    error_message: Option<String>,
) -> Response {
    let rows = service
        .list(true)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|a| CategoryRow {
            id: a.id.to_string(),
            name: a.name,
            slug: a.slug,
            is_active: a.is_active,
        })
        .collect();
    let failed = error_message.is_some();
    form_page::page(
        CategoriesListTemplate {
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
    service: &ExpenseCategoryService,
    viewer: &Viewer,
) -> Response {
    match result {
        Ok(()) => Redirect::to(LIST_PAGE).into_response(),
        Err(AppError::NotFound(_)) => viewer.missing(MISSING).await,
        Err(e) => list(service, viewer, Some(form_page::user_message(&e))).await,
    }
}

pub async fn list_page(
    State(service): State<Arc<ExpenseCategoryService>>,
    viewer: Viewer,
) -> Response {
    list(&service, &viewer, None).await
}

pub async fn new_page(viewer: Viewer) -> Response {
    HtmlTemplate(CategoryFormTemplate {
        base: viewer.base().await,
        is_edit: false,
        id: String::new(),
        name: String::new(),
        slug: String::new(),
        is_active: true,
        errors: Vec::new(),
    })
    .into_response()
}

pub async fn edit_page(
    State(service): State<Arc<ExpenseCategoryService>>,
    viewer: Viewer,
    Path(id_str): Path<String>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id_str) else {
        return viewer.missing(MISSING).await;
    };
    match service.get(id).await {
        Ok(Some(category)) => HtmlTemplate(CategoryFormTemplate {
            base: viewer.base().await,
            is_edit: true,
            id: category.id.to_string(),
            name: category.name,
            slug: category.slug,
            is_active: category.is_active,
            errors: Vec::new(),
        })
        .into_response(),
        Ok(None) => viewer.missing(MISSING).await,
        Err(e) => e.into_response(),
    }
}

pub async fn create(
    State(service): State<Arc<ExpenseCategoryService>>,
    viewer: Viewer,
    axum::Form(form): axum::Form<CategoryForm>,
) -> Response {
    let request = CreateExpenseCategoryRequest {
        name: form.name.clone(),
        slug: Some(form.slug.clone()).filter(|s| !s.is_empty()),
    };
    match service.create(viewer.current_user.member.id, request).await {
        Ok(_) => Redirect::to(LIST_PAGE).into_response(),
        Err(e) => form_page::page(
            CategoryFormTemplate {
                base: viewer.base().await,
                is_edit: false,
                id: String::new(),
                name: form.name,
                slug: form.slug,
                is_active: true,
                errors: vec![form_page::user_message(&e)],
            },
            true,
        ),
    }
}

pub async fn update(
    State(service): State<Arc<ExpenseCategoryService>>,
    viewer: Viewer,
    Path(id_str): Path<String>,
    axum::Form(form): axum::Form<CategoryForm>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id_str) else {
        return viewer.missing(MISSING).await;
    };
    let is_active = form.is_active.is_some();
    let request = UpdateExpenseCategoryRequest {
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
            CategoryFormTemplate {
                base: viewer.base().await,
                is_edit: true,
                id: id_str,
                name: form.name,
                slug: form.slug,
                is_active,
                errors: vec![form_page::user_message(&e)],
            },
            true,
        ),
    }
}

pub async fn delete(
    State(service): State<Arc<ExpenseCategoryService>>,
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
    State(service): State<Arc<ExpenseCategoryService>>,
    viewer: Viewer,
    Path(id_str): Path<String>,
) -> Response {
    set_active(&service, &viewer, &id_str, true).await
}

pub async fn deactivate(
    State(service): State<Arc<ExpenseCategoryService>>,
    viewer: Viewer,
    Path(id_str): Path<String>,
) -> Response {
    set_active(&service, &viewer, &id_str, false).await
}

async fn set_active(
    service: &ExpenseCategoryService,
    viewer: &Viewer,
    id_str: &str,
    is_active: bool,
) -> Response {
    let Ok(id) = Uuid::parse_str(id_str) else {
        return viewer.missing(MISSING).await;
    };
    let request = UpdateExpenseCategoryRequest {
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
