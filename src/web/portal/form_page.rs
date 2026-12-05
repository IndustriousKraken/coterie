//! What a full-page form or link answers when it cannot do what was
//! asked. These are ordinary browser navigations, so the answer is always
//! a whole page in the site layout — never the bare alert fragment the
//! HTMX controls swap into place.

use std::sync::Arc;

use askama::Template;
use axum::{
    async_trait,
    extract::{FromRequestParts, State},
    http::{request::Parts, StatusCode},
    response::{IntoResponse, Response},
    Extension,
};

use crate::{
    api::{
        middleware::auth::{CurrentUser, SessionInfo},
        state::AppState,
    },
    auth::CsrfService,
    error::AppError,
    web::templates::{BaseContext, HtmlTemplate},
};

/// The signed-in session a page is rendered for: the three extractors
/// every page handler needs to build its [`BaseContext`], as one.
pub struct Viewer {
    pub current_user: CurrentUser,
    csrf_service: Arc<CsrfService>,
    session_info: SessionInfo,
}

impl Viewer {
    pub async fn base(&self) -> BaseContext {
        BaseContext::for_member(&self.csrf_service, &self.current_user, &self.session_info).await
    }

    pub async fn missing(&self, missing: Missing) -> Response {
        missing.page(self.base().await)
    }
}

#[async_trait]
impl FromRequestParts<AppState> for Viewer {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Response> {
        let State(csrf_service) = State::<Arc<CsrfService>>::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let Extension(current_user) =
            Extension::<CurrentUser>::from_request_parts(parts, state)
                .await
                .map_err(IntoResponse::into_response)?;
        let Extension(session_info) =
            Extension::<SessionInfo>::from_request_parts(parts, state)
                .await
                .map_err(IntoResponse::into_response)?;
        Ok(Self {
            current_user,
            csrf_service,
            session_info,
        })
    }
}

/// A page that is either shown normally or, when `failed`, answered as
/// 422 because the submission it reports on was not saved.
pub fn page<T: Template>(page: T, failed: bool) -> Response {
    let status = if failed {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    (status, HtmlTemplate(page)).into_response()
}

#[derive(Template)]
#[template(path = "portal/not_found.html")]
struct NotFoundTemplate<'a> {
    base: BaseContext,
    what: &'a str,
    back_href: &'a str,
    back_label: &'a str,
}

/// Where a not-found page sends the reader back to, and what it calls
/// the missing record in "This {what} does not exist, or has been
/// removed."
#[derive(Clone, Copy)]
pub struct Missing {
    pub what: &'static str,
    pub back_href: &'static str,
    pub back_label: &'static str,
}

impl Missing {
    pub fn page(self, base: BaseContext) -> Response {
        (
            StatusCode::NOT_FOUND,
            HtmlTemplate(NotFoundTemplate {
                base,
                what: self.what,
                back_href: self.back_href,
                back_label: self.back_label,
            }),
        )
            .into_response()
    }
}

/// The message a form's error banner shows for a service failure. Only
/// errors written for the person at the keyboard are passed through;
/// anything else (database, upstream, internal) is logged and replaced,
/// so driver text never reaches the page.
pub fn user_message(error: &AppError) -> String {
    match error {
        duplicate if is_duplicate(duplicate) => {
            "That name or key is already in use. Choose another.".to_string()
        }
        AppError::Validation(message)
        | AppError::BadRequest(message)
        | AppError::Conflict(message)
        | AppError::NotFound(message) => message.clone(),
        other => {
            tracing::error!("Form submission failed: {}", other);
            "Something went wrong on our side and nothing was saved. Try again.".to_string()
        }
    }
}

/// Whether a save failed on a uniqueness constraint, for forms that can
/// name the clashing field better than [`user_message`] does.
pub fn is_duplicate(error: &AppError) -> bool {
    matches!(error, AppError::Database(sqlx::Error::Database(db)) if db.is_unique_violation())
}
