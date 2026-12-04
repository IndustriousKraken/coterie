//! The admin "new event" / "new announcement" forms are ordinary
//! full-page POSTs, so a submission that is not saved has to come back
//! as the full form page — error banner on top, everything the admin
//! typed still in the fields — never as a bare HTMX alert fragment.
//!
//! The second half covers the other way a save can look lost: it worked,
//! but the item is not visible where the admin expected. The page they
//! land on has to say who can see it.

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    response::Response,
    Router,
};
use coterie::{
    api::state::AppState,
    domain::{CreateMemberRequest, MemberStatus, UpdateMemberRequest},
};
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{build_app_state, fresh_pool};

const BOUNDARY: &str = "----coterie-admin-form-test";

struct Harness {
    state: AppState,
    app: Router,
    session: String,
}

async fn harness() -> Harness {
    let state = build_app_state(fresh_pool().await).await;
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

    Harness {
        app: coterie::web::create_web_routes(state.clone()),
        state,
        session,
    }
}

impl Harness {
    async fn get(&self, uri: &str) -> Response {
        let request = Request::builder()
            .method("GET")
            .uri(uri)
            .header(header::COOKIE, format!("session={}", self.session))
            .body(Body::empty())
            .unwrap();
        self.app.clone().oneshot(request).await.unwrap()
    }

    async fn post_body(&self, uri: &str, body: Vec<u8>) -> Response {
        let request = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::COOKIE, format!("session={}", self.session))
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(Body::from(body))
            .unwrap();
        self.app.clone().oneshot(request).await.unwrap()
    }

    async fn post(&self, uri: &str, fields: &[(&str, &str)]) -> Response {
        self.post_body(uri, multipart(fields, true)).await
    }

    async fn event_count(&self) -> usize {
        self.state
            .service_context
            .event_repo
            .list(100, 0)
            .await
            .expect("list events")
            .len()
    }

    async fn announcement_count(&self) -> usize {
        self.state
            .service_context
            .announcement_repo
            .list(100, 0)
            .await
            .expect("list announcements")
            .len()
    }
}

fn multipart(fields: &[(&str, &str)], terminated: bool) -> Vec<u8> {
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

async fn body_string(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).to_string()
}

/// Whether the checkbox `name` is rendered ticked.
fn is_ticked(html: &str, name: &str) -> bool {
    let tag = html
        .split(&format!(r#"name="{name}""#))
        .nth(1)
        .unwrap_or_else(|| panic!("checkbox {name} present"));
    tag[..tag.find('>').unwrap()].contains("checked")
}

fn file_part(filename: &str, data: &[u8]) -> Vec<u8> {
    let mut part = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"image\"; \
         filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    part.extend_from_slice(data);
    part.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    part
}

fn location(resp: &Response) -> String {
    resp.headers()
        .get(header::LOCATION)
        .expect("redirect location")
        .to_str()
        .unwrap()
        .to_string()
}

/// A submission that was not saved comes back as the whole page, in the
/// site layout, with the banner — not as a lone alert fragment.
async fn assert_form_page_with_error(resp: Response, heading: &str, error: &str) -> String {
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = body_string(resp).await;
    assert!(html.starts_with("<!DOCTYPE html>"), "full document");
    assert!(html.contains("/static/style.css"), "site layout present");
    assert!(html.contains(heading), "the form page itself: {heading}");
    assert!(
        html.contains("was not saved"),
        "banner states nothing was saved"
    );
    assert!(html.contains(error), "missing error {error:?}");
    html
}

const EVENT_NEW: &str = "/portal/admin/events/new";
const ANNOUNCEMENT_NEW: &str = "/portal/admin/announcements/new";

fn event_fields<'a>(overrides: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut fields = vec![
        ("csrf_token", "unchecked-in-this-router"),
        ("title", "Lockpicking <101> & Friends"),
        ("description", "Bring your own \"picks\"."),
        ("event_type", "Social"),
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
    // An override replaces a default; anything else is appended, so a
    // checkbox group can be given several times.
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

// --- Event create: failures re-render the form ---------------------------

#[tokio::test]
async fn new_event_page_renders_defaults_without_a_banner() {
    let h = harness().await;
    let resp = h.get(EVENT_NEW).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_string(resp).await;
    assert!(html.contains("Create New Event"));
    assert!(!html.contains("was not saved"));
    assert!(html.contains(r#"name="repeat_interval" value="1""#));
    assert!(html.contains(r#"data-repeat-kind="none""#));
    assert!(!html.contains("Alpine.$data"));
}

#[tokio::test]
async fn event_create_with_invalid_price_rerenders_the_form_with_input_intact() {
    let h = harness().await;
    let resp = h
        .post(
            EVENT_NEW,
            &event_fields(&[("member_price", "-5"), ("rsvp_required", "true")]),
        )
        .await;

    let html = assert_form_page_with_error(
        resp,
        "Create New Event",
        "Member price: Price can&#x27;t be negative",
    )
    .await;
    assert!(html.contains(r#"value="Lockpicking &lt;101&gt; &amp; Friends""#));
    assert!(html.contains("Bring your own &quot;picks&quot;.</textarea>"));
    assert!(html.contains(r#"value="Room 101""#));
    assert!(html.contains(r#"value="2099-06-01T18:30""#));
    assert!(html.contains(r#"value="2099-06-01T20:00""#));
    assert!(html.contains(r#"value="12""#));
    assert!(html.contains(r#"value="-5""#));
    assert!(html.contains(r#"<option value="Social" selected>"#));
    assert!(html.contains(r#"<option value="MembersOnly" selected>"#));
    assert!(is_ticked(&html, "rsvp_required"));
    assert!(!is_ticked(&html, "guest_registration_enabled"));
    assert!(!html.contains("Select it again"), "no image was attached");
    assert_eq!(h.event_count().await, 0, "nothing was created");
}

#[tokio::test]
async fn event_create_with_blank_title_is_rejected_server_side() {
    let h = harness().await;
    let resp = h.post(EVENT_NEW, &event_fields(&[("title", "   ")])).await;

    let html = assert_form_page_with_error(resp, "Create New Event", "Title is required").await;
    assert!(html.contains(r#"value="Room 101""#));
    assert!(html.contains(r#"value="2099-06-01T18:30""#));
    assert_eq!(h.event_count().await, 0);
}

#[tokio::test]
async fn event_create_reports_every_problem_at_once() {
    let h = harness().await;
    let resp = h
        .post(
            EVENT_NEW,
            &event_fields(&[
                ("title", ""),
                ("start_time", ""),
                ("guest_price", "free"),
                ("max_attendees", "0"),
            ]),
        )
        .await;

    let html = assert_form_page_with_error(resp, "Create New Event", "Title is required").await;
    for error in [
        "Start time is required",
        "Guest price: Invalid price",
        "Max attendees must be 1 or more",
    ] {
        assert!(html.contains(error), "missing {error:?}");
    }
    assert_eq!(h.event_count().await, 0);
}

#[tokio::test]
async fn event_create_keeps_recurrence_and_pass_fields_on_failure() {
    let h = harness().await;
    let resp = h
        .post(
            EVENT_NEW,
            &event_fields(&[
                ("repeat_kind", "weekly"),
                ("repeat_interval", "2"),
                ("repeat_weekdays", "tue"),
                ("repeat_weekdays", "thu"),
                ("repeat_ordinal", "3"),
                ("repeat_weekday", "fri"),
                ("repeat_until", "2099-09-01T00:00"),
                ("series_member_price", "-40"),
                ("series_capacity", "20"),
                ("series_guest_registration_enabled", "true"),
            ]),
        )
        .await;

    let html = assert_form_page_with_error(
        resp,
        "Create New Event",
        "Member pass price: Price can&#x27;t be negative",
    )
    .await;
    assert!(html.contains(r#"data-repeat-kind="weekly""#));
    assert!(html.contains("Alpine.$data"), "series fields are re-opened");
    assert!(html.contains(r#"name="repeat_interval" value="2""#));
    assert!(html.contains(r#"name="repeat_weekdays" value="tue" checked"#));
    assert!(html.contains(r#"name="repeat_weekdays" value="thu" checked"#));
    assert!(!html.contains(r#"name="repeat_weekdays" value="mon" checked"#));
    assert!(html.contains(r#"<option value="3" selected>"#));
    assert!(html.contains(r#"<option value="fri" selected>"#));
    assert!(html.contains(r#"name="repeat_until" value="2099-09-01T00:00""#));
    assert!(html.contains(r#"name="series_member_price" value="-40""#));
    assert!(html.contains(r#"name="series_capacity" value="20""#));
    assert_eq!(h.event_count().await, 0);
}

#[tokio::test]
async fn event_create_never_passes_a_submitted_repeat_kind_to_script() {
    let h = harness().await;
    let resp = h
        .post(
            EVENT_NEW,
            &event_fields(&[("repeat_kind", "weekly\"><script>alert(1)</script>")]),
        )
        .await;

    let html = assert_form_page_with_error(
        resp,
        "Create New Event",
        "Invalid recurrence: unknown recurrence kind",
    )
    .await;
    assert!(html.contains(r#"data-repeat-kind="none""#));
    assert!(!html.contains("alert(1)"));
}

#[tokio::test]
async fn event_create_refused_by_the_service_rerenders_the_form() {
    let h = harness().await;
    // A priced class with no "Until" date gets past the form and is
    // refused by the service.
    let resp = h
        .post(
            EVENT_NEW,
            &event_fields(&[
                ("repeat_kind", "weekly"),
                ("repeat_weekdays", "tue"),
                ("series_member_price", "40"),
            ]),
        )
        .await;

    let html = assert_form_page_with_error(resp, "Create New Event", "Error creating event:").await;
    assert!(html.contains(r#"value="Room 101""#));
    assert!(html.contains(r#"name="series_member_price" value="40""#));
    assert_eq!(h.event_count().await, 0);
}

#[tokio::test]
async fn event_create_with_an_interrupted_upload_says_so_and_keeps_what_arrived() {
    let h = harness().await;
    let body = multipart(
        &[("title", "Half a form"), ("start_time", "2099-06-01T18:30")],
        false,
    );
    let resp = h.post_body(EVENT_NEW, body).await;

    let html = assert_form_page_with_error(
        resp,
        "Create New Event",
        "The upload was interrupted or too large",
    )
    .await;
    assert!(html.contains(r#"value="Half a form""#));
    assert!(html.contains("If you attached an image, select it again"));
    assert!(
        !html.contains("is required"),
        "fields that never arrived are not reported as the admin's mistakes",
    );
    assert_eq!(h.event_count().await, 0);
}

const PNG_MAGIC: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

fn png_of(len: usize) -> Vec<u8> {
    let mut png = PNG_MAGIC.to_vec();
    png.resize(len, 0);
    png
}

// The form promises "Max 10 MB". axum's 2MB extractor default used to
// make the handler unable to read ANY field of a form carrying a larger
// image, which is what an ordinary phone photo is.
#[tokio::test]
async fn event_create_accepts_an_image_larger_than_the_extractor_default() {
    let h = harness().await;
    let mut body = multipart(&event_fields(&[]), false);
    body.extend(file_part("poster.png", &png_of(3 * 1024 * 1024)));
    let resp = h.post_body(EVENT_NEW, body).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);

    let events = h
        .state
        .service_context
        .event_repo
        .list(100, 0)
        .await
        .unwrap();
    let image_url = events[0].image_url.clone().expect("image stored");
    coterie::web::uploads::delete_if_upload(
        &h.state.settings.server.uploads_path(),
        Some(&image_url),
    )
    .await;
}

#[tokio::test]
async fn event_create_with_an_oversized_image_keeps_every_field() {
    let h = harness().await;
    let mut body = multipart(&event_fields(&[]), false);
    body.extend(file_part("poster.png", &png_of(11 * 1024 * 1024)));
    let resp = h.post_body(EVENT_NEW, body).await;

    let html =
        assert_form_page_with_error(resp, "Create New Event", "File too large (max 10 MB)").await;
    assert!(html.contains(r#"value="Lockpicking &lt;101&gt; &amp; Friends""#));
    assert!(html.contains(r#"value="2099-06-01T18:30""#));
    assert_eq!(h.event_count().await, 0);
}

#[tokio::test]
async fn event_create_failing_after_an_image_upload_drops_the_file_and_says_to_reselect() {
    let h = harness().await;
    // Other tests share this uploads directory, so the upload is found by
    // its content rather than by diffing the directory listing.
    let image = [PNG_MAGIC.as_slice(), Uuid::new_v4().as_bytes()].concat();
    let mut body = multipart(&event_fields(&[("member_price", "-5")]), false);
    body.extend(file_part("poster.png", &image));
    let resp = h.post_body(EVENT_NEW, body).await;

    let html = assert_form_page_with_error(
        resp,
        "Create New Event",
        "Member price: Price can&#x27;t be negative",
    )
    .await;
    assert!(html.contains("The image you attached was not kept. Select it again before saving."));
    let orphaned = std::fs::read_dir(h.state.settings.server.uploads_path())
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| std::fs::read(entry.path()).is_ok_and(|bytes| bytes == image));
    assert!(!orphaned, "the upload is not left behind");
    assert_eq!(h.event_count().await, 0);
}

#[tokio::test]
async fn event_create_with_a_rejected_image_reports_it_alongside_field_errors() {
    let h = harness().await;
    let mut body = multipart(&event_fields(&[("member_price", "-5")]), false);
    body.extend(file_part("poster.txt", b"not an image"));
    let resp = h.post_body(EVENT_NEW, body).await;

    // A rejected upload explains itself; it is the one case where
    // "select it again" would be the wrong advice.
    let html =
        assert_form_page_with_error(resp, "Create New Event", "Error uploading image:").await;
    assert!(html.contains("Member price: Price can&#x27;t be negative"));
    assert!(!html.contains("Select it again"));
    assert_eq!(h.event_count().await, 0);
}

// --- Announcement create: failures re-render the form --------------------

#[tokio::test]
async fn announcement_create_failure_rerenders_the_form_with_input_intact() {
    let h = harness().await;
    let resp = h
        .post(
            ANNOUNCEMENT_NEW,
            &[
                ("title", "Results <are> in"),
                ("content", "   "),
                ("announcement_type", "Awards"),
                ("is_public", "true"),
                ("publish_now", "true"),
                ("scheduled_publish_at", "tomorrow-ish"),
            ],
        )
        .await;

    let html =
        assert_form_page_with_error(resp, "Create New Announcement", "Content is required").await;
    assert!(html.contains("Schedule publish at is not a valid date and time"));
    assert!(html.contains(r#"value="Results &lt;are&gt; in""#));
    assert!(html.contains(r#"<option value="Awards" selected>"#));
    assert!(html.contains(r#"value="tomorrow-ish""#));
    for (name, ticked) in [
        ("is_public", true),
        ("publish_now", true),
        ("featured", false),
    ] {
        assert_eq!(is_ticked(&html, name), ticked, "{name}");
    }
    assert_eq!(h.announcement_count().await, 0, "nothing was created");
}

#[tokio::test]
async fn announcement_create_with_blank_title_is_rejected_server_side() {
    let h = harness().await;
    let resp = h
        .post(
            ANNOUNCEMENT_NEW,
            &[("title", ""), ("content", "Body text survives")],
        )
        .await;

    let html =
        assert_form_page_with_error(resp, "Create New Announcement", "Title is required").await;
    assert!(html.contains("Body text survives</textarea>"));
    assert_eq!(h.announcement_count().await, 0);
}

// --- A successful save says where the item is visible --------------------

#[tokio::test]
async fn created_event_with_default_visibility_lands_on_a_members_only_notice() {
    let h = harness().await;
    let resp = h.post(EVENT_NEW, &event_fields(&[])).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let landing = location(&resp);
    assert!(landing.ends_with("?saved=1"), "{landing}");
    assert_eq!(h.event_count().await, 1);

    let html = body_string(h.get(&landing).await).await;
    assert!(
        html.contains("Saved. Visible to members only — it will NOT appear on the public site.")
    );

    // The banner belongs to the redirect, not to the page: a later visit
    // does not repeat it, and the flag is a fixed value, never echoed.
    let plain = landing.trim_end_matches("?saved=1");
    assert!(!body_string(h.get(plain).await).await.contains("Saved."));
    let probed = body_string(h.get(&format!("{plain}?saved=%3Cb%3Ehello")).await).await;
    assert!(!probed.contains("Saved.") && !probed.contains("<b>hello"));
}

#[tokio::test]
async fn created_event_notice_follows_the_saved_visibility() {
    let h = harness().await;
    for (visibility, expected) in [
        (
            "Public",
            "Saved. Visible on the public site and to members.",
        ),
        ("AdminOnly", "Saved. Visible to admins only."),
    ] {
        let resp = h
            .post(EVENT_NEW, &event_fields(&[("visibility", visibility)]))
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let html = body_string(h.get(&location(&resp)).await).await;
        assert!(html.contains(expected), "{visibility}");
    }
}

#[tokio::test]
async fn created_announcement_without_publish_lands_on_a_draft_notice() {
    let h = harness().await;
    let resp = h
        .post(
            ANNOUNCEMENT_NEW,
            &[("title", "Quiet news"), ("content", "Body")],
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let landing = location(&resp);
    assert!(landing.ends_with("?saved=1"), "{landing}");

    let html = body_string(h.get(&landing).await).await;
    assert!(html.contains("Saved as a DRAFT — not visible to anyone until published."));

    // The draft state stays unmissable after the redirect is gone: on the
    // detail page and in the admin list.
    let plain = body_string(h.get(landing.trim_end_matches("?saved=1")).await).await;
    assert!(plain.contains("This is a DRAFT — not visible to anyone until published."));
    assert!(plain.contains("Draft — not visible"));
    let list = body_string(h.get("/portal/admin/announcements").await).await;
    assert!(list.contains("Draft — not visible"));
}

#[tokio::test]
async fn created_announcement_notice_follows_the_saved_state() {
    let h = harness().await;
    for (extra, expected) in [
        (
            vec![("publish_now", "true"), ("is_public", "true")],
            "Published — visible to members and on the public site.",
        ),
        (
            vec![("publish_now", "true")],
            "Published — visible to members.",
        ),
        (
            vec![("scheduled_publish_at", "2099-06-01T09:00")],
            "Scheduled — will publish at Jun 01, 2099 09:00",
        ),
    ] {
        let mut fields = vec![("title", "News"), ("content", "Body")];
        fields.extend(extra);
        let resp = h.post(ANNOUNCEMENT_NEW, &fields).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let landing = location(&resp);

        let html = body_string(h.get(&landing).await).await;
        assert!(html.contains(expected), "missing {expected:?}");

        // Published items need no standing warning once the redirect's
        // banner is gone; a scheduled draft still does.
        let plain = body_string(h.get(landing.trim_end_matches("?saved=1")).await).await;
        assert_eq!(plain.contains(expected), expected.starts_with("Scheduled"));
    }
    let list = body_string(h.get("/portal/admin/announcements").await).await;
    assert!(list.contains("Scheduled — not visible yet"));
}

// --- Update forms are HTMX: they keep answering with fragments -----------

#[tokio::test]
async fn event_update_still_answers_with_an_alert_fragment() {
    let h = harness().await;
    let created = h.post(EVENT_NEW, &event_fields(&[])).await;
    let detail = location(&created);
    let update = format!("{}/update", detail.trim_end_matches("?saved=1"));

    let rejected = h
        .post(
            &update,
            &event_fields(&[("title", " "), ("guest_price", "-1")]),
        )
        .await;
    assert_eq!(rejected.status(), StatusCode::OK, "htmx swaps only 2xx");
    let html = body_string(rejected).await;
    assert!(!html.contains("<html"), "a fragment, not a page");
    assert!(html.contains("Title is required. Guest price: Price can&#x27;t be negative"));

    let saved = h
        .post(&update, &event_fields(&[("visibility", "Public")]))
        .await;
    assert_eq!(saved.status(), StatusCode::OK);
    let html = body_string(saved).await;
    assert!(!html.contains("<html"));
    assert!(html.contains("Event updated successfully. Visible on the public site and to members."));
}

#[tokio::test]
async fn announcement_update_still_answers_with_an_alert_fragment() {
    let h = harness().await;
    let created = h
        .post(ANNOUNCEMENT_NEW, &[("title", "News"), ("content", "Body")])
        .await;
    let detail = location(&created);
    let update = format!("{}/update", detail.trim_end_matches("?saved=1"));

    let rejected = h.post(&update, &[("title", ""), ("content", "Body")]).await;
    assert_eq!(rejected.status(), StatusCode::OK, "htmx swaps only 2xx");
    let html = body_string(rejected).await;
    assert!(!html.contains("<html"), "a fragment, not a page");
    assert!(html.contains("Title is required"));

    let saved = h
        .post(&update, &[("title", "News, edited"), ("content", "")])
        .await;
    let html = body_string(saved).await;
    assert!(!html.contains("<html"));
    assert!(html.contains(
        "Announcement updated successfully. This is a DRAFT — not visible to anyone until published."
    ));
}
