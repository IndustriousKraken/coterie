//! Every form covered here is an ordinary full-page POST. When one is
//! not saved the browser has navigated to the response, so the answer
//! has to be the whole page again — site layout, a banner saying why,
//! everything that was typed still in the fields, HTTP 422 — and nothing
//! may have been written. A bare fragment or a JSON error body leaves
//! the person on an unstyled dead end with their input gone.
//!
//! A link to a record that does not exist gets the same treatment: the
//! not-found page, in the layout, with a way back.

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    response::Response,
    Router,
};
use chrono::Utc;
use coterie::{
    api::state::AppState,
    domain::{
        CreateMemberRequest, MemberStatus, Submission, SubmissionStatus, SubmissionVisibility,
        UpdateMemberRequest,
    },
};
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{fresh_pool, scratch_state, TempDir};

const BOUNDARY: &str = "----coterie-form-error-test";
const HOSTILE: &str = r#"<b>Bold</b> & "quoted""#;
const HOSTILE_ESCAPED: &str = "&lt;b&gt;Bold&lt;/b&gt; &amp; &quot;quoted&quot;";

struct Harness {
    state: AppState,
    app: Router,
    session: String,
    admin_id: Uuid,
    data: TempDir,
}

async fn harness() -> Harness {
    let (state, data) = scratch_state(fresh_pool().await).await;
    let suffix = Uuid::new_v4();
    let repo = &state.service_context.member_repo;
    let member = repo
        .create(CreateMemberRequest {
            email: format!("admin-{}@example.com", suffix),
            username: format!("admin_{}", suffix.simple()),
            full_name: "Test Admin".into(),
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
    repo.set_admin(member.id, true).await.expect("set admin");
    let (_, session) = state
        .service_context
        .auth_service
        .create_session(member.id, 24)
        .await
        .expect("create session");
    sqlx::query("UPDATE app_settings SET value = 'true' WHERE key = 'submissions.enabled'")
        .execute(&state.service_context.db_pool)
        .await
        .expect("enable submissions");

    Harness {
        app: coterie::web::create_web_routes(state.clone()),
        state,
        session,
        admin_id: member.id,
        data,
    }
}

/// One part of a multipart body: a text field, or a file with its bytes.
enum Part<'a> {
    Text(&'a str, &'a str),
    File(&'a str, &'a str, &'a [u8]),
}

fn multipart(parts: &[Part<'_>]) -> Vec<u8> {
    let mut body = Vec::new();
    for part in parts {
        match part {
            Part::Text(name, value) => body.extend_from_slice(
                format!(
                    "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
                )
                .as_bytes(),
            ),
            Part::File(name, filename, bytes) => {
                body.extend_from_slice(
                    format!(
                        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: application/pdf\r\n\r\n"
                    )
                    .as_bytes(),
                );
                body.extend_from_slice(bytes);
                body.extend_from_slice(b"\r\n");
            }
        }
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

/// A structurally valid-looking PDF of exactly `len` bytes.
fn pdf(len: usize) -> Vec<u8> {
    let mut bytes = b"%PDF-1.4\n".to_vec();
    bytes.resize(len, b'x');
    bytes
}

impl Harness {
    async fn send(&self, request: Request<Body>) -> Response {
        self.app.clone().oneshot(request).await.unwrap()
    }

    async fn get(&self, uri: &str) -> Response {
        self.send(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header(header::COOKIE, format!("session={}", self.session))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    async fn post(&self, uri: &str, fields: &[(&str, &str)]) -> Response {
        self.send(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::COOKIE, format!("session={}", self.session))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(serde_urlencoded::to_string(fields).unwrap()))
                .unwrap(),
        )
        .await
    }

    /// The body goes out in network-sized pieces with a pause before each,
    /// as an upload arrives off a socket. The multipart parser buffers
    /// everything that is ready before it parses, so a body handed over
    /// whole would hit a size limit before its first field was read —
    /// which is not what a browser's upload does.
    async fn post_multipart(&self, uri: &str, body: Vec<u8>) -> Response {
        let chunks: Vec<Result<Vec<u8>, std::io::Error>> = body
            .chunks(64 * 1024)
            .map(|chunk| Ok(chunk.to_vec()))
            .collect();
        let body = futures_util::stream::unfold(chunks.into_iter(), |mut rest| async move {
            tokio::task::yield_now().await;
            rest.next().map(|chunk| (chunk, rest))
        });
        self.send(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::COOKIE, format!("session={}", self.session))
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={BOUNDARY}"),
                )
                .body(Body::from_stream(body))
                .unwrap(),
        )
        .await
    }

    async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(&self.state.service_context.db_pool)
            .await
            .expect("count rows")
    }

    async fn scalar(&self, sql: &str) -> String {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(&self.state.service_context.db_pool)
            .await
            .expect("scalar query")
    }

    /// Files currently in the private uploads root.
    fn stored_attachments(&self) -> usize {
        std::fs::read_dir(self.data.path().join("private-uploads"))
            .map(|dir| dir.count())
            .unwrap_or(0)
    }

    async fn insert_submission(&self, status: SubmissionStatus) -> Uuid {
        let now = Utc::now();
        self.state
            .service_context
            .submission_repo
            .create(Submission {
                id: Uuid::new_v4(),
                submitter_member_id: self.admin_id,
                title: "Stored title".to_string(),
                abstract_text: "Stored abstract".to_string(),
                visibility_requested: SubmissionVisibility::Members,
                attachment_path: None,
                preferred_start: None,
                timezone: "UTC".to_string(),
                duration_minutes: None,
                status,
                reviewer_note: None,
                decided_by: None,
                event_id: None,
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("insert submission")
            .id
    }
}

async fn body_string(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).to_string()
}

/// The whole page in the site layout, answered 422, carrying `error`.
async fn assert_page_with_error(resp: Response, heading: &str, error: &str) -> String {
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let content_type = resp.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        content_type.starts_with("text/html"),
        "html, not {content_type}"
    );
    let html = body_string(resp).await;
    assert!(html.starts_with("<!DOCTYPE html>"), "full document");
    assert!(html.contains("/static/style.css"), "site layout present");
    assert!(html.contains(heading), "the page itself: {heading}");
    assert!(html.contains("bg-red-50"), "error banner present");
    assert!(html.contains(error), "missing error {error:?} in:\n{html}");
    html
}

/// [`assert_page_with_error`] for a form: its banner also says outright
/// that nothing was saved.
async fn assert_form_with_error(resp: Response, heading: &str, error: &str) -> String {
    let html = assert_page_with_error(resp, heading, error).await;
    assert!(
        html.contains("was not saved"),
        "banner states nothing was saved"
    );
    html
}

async fn assert_not_found_page(resp: Response, what: &str) {
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let html = body_string(resp).await;
    assert!(html.starts_with("<!DOCTYPE html>"), "full document");
    assert!(html.contains("/static/style.css"), "site layout present");
    assert!(
        html.contains(&format!("This {what} does not exist, or has been removed.")),
        "not-found wording for {what}:\n{html}"
    );
}

fn assert_redirect(resp: &Response, to_prefix: &str) -> String {
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = resp.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string();
    assert!(location.starts_with(to_prefix), "redirected to {location}");
    location
}

// --- Types ---------------------------------------------------------------

#[tokio::test]
async fn basic_type_create_failure_keeps_the_form() {
    let h = harness().await;
    for (kind, table, heading) in [
        ("event", "event_types", "Create Event Type"),
        (
            "announcement",
            "announcement_types",
            "Create Announcement Type",
        ),
    ] {
        let before = h.count(table).await;
        let resp = h
            .post(
                &format!("/portal/admin/types/{kind}/new"),
                &[
                    ("name", "  "),
                    ("slug", "typed-slug"),
                    ("description", HOSTILE),
                    ("color", "#123456"),
                    ("icon", "star"),
                ],
            )
            .await;
        let html = assert_form_with_error(resp, heading, "Name is required").await;
        assert!(
            html.contains(HOSTILE_ESCAPED),
            "description echoed, escaped"
        );
        assert!(!html.contains(HOSTILE), "description never echoed raw");
        assert!(html.contains(r##"value="#123456""##), "colour echoed");
        assert!(html.contains(r#"value="star""#), "icon echoed");
        assert_eq!(h.count(table).await, before, "nothing persisted");
    }
}

#[tokio::test]
async fn basic_type_service_refusal_keeps_the_form() {
    let h = harness().await;
    let before = h.count("event_types").await;
    let resp = h
        .post(
            "/portal/admin/types/event/new",
            &[("name", "Typed name"), ("color", "not-a-colour")],
        )
        .await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = body_string(resp).await;
    assert!(html.starts_with("<!DOCTYPE html>"), "full document");
    assert!(html.contains("was not saved"));
    assert!(html.contains(r#"value="Typed name""#), "name echoed");
    assert_eq!(h.count("event_types").await, before, "nothing persisted");
}

#[tokio::test]
async fn basic_type_update_failure_keeps_the_form() {
    let h = harness().await;
    let id = h.scalar("SELECT id FROM event_types LIMIT 1").await;
    let name_before = h
        .scalar(&format!("SELECT name FROM event_types WHERE id = '{id}'"))
        .await;
    let resp = h
        .post(
            &format!("/portal/admin/types/event/{id}"),
            &[("name", ""), ("description", HOSTILE), ("color", "#abcdef")],
        )
        .await;
    let html = assert_form_with_error(resp, "Edit Event Type", "Name is required").await;
    assert!(
        html.contains(HOSTILE_ESCAPED),
        "description echoed, escaped"
    );
    assert!(html.contains(r##"value="#abcdef""##), "colour echoed");
    assert_eq!(
        h.scalar(&format!("SELECT name FROM event_types WHERE id = '{id}'"))
            .await,
        name_before,
        "row untouched"
    );
}

#[tokio::test]
async fn membership_type_failures_keep_the_form() {
    let h = harness().await;
    let before = h.count("membership_types").await;
    let resp = h
        .post(
            "/portal/admin/types/membership/new",
            &[
                ("name", HOSTILE),
                ("fee_dollars", "lots"),
                ("billing_period", "yearly"),
            ],
        )
        .await;
    let html = assert_form_with_error(
        resp,
        "Membership Type",
        "Fee must be a dollar amount, like 25.00",
    )
    .await;
    assert!(html.contains(HOSTILE_ESCAPED), "name echoed, escaped");
    assert!(html.contains(r#"value="lots""#), "fee echoed as typed");

    let slug = h.scalar("SELECT slug FROM membership_types LIMIT 1").await;
    let resp = h
        .post(
            "/portal/admin/types/membership/new",
            &[
                ("name", "Duplicate"),
                ("slug", &slug),
                ("fee_dollars", "12.50"),
                ("billing_period", "yearly"),
            ],
        )
        .await;
    let html = assert_form_with_error(resp, "Membership Type", "already exists").await;
    assert!(html.contains(r#"value="12.50""#), "fee echoed");
    assert_eq!(
        h.count("membership_types").await,
        before,
        "nothing persisted"
    );

    let id = h.scalar("SELECT id FROM membership_types LIMIT 1").await;
    let resp = h
        .post(
            &format!("/portal/admin/types/membership/{id}"),
            &[
                ("name", ""),
                ("fee_dollars", "-5"),
                ("billing_period", "yearly"),
            ],
        )
        .await;
    assert_form_with_error(resp, "Membership Type", "Name is required").await;
}

#[tokio::test]
async fn refused_type_delete_shows_the_overview_with_the_reason() {
    let h = harness().await;
    let in_use = h
        .scalar(&format!(
            "SELECT membership_type_id FROM members WHERE id = '{}'",
            h.admin_id
        ))
        .await;
    let before = h.count("membership_types").await;
    let resp = h
        .post(
            &format!("/portal/admin/types/membership/{in_use}/delete"),
            &[],
        )
        .await;
    assert_page_with_error(resp, "Membership Types", "Cannot delete membership type").await;
    assert_eq!(h.count("membership_types").await, before, "nothing deleted");
}

// --- Finance -------------------------------------------------------------

#[tokio::test]
async fn expense_account_failures_keep_the_form() {
    let h = harness().await;
    let before = h.count("expense_accounts").await;
    let resp = h
        .post("/portal/admin/finance/accounts", &[("name", " ")])
        .await;
    assert_form_with_error(
        resp,
        "Create expense account",
        "Account name cannot be empty",
    )
    .await;
    assert_eq!(
        h.count("expense_accounts").await,
        before,
        "nothing persisted"
    );

    assert_redirect(
        &h.post(
            "/portal/admin/finance/accounts",
            &[("name", "Petty cash"), ("is_active", "on")],
        )
        .await,
        "/portal/admin/finance/accounts",
    );
    let resp = h
        .post(
            "/portal/admin/finance/accounts",
            &[("name", "Petty cash"), ("is_active", "on")],
        )
        .await;
    let html = assert_form_with_error(resp, "Create expense account", "already in use").await;
    assert!(html.contains(r#"value="Petty cash""#), "name echoed");
    assert_eq!(h.count("expense_accounts").await, before + 1);

    let id = h
        .scalar("SELECT id FROM expense_accounts WHERE name = 'Petty cash'")
        .await;
    let resp = h
        .post(
            &format!("/portal/admin/finance/accounts/{id}"),
            &[("name", "")],
        )
        .await;
    assert_form_with_error(resp, "Edit account", "Account name cannot be empty").await;
    assert_eq!(
        h.scalar(&format!(
            "SELECT name FROM expense_accounts WHERE id = '{id}'"
        ))
        .await,
        "Petty cash"
    );
}

#[tokio::test]
async fn expense_category_failures_keep_the_form() {
    let h = harness().await;
    let before = h.count("expense_categories").await;
    let resp = h
        .post(
            "/portal/admin/finance/categories",
            &[("name", ""), ("slug", "typed-slug")],
        )
        .await;
    let html =
        assert_form_with_error(resp, "expense category", "Category name cannot be empty").await;
    assert!(html.contains(r#"value="typed-slug""#), "slug echoed");
    assert_eq!(
        h.count("expense_categories").await,
        before,
        "nothing persisted"
    );
}

async fn seed_category_and_account(h: &Harness) -> (String, String) {
    assert_redirect(
        &h.post(
            "/portal/admin/finance/categories",
            &[("name", "Snacks"), ("is_active", "on")],
        )
        .await,
        "/portal/admin/finance/categories",
    );
    assert_redirect(
        &h.post(
            "/portal/admin/finance/accounts",
            &[("name", "Checking"), ("is_active", "on")],
        )
        .await,
        "/portal/admin/finance/accounts",
    );
    (
        h.scalar("SELECT id FROM expense_categories WHERE name = 'Snacks'")
            .await,
        h.scalar("SELECT id FROM expense_accounts WHERE name = 'Checking'")
            .await,
    )
}

#[tokio::test]
async fn expense_failures_keep_the_form_and_list_every_problem() {
    let h = harness().await;
    let (category, account) = seed_category_and_account(&h).await;

    let resp = h
        .post(
            "/portal/admin/finance/expenses",
            &[
                ("spent_at", "yesterday"),
                ("amount_dollars", "twelve"),
                ("description", ""),
                ("category_id", &category),
                ("account_id", ""),
                ("notes", HOSTILE),
            ],
        )
        .await;
    let html = assert_form_with_error(resp, "Record expense", "Amount: must be a number").await;
    for expected in [
        "Date must be a valid date (YYYY-MM-DD)",
        "Description is required",
        "Choose an account",
    ] {
        assert!(html.contains(expected), "missing {expected:?}");
    }
    assert!(
        !html.contains("Choose a category"),
        "the chosen category is fine"
    );
    assert!(html.contains(r#"value="twelve""#), "amount echoed as typed");
    assert!(html.contains(HOSTILE_ESCAPED), "notes echoed, escaped");
    assert!(
        html.contains(&format!(r#"value="{category}" selected"#)),
        "category still selected"
    );
    assert_eq!(h.count("expenses").await, 0, "nothing persisted");

    assert_redirect(
        &h.post(
            "/portal/admin/finance/expenses",
            &[
                ("spent_at", "2026-01-15"),
                ("amount_dollars", "12.34"),
                ("description", "Chips"),
                ("category_id", &category),
                ("account_id", &account),
            ],
        )
        .await,
        "/portal/admin/finance/expenses",
    );
    let id = h.scalar("SELECT id FROM expenses LIMIT 1").await;
    let resp = h
        .post(
            &format!("/portal/admin/finance/expenses/{id}"),
            &[
                ("spent_at", "2026-01-15"),
                ("amount_dollars", "-1"),
                ("description", "Typed description"),
                ("category_id", &category),
                ("account_id", &account),
            ],
        )
        .await;
    let html = assert_form_with_error(resp, "Edit expense", "Amount: must not be negative").await;
    assert!(
        html.contains(r#"value="Typed description""#),
        "description echoed"
    );
    assert_eq!(
        h.scalar(&format!(
            "SELECT description FROM expenses WHERE id = '{id}'"
        ))
        .await,
        "Chips",
        "row untouched"
    );
}

#[tokio::test]
async fn refused_finance_delete_shows_the_list_with_the_reason() {
    let h = harness().await;
    let (category, account) = seed_category_and_account(&h).await;
    assert_redirect(
        &h.post(
            "/portal/admin/finance/expenses",
            &[
                ("spent_at", "2026-01-15"),
                ("amount_dollars", "12.34"),
                ("description", "Chips"),
                ("category_id", &category),
                ("account_id", &account),
            ],
        )
        .await,
        "/portal/admin/finance/expenses",
    );

    let resp = h
        .post(
            &format!("/portal/admin/finance/accounts/{account}/delete"),
            &[],
        )
        .await;
    assert_page_with_error(resp, "Checking", "Cannot delete account").await;
    let resp = h
        .post(
            &format!("/portal/admin/finance/categories/{category}/delete"),
            &[],
        )
        .await;
    assert_page_with_error(resp, "Snacks", "Cannot delete category").await;
    assert_eq!(h.count("expense_accounts").await, 1);
    assert_eq!(h.count("expense_categories").await, 1);
}

// --- Member fields -------------------------------------------------------

#[tokio::test]
async fn member_field_failures_keep_what_was_typed() {
    let h = harness().await;

    // A blank or non-numeric sort order used to be rejected by the
    // extractor itself, as a bare text 422.
    let resp = h
        .post(
            "/portal/admin/settings/member-fields",
            &[
                ("name", HOSTILE),
                ("field_key", "typed-key"),
                ("field_type", "url"),
                ("sort_order", "first"),
            ],
        )
        .await;
    let html =
        assert_page_with_error(resp, "Member fields", "Sort order must be a whole number").await;
    assert!(html.contains(HOSTILE_ESCAPED), "name echoed, escaped");
    assert!(html.contains(r#"value="typed-key""#), "key echoed");
    assert!(
        html.contains(r#"value="first""#),
        "sort order echoed as typed"
    );
    assert!(
        html.contains(r#"value="url" selected"#),
        "type still selected"
    );
    assert_eq!(
        h.count("member_field_definitions").await,
        0,
        "nothing persisted"
    );

    let created = h
        .post(
            "/portal/admin/settings/member-fields",
            &[
                ("name", "Callsign"),
                ("field_key", "callsign"),
                ("field_type", "text"),
                ("sort_order", ""),
                ("member_editable", "on"),
            ],
        )
        .await;
    assert_eq!(created.status(), StatusCode::OK, "blank sort order means 0");
    assert_eq!(h.count("member_field_definitions").await, 1);

    let resp = h
        .post(
            "/portal/admin/settings/member-fields",
            &[
                ("name", "Second callsign"),
                ("field_key", "callsign"),
                ("field_type", "text"),
                ("sort_order", "3"),
            ],
        )
        .await;
    let html = assert_page_with_error(resp, "Member fields", "already exists").await;
    assert!(html.contains(r#"value="Second callsign""#), "name echoed");
    assert_eq!(h.count("member_field_definitions").await, 1);

    let id = h.scalar("SELECT id FROM member_field_definitions").await;
    let resp = h
        .post(
            &format!("/portal/admin/settings/member-fields/{id}/update"),
            &[
                ("name", ""),
                ("field_type", "text"),
                ("sort_order", "7"),
                ("is_active", "on"),
            ],
        )
        .await;
    let html = assert_page_with_error(resp, "Member fields", "Update failed").await;
    assert!(
        html.contains(r#"value="7""#),
        "typed sort order shown in the row"
    );
    assert_eq!(
        h.scalar("SELECT name FROM member_field_definitions").await,
        "Callsign",
        "row untouched"
    );
}

// --- New member ----------------------------------------------------------

#[tokio::test]
async fn member_create_failure_keeps_the_form_but_never_the_password() {
    let h = harness().await;
    let type_id = h.scalar("SELECT id FROM membership_types LIMIT 1").await;
    let existing = h
        .scalar(&format!(
            "SELECT email FROM members WHERE id = '{}'",
            h.admin_id
        ))
        .await;
    let before = h.count("members").await;
    const PASSWORD: &str = "Sup3r-secret-Passw0rd";

    let resp = h
        .post(
            "/portal/admin/members/new",
            &[
                ("email", &existing),
                ("username", "typed_username"),
                ("full_name", HOSTILE),
                ("password", PASSWORD),
                ("membership_type_id", &type_id),
                ("status", "Honorary"),
                ("notes", "Typed notes"),
            ],
        )
        .await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = body_string(resp).await;
    assert!(html.starts_with("<!DOCTYPE html>"), "full document");
    assert!(html.contains("/static/style.css"), "site layout present");
    assert!(html.contains("Add New Member"), "the form page itself");
    assert!(html.contains("The member was not saved."), "banner present");
    assert!(
        html.contains("Email or username already exists"),
        "says why"
    );
    assert!(
        html.contains(&format!(r#"value="{existing}""#)),
        "email echoed"
    );
    assert!(
        html.contains(r#"value="typed_username""#),
        "username echoed"
    );
    assert!(html.contains(HOSTILE_ESCAPED), "full name echoed, escaped");
    assert!(html.contains("Typed notes"), "notes echoed");
    assert!(
        html.contains(r#"value="Honorary" selected"#),
        "status still selected"
    );
    assert!(!html.contains(PASSWORD), "the password is never sent back");
    assert_eq!(h.count("members").await, before, "nothing persisted");

    let resp = h
        .post(
            "/portal/admin/members/new",
            &[
                ("email", "fresh@example.com"),
                ("username", "fresh_user"),
                ("full_name", "Fresh User"),
                ("password", "short"),
                ("membership_type_id", &type_id),
            ],
        )
        .await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = body_string(resp).await;
    assert!(html.contains("The member was not saved."));
    assert!(
        html.contains("Password must be at least 10 bytes (yours is 5)"),
        "the password policy is enforced server-side"
    );
    assert!(html.contains(r#"value="fresh@example.com""#));
    assert_eq!(h.count("members").await, before, "nothing persisted");

    // A form with fields missing altogether is reported on the page too,
    // not by the extractor.
    let resp = h.post("/portal/admin/members/new", &[]).await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body_string(resp).await.contains("Choose a membership type"));
}

// --- Member submissions --------------------------------------------------

#[tokio::test]
async fn submission_with_a_past_preferred_time_is_refused_and_keeps_the_form() {
    let h = harness().await;
    let resp = h
        .post_multipart(
            "/portal/submissions",
            multipart(&[
                Part::Text("title", "Time travel for beginners"),
                Part::Text("abstract", "It already happened."),
                Part::Text("visibility", "members"),
                Part::Text("preferred_start", "2020-11-04T18:30"),
            ]),
        )
        .await;
    let html = assert_form_with_error(
        resp,
        "New submission",
        "Preferred date/time must be in the future.",
    )
    .await;
    assert!(html.contains(r#"value="2020-11-04T18:30""#), "start kept");
    assert!(
        html.contains(r#"min=""#),
        "the picker is told the earliest time it may offer"
    );
    assert_eq!(h.count("submissions").await, 0, "nothing persisted");
}

#[tokio::test]
async fn submission_create_failure_keeps_the_form_and_discards_the_upload() {
    let h = harness().await;
    let resp = h
        .post_multipart(
            "/portal/submissions",
            multipart(&[
                Part::Text("title", "  "),
                Part::Text("abstract", HOSTILE),
                Part::Text("visibility", "public"),
                Part::Text("preferred_start", "2099-06-01T18:30"),
                Part::Text("duration_minutes", "45"),
                Part::File("attachment", "paper.pdf", &pdf(4096)),
            ]),
        )
        .await;
    let html = assert_form_with_error(resp, "New submission", "Title is required.").await;
    assert!(html.contains(HOSTILE_ESCAPED), "abstract echoed, escaped");
    assert!(!html.contains(HOSTILE), "abstract never echoed raw");
    assert!(
        html.contains(r#"value="public" selected"#),
        "visibility kept"
    );
    assert!(html.contains(r#"value="2099-06-01T18:30""#), "start kept");
    assert!(html.contains(r#"value="45""#), "duration kept");
    assert!(
        html.contains("The file you attached was not kept. Select it again before saving."),
        "says the file must be chosen again"
    );
    assert_eq!(h.count("submissions").await, 0, "nothing persisted");
    assert_eq!(h.stored_attachments(), 0, "the uploaded file was discarded");
}

#[tokio::test]
async fn submission_accepts_a_pdf_larger_than_the_default_body_limit() {
    let h = harness().await;
    // Comfortably over axum's 2 MB extractor default, under the 10 MB the
    // form advertises.
    let resp = h
        .post_multipart(
            "/portal/submissions",
            multipart(&[
                Part::Text("title", "Big paper"),
                Part::Text("abstract", "With a real attachment"),
                Part::Text("visibility", "members"),
                Part::File("attachment", "paper.pdf", &pdf(5 * 1024 * 1024)),
            ]),
        )
        .await;
    assert_redirect(&resp, "/portal/submissions/");
    assert_eq!(h.count("submissions").await, 1);
    assert_eq!(
        h.scalar("SELECT title FROM submissions").await,
        "Big paper",
        "the text fields arrived with the file"
    );
    let stored: Option<String> = sqlx::query_scalar("SELECT attachment_path FROM submissions")
        .fetch_one(&h.state.service_context.db_pool)
        .await
        .unwrap();
    assert!(stored.is_some(), "attachment recorded");
    assert_eq!(h.stored_attachments(), 1);

    // The same holds for replacing the attachment on the edit form.
    let id = h.scalar("SELECT id FROM submissions").await;
    let resp = h
        .post_multipart(
            &format!("/portal/submissions/{id}/update"),
            multipart(&[
                Part::Text("title", "Big paper, revised"),
                Part::Text("abstract", "With a real attachment"),
                Part::Text("visibility", "members"),
                Part::File("attachment", "paper-v2.pdf", &pdf(5 * 1024 * 1024)),
            ]),
        )
        .await;
    assert_redirect(&resp, "/portal/submissions/");
    assert_eq!(
        h.scalar("SELECT title FROM submissions").await,
        "Big paper, revised"
    );
    assert_eq!(h.stored_attachments(), 1, "the replaced file was removed");
}

#[tokio::test]
async fn submission_with_an_oversized_or_non_pdf_file_is_refused_on_the_page() {
    let h = harness().await;
    let resp = h
        .post_multipart(
            "/portal/submissions",
            multipart(&[
                Part::Text("title", "Too big"),
                Part::Text("abstract", "Typed abstract"),
                Part::File("attachment", "huge.pdf", &pdf(10 * 1024 * 1024 + 1)),
            ]),
        )
        .await;
    let html = assert_form_with_error(resp, "New submission", "File too large (max 10 MB)").await;
    assert!(html.contains(r#"value="Too big""#), "title kept");
    assert!(html.contains("Typed abstract"), "abstract kept");

    let resp = h
        .post_multipart(
            "/portal/submissions",
            multipart(&[
                Part::Text("title", "Not a PDF"),
                Part::File("attachment", "page.pdf", b"<html><script>alert(1)</script>"),
            ]),
        )
        .await;
    assert_form_with_error(
        resp,
        "New submission",
        "File content is not a recognized PDF document.",
    )
    .await;

    // Past the route's body limit the form cannot be read to the end. The
    // fields that did arrive are kept and the page says what happened.
    let resp = h
        .post_multipart(
            "/portal/submissions",
            multipart(&[
                Part::Text("title", "Way too big"),
                Part::File("attachment", "enormous.pdf", &pdf(13 * 1024 * 1024)),
                Part::Text("abstract", "Never arrives"),
            ]),
        )
        .await;
    let html = assert_form_with_error(resp, "New submission", "interrupted or too large").await;
    assert!(
        html.contains(r#"value="Way too big""#),
        "title kept:\n{html}"
    );

    assert_eq!(h.count("submissions").await, 0, "nothing persisted");
    assert_eq!(h.stored_attachments(), 0, "no file left behind");
}

#[tokio::test]
async fn submission_update_failure_keeps_what_was_typed() {
    let h = harness().await;
    let id = h.insert_submission(SubmissionStatus::Submitted).await;
    let resp = h
        .post_multipart(
            &format!("/portal/submissions/{id}/update"),
            multipart(&[
                Part::Text("title", ""),
                Part::Text("abstract", HOSTILE),
                Part::Text("visibility", "public"),
                Part::Text("duration_minutes", "0"),
                Part::File("attachment", "paper.pdf", &pdf(4096)),
            ]),
        )
        .await;
    let html =
        assert_form_with_error(resp, "Stored title", "Duration must be at least 1 minute").await;
    assert!(
        html.contains(HOSTILE_ESCAPED),
        "typed abstract shown, escaped"
    );
    assert!(
        html.contains(r#"value="public" selected"#),
        "visibility kept"
    );
    assert!(html.contains("The file you attached was not kept."));
    assert_eq!(
        h.scalar("SELECT abstract_text FROM submissions").await,
        "Stored abstract",
        "row untouched"
    );
    assert_eq!(h.stored_attachments(), 0, "the uploaded file was discarded");
}

#[tokio::test]
async fn refused_submission_actions_show_the_page_with_the_reason() {
    let h = harness().await;
    let withdrawn = h.insert_submission(SubmissionStatus::Withdrawn).await;

    let resp = h
        .post_multipart(
            &format!("/portal/submissions/{withdrawn}/update"),
            multipart(&[Part::Text("title", "Edited"), Part::Text("abstract", "x")]),
        )
        .await;
    let html = assert_page_with_error(resp, "Stored title", "can no longer be edited").await;
    assert!(
        !html.contains("Fix the following and submit again"),
        "there is no edit form left to fix"
    );

    let resp = h
        .post(&format!("/portal/submissions/{withdrawn}/withdraw"), &[])
        .await;
    assert_page_with_error(
        resp,
        "Stored title",
        "This submission is already in a final state.",
    )
    .await;

    let open = h.insert_submission(SubmissionStatus::Submitted).await;
    let resp = h
        .post(&format!("/portal/submissions/{open}/delete"), &[])
        .await;
    assert_page_with_error(
        resp,
        "Stored title",
        "Only a withdrawn or declined submission can be deleted.",
    )
    .await;
    assert_eq!(h.count("submissions").await, 2, "nothing deleted");
}

#[tokio::test]
async fn refused_review_decision_shows_the_page_with_the_typed_note() {
    let h = harness().await;
    let declined = h.insert_submission(SubmissionStatus::Declined).await;
    let resp = h
        .post(
            &format!("/portal/admin/submissions/{declined}/accept"),
            &[
                ("reviewer_note", "Typed note"),
                ("schedule_start", "2099-06-01T18:30"),
            ],
        )
        .await;
    assert_page_with_error(resp, "Stored title", "already been decided or withdrawn").await;
    assert_eq!(
        h.scalar(&format!(
            "SELECT status FROM submissions WHERE id = '{declined}'"
        ))
        .await,
        "declined"
    );

    let open = h.insert_submission(SubmissionStatus::Submitted).await;
    let long_note = "n".repeat(2001);
    let resp = h
        .post(
            &format!("/portal/admin/submissions/{open}/decline"),
            &[("reviewer_note", &long_note)],
        )
        .await;
    let html = assert_page_with_error(resp, "Stored title", "Reviewer note must be at most").await;
    assert!(html.contains(&long_note), "typed note kept");
    assert_eq!(
        h.scalar(&format!(
            "SELECT status FROM submissions WHERE id = '{open}'"
        ))
        .await,
        "submitted",
        "nothing decided"
    );
}

// --- Records that do not exist -------------------------------------------

#[tokio::test]
async fn missing_records_get_the_not_found_page() {
    let h = harness().await;
    let nobody = Uuid::new_v4();
    for (uri, what) in [
        (format!("/portal/admin/types/event/{nobody}"), "event type"),
        (
            "/portal/admin/types/event/not-a-uuid".to_string(),
            "event type",
        ),
        (
            format!("/portal/admin/types/announcement/{nobody}"),
            "announcement type",
        ),
        (
            format!("/portal/admin/types/membership/{nobody}"),
            "membership type",
        ),
        (
            format!("/portal/admin/finance/accounts/{nobody}/edit"),
            "expense account",
        ),
        (
            format!("/portal/admin/finance/categories/{nobody}/edit"),
            "expense category",
        ),
        (
            "/portal/admin/finance/expenses/not-a-uuid/edit".to_string(),
            "expense",
        ),
        (format!("/portal/submissions/{nobody}"), "submission"),
        ("/portal/submissions/not-a-uuid".to_string(), "submission"),
        (format!("/portal/admin/submissions/{nobody}"), "submission"),
    ] {
        assert_not_found_page(h.get(&uri).await, what).await;
    }

    for uri in [
        format!("/portal/admin/types/event/{nobody}"),
        format!("/portal/admin/finance/accounts/{nobody}"),
        format!("/portal/admin/finance/accounts/{nobody}/delete"),
        format!("/portal/admin/settings/member-fields/{nobody}/delete"),
        format!("/portal/submissions/{nobody}/withdraw"),
        format!("/portal/admin/submissions/{nobody}/review"),
    ] {
        let resp = h.post(&uri, &[("name", "x")]).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
        let html = body_string(resp).await;
        assert!(
            html.contains("does not exist, or has been removed."),
            "{uri}"
        );
    }
}

#[tokio::test]
async fn editing_a_submission_that_is_not_yours_is_not_found_and_keeps_no_upload() {
    let h = harness().await;
    let stranger = h
        .state
        .service_context
        .member_repo
        .create(CreateMemberRequest {
            email: "owner@example.com".into(),
            username: "owner".into(),
            full_name: "Owner".into(),
            password: "p4ssword_long_enough".into(),
            membership_type_id: None,
            ..Default::default()
        })
        .await
        .expect("create owner");
    let id = h.insert_submission(SubmissionStatus::Submitted).await;
    sqlx::query("UPDATE submissions SET submitter_member_id = ? WHERE id = ?")
        .bind(stranger.id.to_string())
        .bind(id.to_string())
        .execute(&h.state.service_context.db_pool)
        .await
        .expect("reassign submission");

    // The harness user is an admin: allowed to read it, not to edit it.
    let resp = h
        .post_multipart(
            &format!("/portal/submissions/{id}/update"),
            multipart(&[
                Part::Text("title", "Hijacked"),
                Part::Text("abstract", "x"),
                Part::File("attachment", "paper.pdf", &pdf(4096)),
            ]),
        )
        .await;
    assert_not_found_page(resp, "submission").await;
    assert_eq!(
        h.scalar("SELECT title FROM submissions").await,
        "Stored title"
    );
    assert_eq!(h.stored_attachments(), 0, "the uploaded file was discarded");
}

#[tokio::test]
async fn another_members_submission_is_indistinguishable_from_a_missing_one() {
    let h = harness().await;
    let stranger = h
        .state
        .service_context
        .member_repo
        .create(CreateMemberRequest {
            email: "stranger@example.com".into(),
            username: "stranger".into(),
            full_name: "Stranger".into(),
            password: "p4ssword_long_enough".into(),
            membership_type_id: None,
            ..Default::default()
        })
        .await
        .expect("create stranger");
    h.state
        .service_context
        .member_repo
        .update(
            stranger.id,
            UpdateMemberRequest {
                status: Some(MemberStatus::Active),
                ..Default::default()
            },
        )
        .await
        .expect("activate stranger");
    let (_, stranger_session) = h
        .state
        .service_context
        .auth_service
        .create_session(stranger.id, 24)
        .await
        .expect("session");
    let id = h.insert_submission(SubmissionStatus::Submitted).await;

    for uri in [
        format!("/portal/submissions/{id}"),
        format!("/portal/submissions/{id}/attachment"),
        format!("/portal/submissions/{}", Uuid::new_v4()),
    ] {
        let resp = h
            .send(
                Request::builder()
                    .uri(&uri)
                    .header(header::COOKIE, format!("session={stranger_session}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
        let html = body_string(resp).await;
        assert!(!html.contains("Stored title"), "nothing disclosed at {uri}");
        assert!(html.contains("This submission does not exist, or has been removed."));
    }
}
