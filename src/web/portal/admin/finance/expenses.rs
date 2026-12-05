//! Expense CRUD handlers (list + new + edit + delete).
//!
//! Every action is a full-page POST: a refused save re-renders the form
//! with what was typed, a refused delete re-renders the list, each with
//! the reason.

use std::sync::Arc;

use askama::Template;
use axum::{
    extract::{Path, Query},
    response::{IntoResponse, Redirect, Response},
};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    domain::{CreateExpenseRequest, UpdateExpenseRequest},
    error::AppError,
    repository::ExpenseFilter,
    service::{
        expense_account_service::ExpenseAccountService,
        expense_category_service::ExpenseCategoryService, expense_service::ExpenseService,
    },
    web::{
        portal::{
            admin::forms::FormErrors,
            form_page::{self, Missing, Viewer},
        },
        templates::BaseContext,
    },
};

const PAGE_SIZE: i64 = 50;
const LIST_PAGE: &str = "/portal/admin/finance/expenses";

const MISSING: Missing = Missing {
    what: "expense",
    back_href: LIST_PAGE,
    back_label: "Back to expenses",
};

#[derive(Debug, Clone)]
pub struct ExpenseRow {
    pub id: String,
    pub spent_at: String,
    pub amount: String,
    pub description: String,
    pub category_name: String,
    pub account_name: String,
}

#[derive(Debug, Clone)]
pub struct CategoryOption {
    pub id: String,
    pub name: String,
    pub is_active: bool,
}

#[derive(Debug, Clone)]
pub struct AccountOption {
    pub id: String,
    pub name: String,
    pub is_active: bool,
}

#[derive(Template)]
#[template(path = "admin/finance/expenses_list.html")]
pub struct ExpensesListTemplate {
    pub base: BaseContext,
    pub rows: Vec<ExpenseRow>,
    pub total: i64,
    pub page: i64,
    pub page_size: i64,
    pub total_pages: i64,
    pub start_date: String,
    pub end_date: String,
    pub selected_category: String,
    pub selected_account: String,
    pub categories: Vec<CategoryOption>,
    pub accounts: Vec<AccountOption>,
    pub error_message: Option<String>,
}

#[derive(Template)]
#[template(path = "admin/finance/expense_form.html")]
pub struct ExpenseFormTemplate {
    pub base: BaseContext,
    pub is_edit: bool,
    pub expense_id: String,
    pub spent_at: String,
    pub amount_dollars: String,
    pub description: String,
    pub category_id: String,
    pub account_id: String,
    pub notes: String,
    pub categories: Vec<CategoryOption>,
    pub accounts: Vec<AccountOption>,
    pub errors: Vec<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ExpenseListQuery {
    #[serde(default)]
    pub start_date: Option<String>,
    #[serde(default)]
    pub end_date: Option<String>,
    #[serde(default)]
    pub category_id: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub page: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ExpenseForm {
    pub spent_at: String,
    pub amount_dollars: String,
    pub description: String,
    pub category_id: String,
    pub account_id: String,
    pub notes: String,
}

/// The typed values of a submitted [`ExpenseForm`].
struct ExpenseInput {
    spent_at: DateTime<Utc>,
    amount_cents: i64,
    description: String,
    category_id: Uuid,
    account_id: Uuid,
    notes: Option<String>,
}

impl ExpenseForm {
    fn parse(&self) -> Result<ExpenseInput, FormErrors> {
        let mut errors = FormErrors::default();
        let spent_at = parse_form_date(&self.spent_at);
        if spent_at.is_none() {
            errors.push("Date must be a valid date (YYYY-MM-DD)");
        }
        let amount_cents = errors.labelled("Amount", parse_dollars_to_cents(&self.amount_dollars));
        errors.required("Description", &self.description);
        let category_id = Uuid::parse_str(&self.category_id).ok();
        if category_id.is_none() {
            errors.push("Choose a category");
        }
        let account_id = Uuid::parse_str(&self.account_id).ok();
        if account_id.is_none() {
            errors.push("Choose an account");
        }

        match (spent_at, amount_cents, category_id, account_id) {
            (Some(spent_at), Some(amount_cents), Some(category_id), Some(account_id))
                if errors.is_empty() =>
            {
                Ok(ExpenseInput {
                    spent_at,
                    amount_cents,
                    description: self.description.clone(),
                    category_id,
                    account_id,
                    notes: Some(self.notes.trim().to_string()).filter(|s| !s.is_empty()),
                })
            }
            _ => Err(errors),
        }
    }
}

/// The services and session every page of this module renders from.
pub struct ExpensePages {
    viewer: Viewer,
    expense_service: Arc<ExpenseService>,
    category_service: Arc<ExpenseCategoryService>,
    account_service: Arc<ExpenseAccountService>,
}

#[axum::async_trait]
impl axum::extract::FromRequestParts<crate::api::state::AppState> for ExpensePages {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &crate::api::state::AppState,
    ) -> Result<Self, Response> {
        use axum::extract::FromRef;
        Ok(Self {
            viewer: Viewer::from_request_parts(parts, state).await?,
            expense_service: FromRef::from_ref(state),
            category_service: FromRef::from_ref(state),
            account_service: FromRef::from_ref(state),
        })
    }
}

impl ExpensePages {
    fn actor(&self) -> Uuid {
        self.viewer.current_user.member.id
    }

    /// Dropdown options. The new-expense form offers only active rows;
    /// the edit form and the list filters offer all of them, so an
    /// expense stays pinned to the category/account it was filed under
    /// even after that lookup row was deactivated.
    async fn dropdowns(&self, include_inactive: bool) -> (Vec<CategoryOption>, Vec<AccountOption>) {
        let categories = self
            .category_service
            .list(include_inactive)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|c| CategoryOption {
                id: c.id.to_string(),
                name: c.name,
                is_active: c.is_active,
            })
            .collect();
        let accounts = self
            .account_service
            .list(include_inactive)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|a| AccountOption {
                id: a.id.to_string(),
                name: a.name,
                is_active: a.is_active,
            })
            .collect();
        (categories, accounts)
    }

    /// The form page showing `form`: for a new expense when `expense_id`
    /// is `None`, otherwise for editing that one. Non-empty `errors`
    /// make it the 422 answer to a submission that was not saved.
    async fn form(
        &self,
        expense_id: Option<String>,
        form: ExpenseForm,
        errors: Vec<String>,
    ) -> Response {
        let is_edit = expense_id.is_some();
        let (categories, accounts) = self.dropdowns(is_edit).await;
        let failed = !errors.is_empty();
        form_page::page(
            ExpenseFormTemplate {
                base: self.viewer.base().await,
                is_edit,
                expense_id: expense_id.unwrap_or_default(),
                spent_at: form.spent_at,
                amount_dollars: form.amount_dollars,
                description: form.description,
                category_id: form.category_id,
                account_id: form.account_id,
                notes: form.notes,
                categories,
                accounts,
                errors,
            },
            failed,
        )
    }

    async fn list(&self, query: ExpenseListQuery, error_message: Option<String>) -> Response {
        let start_date_parsed = query.start_date.as_deref().and_then(parse_form_date);
        let end_date_parsed = query.end_date.as_deref().and_then(parse_form_date);
        let date_range = match (start_date_parsed, end_date_parsed) {
            (Some(s), Some(e)) => Some(crate::repository::DateRange {
                start: s,
                end: e + chrono::Duration::days(1),
            }),
            _ => None,
        };

        let parse_id = |raw: &Option<String>| {
            raw.as_deref()
                .filter(|s| !s.is_empty())
                .and_then(|s| Uuid::parse_str(s).ok())
        };

        let page = query.page.unwrap_or(1).max(1);
        let filter = ExpenseFilter {
            date_range,
            category_id: parse_id(&query.category_id),
            account_id: parse_id(&query.account_id),
            limit: Some(PAGE_SIZE),
            offset: Some((page - 1) * PAGE_SIZE),
        };
        let count_filter = ExpenseFilter {
            limit: None,
            offset: None,
            ..filter.clone()
        };

        let expenses = self
            .expense_service
            .list_expenses(filter)
            .await
            .unwrap_or_default();
        let total = self
            .expense_service
            .count_expenses(count_filter)
            .await
            .unwrap_or(0);
        let (categories, accounts) = self.dropdowns(true).await;

        let name_of = |name: Option<&str>| name.unwrap_or("(unknown)").to_string();
        let rows = expenses
            .into_iter()
            .map(|e| {
                let category_id = e.category_id.to_string();
                let account_id = e.account_id.to_string();
                ExpenseRow {
                    id: e.id.to_string(),
                    spent_at: e.spent_at.format("%Y-%m-%d").to_string(),
                    amount: format!("{:.2}", e.amount_cents as f64 / 100.0),
                    description: e.description,
                    category_name: name_of(
                        categories
                            .iter()
                            .find(|c| c.id == category_id)
                            .map(|c| c.name.as_str()),
                    ),
                    account_name: name_of(
                        accounts
                            .iter()
                            .find(|a| a.id == account_id)
                            .map(|a| a.name.as_str()),
                    ),
                }
            })
            .collect();

        let total_pages = ((total + PAGE_SIZE - 1) / PAGE_SIZE).max(1);
        let failed = error_message.is_some();
        form_page::page(
            ExpensesListTemplate {
                base: self.viewer.base().await,
                rows,
                total,
                page,
                page_size: PAGE_SIZE,
                total_pages,
                start_date: query.start_date.unwrap_or_default(),
                end_date: query.end_date.unwrap_or_default(),
                selected_category: query.category_id.unwrap_or_default(),
                selected_account: query.account_id.unwrap_or_default(),
                categories,
                accounts,
                error_message,
            },
            failed,
        )
    }
}

pub async fn list_page(pages: ExpensePages, Query(query): Query<ExpenseListQuery>) -> Response {
    pages.list(query, None).await
}

pub async fn new_page(pages: ExpensePages) -> Response {
    let blank = ExpenseForm {
        spent_at: Utc::now().format("%Y-%m-%d").to_string(),
        ..Default::default()
    };
    pages.form(None, blank, Vec::new()).await
}

pub async fn edit_page(pages: ExpensePages, Path(expense_id): Path<String>) -> Response {
    let Ok(id) = Uuid::parse_str(&expense_id) else {
        return pages.viewer.missing(MISSING).await;
    };
    let expense = match pages.expense_service.get_expense(id).await {
        Ok(Some(e)) => e,
        Ok(None) => return pages.viewer.missing(MISSING).await,
        Err(e) => return e.into_response(),
    };

    let stored = ExpenseForm {
        spent_at: expense.spent_at.format("%Y-%m-%d").to_string(),
        amount_dollars: format!("{:.2}", expense.amount_cents as f64 / 100.0),
        description: expense.description,
        category_id: expense.category_id.to_string(),
        account_id: expense.account_id.to_string(),
        notes: expense.notes.unwrap_or_default(),
    };
    pages
        .form(Some(expense.id.to_string()), stored, Vec::new())
        .await
}

pub async fn create(pages: ExpensePages, axum::Form(form): axum::Form<ExpenseForm>) -> Response {
    let errors = match form.parse() {
        Ok(input) => {
            let request = CreateExpenseRequest {
                spent_at: input.spent_at,
                amount_cents: input.amount_cents,
                currency: None,
                description: input.description,
                category_id: input.category_id,
                account_id: input.account_id,
                notes: input.notes,
            };
            match pages
                .expense_service
                .create_expense(pages.actor(), request)
                .await
            {
                Ok(_) => return Redirect::to(LIST_PAGE).into_response(),
                Err(e) => vec![form_page::user_message(&e)],
            }
        }
        Err(errors) => errors.into_messages(),
    };
    pages.form(None, form, errors).await
}

pub async fn update(
    pages: ExpensePages,
    Path(expense_id): Path<String>,
    axum::Form(form): axum::Form<ExpenseForm>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&expense_id) else {
        return pages.viewer.missing(MISSING).await;
    };

    let errors = match form.parse() {
        Ok(input) => {
            let request = UpdateExpenseRequest {
                spent_at: Some(input.spent_at),
                amount_cents: Some(input.amount_cents),
                currency: None,
                description: Some(input.description),
                category_id: Some(input.category_id),
                account_id: Some(input.account_id),
                notes: input.notes,
            };
            match pages
                .expense_service
                .update_expense(pages.actor(), id, request)
                .await
            {
                Ok(_) => return Redirect::to(LIST_PAGE).into_response(),
                Err(AppError::NotFound(_)) => return pages.viewer.missing(MISSING).await,
                Err(e) => vec![form_page::user_message(&e)],
            }
        }
        Err(errors) => errors.into_messages(),
    };
    pages.form(Some(expense_id), form, errors).await
}

pub async fn delete(pages: ExpensePages, Path(expense_id): Path<String>) -> Response {
    let Ok(id) = Uuid::parse_str(&expense_id) else {
        return pages.viewer.missing(MISSING).await;
    };

    match pages.expense_service.delete_expense(pages.actor(), id).await {
        Ok(_) => Redirect::to(LIST_PAGE).into_response(),
        Err(AppError::NotFound(_)) => pages.viewer.missing(MISSING).await,
        Err(e) => {
            pages
                .list(
                    ExpenseListQuery::default(),
                    Some(form_page::user_message(&e)),
                )
                .await
        }
    }
}

fn parse_form_date(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let date = NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?;
    let datetime = date.and_hms_opt(0, 0, 0)?;
    Utc.from_local_datetime(&datetime).single()
}

fn parse_dollars_to_cents(s: &str) -> Result<i64, String> {
    let dollars: f64 = s
        .trim()
        .parse()
        .map_err(|_| "must be a number".to_string())?;
    if !dollars.is_finite() || dollars < 0.0 {
        return Err("must not be negative".to_string());
    }
    Ok((dollars * 100.0).round() as i64)
}
