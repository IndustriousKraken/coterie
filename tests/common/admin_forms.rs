//! Harness for the admin event / announcement form tests.
//!
//! Requests go through the full merged app — the same layers `main.rs`
//! stacks, the top-level CSRF layer included — and are shaped the way a
//! browser shapes them: a plain form post carries its token as the first
//! multipart field, an HTMX post carries it in `X-CSRF-Token`.
//!
//! Pulled in with `#[path = "common/admin_forms.rs"] mod admin_forms;`
//! beside `mod common;`.

#![allow(dead_code)]

use std::{path::PathBuf, sync::Arc};

use axum::{
    body::Body,
    http::{header, Request},
    response::Response,
    Router,
};
use coterie::{
    api::state::AppState,
    domain::{CreateMemberRequest, FormDraft, FormDraftKind, MemberStatus, UpdateMemberRequest},
};
use tower::ServiceExt;
use uuid::Uuid;

use crate::common::{build_app_state, fresh_pool};

pub const BOUNDARY: &str = "----coterie-admin-form-test";
pub const EVENT_NEW: &str = "/portal/admin/events/new";
pub const ANNOUNCEMENT_NEW: &str = "/portal/admin/announcements/new";
pub const PNG_MAGIC: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

/// A logged-in browser: its session cookie and a CSRF token bound to it.
#[derive(Clone)]
pub struct Login {
    pub member_id: Uuid,
    session: String,
    csrf: String,
}

pub struct Harness {
    pub state: AppState,
    pub admin: Login,
    app: Router,
    uploads: PathBuf,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.uploads);
    }
}

/// The merged app as `main.rs` builds it.
fn full_app(state: AppState) -> Router {
    coterie::api::create_app(state.clone())
        .merge(coterie::web::create_web_routes(state.clone()))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            coterie::api::middleware::setup::require_setup,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state,
            coterie::api::middleware::security::csrf_protect_unless_exempt,
        ))
}

pub async fn harness() -> Harness {
    let mut state = build_app_state(fresh_pool().await).await;
    // Tests run in parallel and assert on which uploads exist, so each
    // harness stores them in a directory of its own.
    let uploads = std::env::temp_dir().join(format!("coterie-test-uploads-{}", Uuid::new_v4()));
    let mut settings = (*state.settings).clone();
    settings.server.uploads_dir = Some(uploads.to_string_lossy().into_owned());
    state.settings = Arc::new(settings);

    let admin = login(&state, "Test Admin", true).await;
    Harness {
        app: full_app(state.clone()),
        state,
        admin,
        uploads,
    }
}

async fn login(state: &AppState, full_name: &str, is_admin: bool) -> Login {
    let suffix = Uuid::new_v4();
    let repo = &state.service_context.member_repo;
    let member = repo
        .create(CreateMemberRequest {
            email: format!("user-{}@example.com", suffix),
            username: format!("user_{}", suffix.simple()),
            full_name: full_name.into(),
            password: "p4ssword_long_enough".into(),
            membership_type_id: None,
            ..Default::default()
        })
        .await
        .expect("create member");
    repo.update(
        member.id,
        UpdateMemberRequest {
            status: Some(MemberStatus::Active),
            ..Default::default()
        },
    )
    .await
    .expect("activate member");
    if is_admin {
        repo.set_admin(member.id, true).await.expect("set admin");
    }
    let (session, token) = state
        .service_context
        .auth_service
        .create_session(member.id, 24)
        .await
        .expect("create session");
    let csrf = state
        .service_context
        .csrf_service
        .generate_token(&session.id)
        .await
        .expect("csrf token");
    Login {
        member_id: member.id,
        session: token,
        csrf,
    }
}

impl Harness {
    /// A second logged-in browser: another admin, or an ordinary member.
    pub async fn login(&self, full_name: &str, is_admin: bool) -> Login {
        login(&self.state, full_name, is_admin).await
    }

    async fn send(&self, request: Request<Body>) -> Response {
        self.app.clone().oneshot(request).await.unwrap()
    }

    pub async fn get(&self, uri: &str) -> Response {
        self.get_as(&self.admin, uri).await
    }

    pub async fn get_as(&self, who: &Login, uri: &str) -> Response {
        self.send(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header(header::COOKIE, format!("session={}", who.session))
                .header(header::ACCEPT, "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// An HTMX GET, which the list pages answer with their table alone.
    pub async fn hx_get(&self, uri: &str) -> Response {
        self.send(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header(header::COOKIE, format!("session={}", self.admin.session))
                .header("HX-Request", "true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// An ordinary (non-HTMX) form post of `body`, which must already
    /// carry the CSRF field — see [`Self::form`].
    pub async fn post_body(&self, uri: &str, body: Vec<u8>) -> Response {
        self.post_body_as(&self.admin, uri, body).await
    }

    pub async fn post_body_as(&self, who: &Login, uri: &str, body: Vec<u8>) -> Response {
        self.send(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::COOKIE, format!("session={}", who.session))
                .header(header::ACCEPT, "text/html,application/xhtml+xml")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={BOUNDARY}"),
                )
                .body(Body::from(body))
                .unwrap(),
        )
        .await
    }

    /// An ordinary form post of `fields`, as the admin.
    pub async fn post(&self, uri: &str, fields: &[(&str, &str)]) -> Response {
        self.post_body(uri, self.form(fields, true)).await
    }

    pub async fn post_as(&self, who: &Login, uri: &str, fields: &[(&str, &str)]) -> Response {
        let body = multipart(&with_csrf(who, fields), true);
        self.post_body_as(who, uri, body).await
    }

    /// The admin's multipart body for `fields`, CSRF token first, as the
    /// templates emit it. Unterminated when a file part is to follow.
    pub fn form(&self, fields: &[(&str, &str)], terminated: bool) -> Vec<u8> {
        multipart(&with_csrf(&self.admin, fields), terminated)
    }

    /// An HTMX form post: the token rides in the header and the request
    /// announces itself with `HX-Request`.
    pub async fn hx_post(&self, uri: &str, fields: &[(&str, &str)]) -> Response {
        self.hx_post_as(&self.admin, uri, fields).await
    }

    pub async fn hx_post_as(&self, who: &Login, uri: &str, fields: &[(&str, &str)]) -> Response {
        self.send(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::COOKIE, format!("session={}", who.session))
                .header("HX-Request", "true")
                .header("X-CSRF-Token", &who.csrf)
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={BOUNDARY}"),
                )
                .body(Body::from(multipart(fields, true)))
                .unwrap(),
        )
        .await
    }

    /// An ordinary urlencoded form post as the admin, the CSRF token in
    /// the body — what the settings pages' plain forms send.
    pub async fn post_urlencoded(&self, uri: &str, fields: &[(&str, &str)]) -> Response {
        let body = serde_urlencoded::to_string(with_csrf(&self.admin, fields)).unwrap();
        self.send(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::COOKIE, format!("session={}", self.admin.session))
                .header(header::ACCEPT, "text/html,application/xhtml+xml")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
    }

    /// An HTMX post of a urlencoded form — what the publish / delete
    /// controls send.
    pub async fn hx_post_urlencoded(&self, uri: &str, body: &str) -> Response {
        self.send(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::COOKIE, format!("session={}", self.admin.session))
                .header("HX-Request", "true")
                .header("X-CSRF-Token", &self.admin.csrf)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    pub async fn event_count(&self) -> usize {
        self.state
            .service_context
            .event_repo
            .list(100, 0)
            .await
            .expect("list events")
            .len()
    }

    pub async fn announcement_count(&self) -> usize {
        self.state
            .service_context
            .announcement_repo
            .list(100, 0)
            .await
            .expect("list announcements")
            .len()
    }

    pub async fn drafts(&self, kind: FormDraftKind) -> Vec<FormDraft> {
        self.state
            .service_context
            .form_draft_service
            .list(kind)
            .await
            .expect("list drafts")
    }

    /// The id, as a form posts it, of the seeded event type `slug`.
    pub async fn event_type(&self, slug: &str) -> String {
        self.state
            .service_context
            .event_type_service
            .get_by_slug(slug)
            .await
            .expect("look up event type")
            .unwrap_or_else(|| panic!("event type {slug} is seeded"))
            .id
            .to_string()
    }

    pub async fn announcement_type(&self, slug: &str) -> String {
        self.state
            .service_context
            .announcement_type_service
            .get_by_slug(slug)
            .await
            .expect("look up announcement type")
            .unwrap_or_else(|| panic!("announcement type {slug} is seeded"))
            .id
            .to_string()
    }

    /// Whether a file with exactly these bytes is in this harness's
    /// uploads directory.
    pub fn upload_exists(&self, content: &[u8]) -> bool {
        std::fs::read_dir(&self.uploads)
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| std::fs::read(entry.path()).is_ok_and(|bytes| bytes == content))
    }

    /// How many files this harness's uploads directory holds.
    pub fn upload_count(&self) -> usize {
        std::fs::read_dir(&self.uploads)
            .into_iter()
            .flatten()
            .count()
    }
}

fn with_csrf<'a>(who: &'a Login, fields: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut all = vec![("csrf_token", who.csrf.as_str())];
    all.extend_from_slice(fields);
    all
}

pub fn multipart(fields: &[(&str, &str)], terminated: bool) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    if terminated {
        body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    }
    body
}

/// The closing `image` part of a multipart body.
pub fn file_part(filename: &str, data: &[u8]) -> Vec<u8> {
    let mut part = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"image\"; \
         filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    part.extend_from_slice(data);
    part.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    part
}

/// A PNG-looking file of `len` bytes.
pub fn png_of(len: usize) -> Vec<u8> {
    let mut png = PNG_MAGIC.to_vec();
    png.resize(len, 0);
    png
}

/// A small PNG-looking file no other test produces.
pub fn unique_png() -> Vec<u8> {
    [PNG_MAGIC.as_slice(), Uuid::new_v4().as_bytes()].concat()
}

pub async fn body_string(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).to_string()
}

pub fn location(resp: &Response) -> String {
    header_value(resp, header::LOCATION.as_str())
}

pub fn header_value(resp: &Response, name: &str) -> String {
    resp.headers()
        .get(name)
        .unwrap_or_else(|| panic!("response has a {name} header"))
        .to_str()
        .unwrap()
        .to_string()
}

/// Whether the checkbox `name` is rendered ticked.
pub fn is_ticked(html: &str, name: &str) -> bool {
    let tag = html
        .split(&format!(r#"name="{name}""#))
        .nth(1)
        .unwrap_or_else(|| panic!("checkbox {name} present"));
    tag[..tag.find('>').unwrap()].contains("checked")
}

/// The value the `<select name="{name}">` is rendered on.
pub fn selected_option(html: &str, name: &str) -> String {
    let select = html
        .split(&format!(r#"<select name="{name}""#))
        .nth(1)
        .unwrap_or_else(|| panic!("select {name} present"));
    let select = &select[..select.find("</select>").unwrap()];
    select
        .split("<option value=\"")
        .skip(1)
        .find(|option| option[..option.find('>').unwrap()].contains("selected"))
        .map(|option| option[..option.find('"').unwrap()].to_string())
        .unwrap_or_default()
}

/// A complete, valid "new event" submission, with `overrides` applied:
/// an override replaces a default, anything else is appended, so a
/// checkbox group can be given several times. `event_type` is the id the
/// form's type `<select>` posts.
pub fn event_fields<'a>(
    event_type: &'a str,
    overrides: &[(&'a str, &'a str)],
) -> Vec<(&'a str, &'a str)> {
    let mut fields = vec![
        ("title", "Lockpicking <101> & Friends"),
        ("description", "Bring your own \"picks\"."),
        ("event_type", event_type),
        ("visibility", "MembersOnly"),
        ("start_time", "2099-06-01T18:30"),
        ("end_time", "2099-06-01T20:00"),
        ("location", "Room 101"),
        ("max_attendees", "12"),
        ("member_price", ""),
        ("guest_price", ""),
        ("repeat_kind", "none"),
        ("repeat_interval", "1"),
    ];
    let defaults = fields.len();
    for (name, value) in overrides {
        match fields[..defaults]
            .iter_mut()
            .find(|(field, _)| field == name)
        {
            Some(field) => field.1 = value,
            None => fields.push((name, value)),
        }
    }
    fields
}
