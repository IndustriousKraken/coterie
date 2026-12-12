//! The admin "new event" / "new announcement" forms, and the detail
//! pages they lead to, through the full app.
//!
//! Three promises are pinned here:
//!
//! - A submission that does not become an event or announcement is not
//!   thrown away: it is kept as an incomplete draft, and the browser is
//!   sent to a page that shows everything the admin typed, what was
//!   wrong, and that nothing is visible to anyone yet. (The draft's own
//!   life — resubmitting, deleting, listing — is in
//!   `admin_form_drafts_test.rs`.)
//! - A save that worked says who can see the item, and the page it lands
//!   on never contradicts itself — after a create, an edit, a publish.
//! - The type an admin picks is the type that is stored.

use axum::{http::StatusCode, response::Response};
use coterie::domain::{AnnouncementType, EventType, FormDraftKind};
use sqlx::Row;
use uuid::Uuid;

#[path = "common/admin_forms.rs"]
mod admin_forms;
mod common;
use admin_forms::*;

const EVENT_DRAFTS: &str = "/portal/admin/events/drafts/";
const ANNOUNCEMENT_DRAFTS: &str = "/portal/admin/announcements/drafts/";

/// A submission that was not saved sends the browser to its draft: a
/// whole page in the site layout that says, unmissably, what it is.
async fn draft_page(h: &Harness, resp: Response, drafts_prefix: &str, heading: &str) -> String {
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let draft_url = location(&resp);
    assert!(draft_url.starts_with(drafts_prefix), "{draft_url}");

    let page = h.get(&draft_url).await;
    assert_eq!(page.status(), StatusCode::OK);
    let html = body_string(page).await;
    assert!(html.starts_with("<!DOCTYPE html>"), "full document");
    assert!(html.contains("/static/style.css"), "site layout present");
    assert!(html.contains(heading), "the form page itself: {heading}");
    assert!(html.contains("This is an incomplete draft. It was NOT saved as an"));
    assert!(html.contains("not visible to anyone"));
    assert!(
        html.contains("Incomplete draft — not visible"),
        "header pill"
    );
    assert!(
        html.contains(&format!(r#"<form action="{draft_url}""#)),
        "the form posts back to the draft, not to the new-item route",
    );
    html
}

async fn event_draft_page(h: &Harness, resp: Response) -> String {
    let html = draft_page(h, resp, EVENT_DRAFTS, "Create New Event").await;
    assert_eq!(h.event_count().await, 0, "nothing was created");
    assert_eq!(h.drafts(FormDraftKind::Event).await.len(), 1);
    html
}

async fn announcement_draft_page(h: &Harness, resp: Response) -> String {
    let html = draft_page(h, resp, ANNOUNCEMENT_DRAFTS, "Create New Announcement").await;
    assert_eq!(h.announcement_count().await, 0, "nothing was created");
    assert_eq!(h.drafts(FormDraftKind::Announcement).await.len(), 1);
    html
}

/// Every field of [`event_fields`] is back in the form.
fn assert_event_fields_kept(html: &str, event_type: &str) {
    assert!(html.contains(r#"value="Lockpicking &lt;101&gt; &amp; Friends""#));
    assert!(html.contains("Bring your own &quot;picks&quot;.</textarea>"));
    assert_eq!(selected_option(html, "event_type"), event_type);
    assert_eq!(selected_option(html, "visibility"), "MembersOnly");
    assert!(html.contains(r#"value="2099-06-01T18:30""#));
    assert!(html.contains(r#"value="2099-06-01T20:00""#));
    assert!(html.contains(r#"value="Room 101""#));
    assert!(html.contains(r#"value="12""#));
    assert!(html.contains(r#"data-repeat-kind="none""#));
    assert!(html.contains(r#"name="repeat_interval" value="1""#));
}

// --- The new-event page ---------------------------------------------------

#[tokio::test]
async fn new_event_page_renders_defaults_without_a_banner() {
    let h = harness().await;
    let resp = h.get(EVENT_NEW).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_string(resp).await;
    assert!(html.contains("Create New Event"));
    assert!(html.contains(r#"<form action="/portal/admin/events/new""#));
    assert!(!html.contains("was not saved") && !html.contains("ncomplete draft —"));
    assert!(html.contains(r#"name="repeat_interval" value="1""#));
    assert!(html.contains(r#"data-repeat-kind="none""#));
    assert!(!html.contains("Alpine.$data"));

    // The type select posts configured type ids, not names.
    let social = h.event_type("social").await;
    assert!(html.contains(&format!(r#"<option value="{social}" >Social</option>"#)));

    // Saving on purpose skips the browser's own required-field checks.
    let button = html
        .split(r#"name="save_draft""#)
        .nth(1)
        .expect("save-as-draft button");
    let button = &button[..button.find("</button>").unwrap()];
    assert!(button.contains("formnovalidate"));
    assert!(button.contains("Save as incomplete draft"));
    assert!(!html.contains("Delete incomplete draft"));
}

// --- Event create: a failure is kept as a draft ---------------------------

#[tokio::test]
async fn a_failed_event_create_is_kept_as_a_draft_with_every_field_intact() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let resp = h
        .post(
            EVENT_NEW,
            &event_fields(
                &social,
                &[
                    ("member_price", "-5"),
                    ("guest_price", "7.50"),
                    ("rsvp_required", "true"),
                ],
            ),
        )
        .await;

    let html = event_draft_page(&h, resp).await;
    assert!(html.contains("Member price: Price can&#x27;t be negative"));
    assert_event_fields_kept(&html, &social);
    assert!(html.contains(r#"name="member_price""#) && html.contains(r#"value="-5""#));
    assert!(html.contains(r#"value="7.50""#));
    assert!(is_ticked(&html, "rsvp_required"));
    assert!(!is_ticked(&html, "guest_registration_enabled"));
    assert!(!html.contains("Select it again"), "no image was attached");

    let draft = &h.drafts(FormDraftKind::Event).await[0];
    assert_eq!(draft.created_by, Some(h.admin.member_id));
    assert_eq!(
        draft.errors,
        ["Member price: Price can't be negative"],
        "the problems are stored with the draft",
    );
    assert!(
        !draft.form_json.contains("csrf"),
        "the token is never stored: {}",
        draft.form_json,
    );
}

#[tokio::test]
async fn event_create_with_blank_title_is_rejected_server_side() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let resp = h
        .post(EVENT_NEW, &event_fields(&social, &[("title", "   ")]))
        .await;

    let html = event_draft_page(&h, resp).await;
    assert!(html.contains("Title is required"));
    assert!(html.contains(r#"value="Room 101""#));
    assert!(html.contains(r#"value="2099-06-01T18:30""#));
}

#[tokio::test]
async fn event_create_reports_every_problem_at_once() {
    let h = harness().await;
    let resp = h
        .post(
            EVENT_NEW,
            &event_fields(
                "",
                &[
                    ("title", ""),
                    ("start_time", ""),
                    ("guest_price", "free"),
                    ("max_attendees", "0"),
                ],
            ),
        )
        .await;

    let html = event_draft_page(&h, resp).await;
    for error in [
        "Title is required",
        "Start time is required",
        "Guest price: Invalid price",
        "Max attendees must be 1 or more",
        "Event type is required",
    ] {
        assert!(
            html.contains(&format!("<li>{error}</li>")),
            "missing {error:?}"
        );
    }
    assert_eq!(h.drafts(FormDraftKind::Event).await[0].errors.len(), 5);
}

#[tokio::test]
async fn event_create_keeps_recurrence_and_pass_fields_on_failure() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let resp = h
        .post(
            EVENT_NEW,
            &event_fields(
                &social,
                &[
                    ("repeat_kind", "weekly"),
                    ("repeat_interval", "2"),
                    ("repeat_weekdays", "tue"),
                    ("repeat_weekdays", "thu"),
                    ("repeat_day", "17"),
                    ("repeat_ordinal", "3"),
                    ("repeat_weekday", "fri"),
                    ("repeat_until", "2099-09-01T00:00"),
                    ("series_member_price", "-40"),
                    ("series_guest_price", "55"),
                    ("series_capacity", "20"),
                    ("series_guest_registration_enabled", "true"),
                ],
            ),
        )
        .await;

    let html = event_draft_page(&h, resp).await;
    assert!(html.contains("Member pass price: Price can&#x27;t be negative"));
    assert!(html.contains(r#"data-repeat-kind="weekly""#));
    assert!(html.contains("Alpine.$data"), "series fields are re-opened");
    assert!(html.contains(r#"name="repeat_interval" value="2""#));
    assert!(html.contains(r#"name="repeat_weekdays" value="tue" checked"#));
    assert!(html.contains(r#"name="repeat_weekdays" value="thu" checked"#));
    assert!(!html.contains(r#"name="repeat_weekdays" value="mon" checked"#));
    assert!(html.contains(r#"name="repeat_day" value="17""#));
    assert_eq!(selected_option(&html, "repeat_ordinal"), "3");
    assert_eq!(selected_option(&html, "repeat_weekday"), "fri");
    assert!(html.contains(r#"name="repeat_until" value="2099-09-01T00:00""#));
    assert!(html.contains(r#"name="series_member_price" value="-40""#));
    assert!(html.contains(r#"name="series_guest_price" value="55""#));
    assert!(html.contains(r#"name="series_capacity" value="20""#));
    assert!(is_ticked(&html, "series_guest_registration_enabled"));
    assert!(!is_ticked(&html, "guest_registration_enabled"));
}

#[tokio::test]
async fn event_create_never_passes_a_submitted_repeat_kind_to_script() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let resp = h
        .post(
            EVENT_NEW,
            &event_fields(
                &social,
                &[("repeat_kind", "weekly\"><script>alert(1)</script>")],
            ),
        )
        .await;

    let html = event_draft_page(&h, resp).await;
    assert!(html.contains("Invalid recurrence: unknown recurrence kind"));
    assert!(html.contains(r#"data-repeat-kind="none""#));
    assert!(!html.contains("alert(1)"));
}

#[tokio::test]
async fn event_create_refused_by_the_service_is_kept_as_a_draft() {
    let h = harness().await;
    let social = h.event_type("social").await;
    // A priced class with no "Until" date gets past the form and is
    // refused by the service.
    let resp = h
        .post(
            EVENT_NEW,
            &event_fields(
                &social,
                &[
                    ("repeat_kind", "weekly"),
                    ("repeat_weekdays", "tue"),
                    ("series_member_price", "40"),
                ],
            ),
        )
        .await;

    let html = event_draft_page(&h, resp).await;
    assert!(html.contains("Error creating event:"));
    assert!(html.contains(r#"value="Room 101""#));
    assert!(html.contains(r#"name="series_member_price" value="40""#));
}

#[tokio::test]
async fn an_interrupted_event_upload_keeps_what_arrived_as_a_draft() {
    let h = harness().await;
    let body = h.form(
        &[("title", "Half a form"), ("start_time", "2099-06-01T18:30")],
        false,
    );
    let resp = h.post_body(EVENT_NEW, body).await;

    let html = event_draft_page(&h, resp).await;
    assert!(html.contains("The upload was interrupted or too large"));
    assert!(html.contains(r#"value="Half a form""#));
    assert!(html.contains("If you attached an image, select it again"));
    assert!(
        !html.contains("is required"),
        "fields that never arrived are not reported as the admin's mistakes",
    );
}

#[tokio::test]
async fn an_upload_interrupted_before_any_field_makes_no_draft() {
    let h = harness().await;
    // Only the token got through whole; the body breaks off inside the
    // first real field. There is nothing to keep.
    let mut body = h.form(&[], false);
    body.extend_from_slice(
        format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nHalf a ti")
            .as_bytes(),
    );
    let resp = h.post_body(EVENT_NEW, body).await;

    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = body_string(resp).await;
    assert!(html.starts_with("<!DOCTYPE html>"), "full document");
    assert!(html.contains("Create New Event"));
    assert!(html.contains("The event was not saved."));
    assert!(html.contains("The upload was interrupted or too large"));
    assert!(html.contains(r#"<form action="/portal/admin/events/new""#));
    assert!(h.drafts(FormDraftKind::Event).await.is_empty());
    assert_eq!(h.event_count().await, 0);
}

// The form promises "Max 10 MB". axum's 2MB extractor default used to
// make the handler unable to read ANY field of a form carrying a larger
// image, which is what an ordinary phone photo is. Through the full
// stack: the CSRF layer buffers the same body first.
#[tokio::test]
async fn event_create_accepts_an_image_larger_than_the_extractor_default() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let mut image = png_of(3 * 1024 * 1024);
    image.extend_from_slice(Uuid::new_v4().as_bytes());
    let mut body = h.form(&event_fields(&social, &[]), false);
    body.extend(file_part("poster.png", &image));
    let resp = h.post_body(EVENT_NEW, body).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(location(&resp).ends_with("?saved=1"), "{}", location(&resp));

    let events = h
        .state
        .service_context
        .event_repo
        .list(100, 0)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert!(h.drafts(FormDraftKind::Event).await.is_empty());
    assert!(events[0].image_url.is_some(), "image stored");
    assert!(h.upload_exists(&image), "the whole image is on disk");
    assert_eq!(h.upload_count(), 1);
}

#[tokio::test]
async fn event_create_with_an_oversized_image_keeps_every_field() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let mut body = h.form(&event_fields(&social, &[("rsvp_required", "true")]), false);
    body.extend(file_part("poster.png", &png_of(11 * 1024 * 1024)));
    let resp = h.post_body(EVENT_NEW, body).await;

    let html = event_draft_page(&h, resp).await;
    assert!(html.contains("File too large (max 10 MB)"));
    assert_event_fields_kept(&html, &social);
    assert!(is_ticked(&html, "rsvp_required"));
    assert!(
        h.drafts(FormDraftKind::Event).await[0].image_url.is_none(),
        "the rejected image is not kept",
    );
    assert_eq!(h.upload_count(), 0, "nor left on disk");
}

#[tokio::test]
async fn a_failed_event_create_keeps_its_uploaded_image_with_the_draft() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let image = unique_png();
    let mut body = h.form(&event_fields(&social, &[("member_price", "-5")]), false);
    body.extend(file_part("poster.png", &image));
    let resp = h.post_body(EVENT_NEW, body).await;

    let html = event_draft_page(&h, resp).await;
    assert!(html.contains("Member price: Price can&#x27;t be negative"));
    let stored = h.drafts(FormDraftKind::Event).await[0]
        .image_url
        .clone()
        .expect("the draft holds the image");
    assert!(h.upload_exists(&image), "the upload is still on disk");
    assert!(html.contains(&format!(r#"<img src="/{stored}""#)));
    assert!(html.contains(r#"name="remove_image""#));
    assert!(
        !html.contains("Select it again"),
        "the image was kept, so there is nothing to re-select",
    );
}

#[tokio::test]
async fn event_create_with_a_rejected_image_reports_it_alongside_field_errors() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let mut body = h.form(&event_fields(&social, &[("member_price", "-5")]), false);
    body.extend(file_part("poster.txt", b"not an image"));
    let resp = h.post_body(EVENT_NEW, body).await;

    // A rejected upload explains itself; it is the one case where
    // "select it again" would be the wrong advice.
    let html = event_draft_page(&h, resp).await;
    assert!(html.contains("Error uploading image:"));
    assert!(html.contains("Member price: Price can&#x27;t be negative"));
    assert!(!html.contains("Select it again"));
    assert!(!html.contains(r#"name="remove_image""#));
    assert_eq!(h.upload_count(), 0);
}

// --- Announcement create: a failure is kept as a draft --------------------

#[tokio::test]
async fn a_failed_announcement_create_is_kept_as_a_draft_with_every_field_intact() {
    let h = harness().await;
    let awards = h.announcement_type("awards").await;
    let resp = h
        .post(
            ANNOUNCEMENT_NEW,
            &[
                ("title", "Results <are> in"),
                ("content", "   "),
                ("announcement_type", &awards),
                ("is_public", "true"),
                ("publish_now", "true"),
                ("scheduled_publish_at", "tomorrow-ish"),
            ],
        )
        .await;

    let html = announcement_draft_page(&h, resp).await;
    assert!(html.contains("Content is required"));
    assert!(html.contains("Schedule publish at is not a valid date and time"));
    assert!(html.contains(r#"value="Results &lt;are&gt; in""#));
    assert_eq!(selected_option(&html, "announcement_type"), awards);
    assert!(html.contains(r#"value="tomorrow-ish""#));
    for (name, ticked) in [
        ("is_public", true),
        ("publish_now", true),
        ("featured", false),
    ] {
        assert_eq!(is_ticked(&html, name), ticked, "{name}");
    }
}

#[tokio::test]
async fn announcement_create_with_blank_title_is_rejected_server_side() {
    let h = harness().await;
    let news = h.announcement_type("news").await;
    let resp = h
        .post(
            ANNOUNCEMENT_NEW,
            &[
                ("title", ""),
                ("content", "Body text survives"),
                ("announcement_type", &news),
            ],
        )
        .await;

    let html = announcement_draft_page(&h, resp).await;
    assert!(html.contains("Title is required"));
    assert!(html.contains("Body text survives</textarea>"));
}

// --- A successful save says where the item is visible --------------------

#[tokio::test]
async fn created_event_with_default_visibility_lands_on_a_members_only_notice() {
    let h = harness().await;
    let social = h.event_type("social").await;
    // No visibility field at all: the default is what is under test.
    let fields: Vec<_> = event_fields(&social, &[])
        .into_iter()
        .filter(|(name, _)| *name != "visibility")
        .collect();
    let resp = h.post(EVENT_NEW, &fields).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let landing = location(&resp);
    assert!(landing.ends_with("?saved=1"), "{landing}");
    assert_eq!(h.event_count().await, 1);
    assert!(h.drafts(FormDraftKind::Event).await.is_empty());

    let html = body_string(h.get(&landing).await).await;
    assert!(
        html.contains("Saved. Visible to members only — it will NOT appear on the public site.")
    );
    assert_eq!(selected_option(&html, "visibility"), "MembersOnly");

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
    let social = h.event_type("social").await;
    for (visibility, expected) in [
        (
            "Public",
            "Saved. Visible on the public site and to members.",
        ),
        ("AdminOnly", "Saved. Visible to admins only."),
    ] {
        let resp = h
            .post(
                EVENT_NEW,
                &event_fields(&social, &[("visibility", visibility)]),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let html = body_string(h.get(&location(&resp)).await).await;
        assert!(html.contains(expected), "{visibility}");
    }
}

#[tokio::test]
async fn created_announcement_without_publish_lands_on_a_draft_notice() {
    let h = harness().await;
    let news = h.announcement_type("news").await;
    let resp = h
        .post(
            ANNOUNCEMENT_NEW,
            &[
                ("title", "Quiet news"),
                ("content", "Body"),
                ("announcement_type", &news),
            ],
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let landing = location(&resp);
    assert!(landing.ends_with("?saved=1"), "{landing}");

    let html = body_string(h.get(&landing).await).await;
    assert!(html.contains("Saved as a DRAFT — not visible to anyone until published."));

    // The draft state stays unmissable after the redirect is gone: on the
    // detail page and in the admin list. This is the announcement's own
    // unpublished state, which is not an "incomplete draft".
    let plain = body_string(h.get(landing.trim_end_matches("?saved=1")).await).await;
    assert!(plain.contains("This is a DRAFT — not visible to anyone until published."));
    assert!(plain.contains("Draft — not visible"));
    assert!(!plain.contains("ncomplete draft"));
    let list = body_string(h.get("/portal/admin/announcements").await).await;
    assert!(list.contains("Draft — not visible"));
    assert!(!list.contains("ncomplete draft"));
}

#[tokio::test]
async fn created_announcement_notice_follows_the_saved_state() {
    let h = harness().await;
    let news = h.announcement_type("news").await;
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
        let mut fields = vec![
            ("title", "News"),
            ("content", "Body"),
            ("announcement_type", news.as_str()),
        ];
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

// --- The chosen type is the stored type -----------------------------------

async fn only_event(h: &Harness) -> coterie::domain::Event {
    let mut events = h
        .state
        .service_context
        .event_repo
        .list(100, 0)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    events.remove(0)
}

async fn only_announcement(h: &Harness) -> coterie::domain::Announcement {
    let mut announcements = h
        .state
        .service_context
        .announcement_repo
        .list(100, 0)
        .await
        .unwrap();
    assert_eq!(announcements.len(), 1);
    announcements.remove(0)
}

#[tokio::test]
async fn event_create_and_update_store_the_selected_configured_type() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let meeting = h.event_type("member-meeting").await;

    let created = h.post(EVENT_NEW, &event_fields(&social, &[])).await;
    assert_eq!(created.status(), StatusCode::SEE_OTHER);
    let detail = location(&created).trim_end_matches("?saved=1").to_string();
    let event = only_event(&h).await;
    assert_eq!(
        event.event_type_id.map(|id| id.to_string()),
        Some(social.clone())
    );
    assert!(matches!(event.event_type, EventType::Social));

    // The detail page starts on the stored type and names it.
    let html = body_string(h.get(&detail).await).await;
    assert_eq!(selected_option(&html, "event_type"), social);
    assert!(html.contains(r#"<dd class="text-sm text-gray-900">Social</dd>"#));

    let updated = h
        .hx_post(&format!("{detail}/update"), &event_fields(&meeting, &[]))
        .await;
    assert_eq!(updated.status(), StatusCode::OK);
    let event = only_event(&h).await;
    assert_eq!(
        event.event_type_id.map(|id| id.to_string()),
        Some(meeting.clone())
    );
    assert!(matches!(event.event_type, EventType::Meeting));

    let html = body_string(h.get(&detail).await).await;
    assert_eq!(selected_option(&html, "event_type"), meeting);
    assert!(html.contains(r#"<dd class="text-sm text-gray-900">Member Meeting</dd>"#));

    // The admin list names the configured type too, and filters by it.
    let list = body_string(h.get("/portal/admin/events").await).await;
    assert!(list.contains(">Member Meeting</span>"));
    let filtered = |type_id: String| {
        let h = &h;
        async move { body_string(h.get(&format!("/portal/admin/events?type={type_id}")).await).await }
    };
    assert!(filtered(meeting).await.contains("Lockpicking"));
    assert!(filtered(social).await.contains("No events found"));
}

#[tokio::test]
async fn an_event_type_that_is_not_configured_is_refused_on_create_and_update() {
    let h = harness().await;
    let social = h.event_type("social").await;

    // The old form posted type names; a name is not a configured type id
    // and must not fall back to a default type.
    for submitted in ["Social", "", &Uuid::new_v4().to_string()] {
        let resp = h.post(EVENT_NEW, &event_fields(submitted, &[])).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{submitted:?}");
        assert!(location(&resp).starts_with(EVENT_DRAFTS), "{submitted:?}");
    }
    assert_eq!(h.event_count().await, 0, "no event with a made-up type");
    let errors: Vec<_> = h
        .drafts(FormDraftKind::Event)
        .await
        .into_iter()
        .flat_map(|draft| draft.errors)
        .collect();
    assert_eq!(errors.len(), 3, "{errors:?}");
    assert!(errors.contains(&"Event type is required".to_string()));
    assert_eq!(
        errors
            .iter()
            .filter(|e| *e == "Event type is not one of the configured types")
            .count(),
        2,
    );

    let created = h.post(EVENT_NEW, &event_fields(&social, &[])).await;
    let detail = location(&created).trim_end_matches("?saved=1").to_string();
    for (submitted, error) in [
        ("Workshop", "Event type is not one of the configured types"),
        ("", "Event type is required"),
    ] {
        let rejected = h
            .hx_post(&format!("{detail}/update"), &event_fields(submitted, &[]))
            .await;
        assert_eq!(rejected.status(), StatusCode::OK);
        assert!(rejected.headers().get("HX-Redirect").is_none());
        assert!(body_string(rejected).await.contains(error), "{submitted:?}");
    }
    let event = only_event(&h).await;
    assert_eq!(event.event_type_id.map(|id| id.to_string()), Some(social));
}

#[tokio::test]
async fn an_event_saved_before_types_were_recorded_keeps_its_type_until_one_is_chosen() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let created = h.post(EVENT_NEW, &event_fields(&social, &[])).await;
    let detail = location(&created).trim_end_matches("?saved=1").to_string();
    let pool = &h.state.service_context.db_pool;

    // What the old create path stored: a legacy enum and no type id.
    sqlx::query("UPDATE events SET event_type = 'Workshop', event_type_id = NULL")
        .execute(pool)
        .await
        .unwrap();

    // No configured type is plainly "Workshop", so the form offers to
    // leave it alone rather than preselecting some other type.
    let html = body_string(h.get(&detail).await).await;
    assert_eq!(selected_option(&html, "event_type"), "");
    assert!(html.contains("Workshop (not a configured type)"));
    assert!(html.contains(r#"<dd class="text-sm text-gray-900">Workshop</dd>"#));

    let kept = h
        .hx_post(
            &format!("{detail}/update"),
            &event_fields("", &[("title", "Renamed")]),
        )
        .await;
    assert!(kept.headers().get("HX-Redirect").is_some());
    let event = only_event(&h).await;
    assert_eq!(event.title, "Renamed");
    assert!(event.event_type_id.is_none());
    assert!(matches!(event.event_type, EventType::Workshop));

    // A legacy value that IS a configured type starts on that type.
    sqlx::query("UPDATE events SET event_type = 'Social'")
        .execute(pool)
        .await
        .unwrap();
    let html = body_string(h.get(&detail).await).await;
    assert_eq!(selected_option(&html, "event_type"), social);
    assert!(!html.contains("(not a configured type)"));
}

#[tokio::test]
async fn announcement_create_and_update_store_the_selected_configured_type() {
    let h = harness().await;
    let news = h.announcement_type("news").await;
    let awards = h.announcement_type("awards").await;

    let created = h
        .post(
            ANNOUNCEMENT_NEW,
            &[
                ("title", "Winners"),
                ("content", "Body"),
                ("announcement_type", &awards),
            ],
        )
        .await;
    assert_eq!(created.status(), StatusCode::SEE_OTHER);
    let detail = location(&created).trim_end_matches("?saved=1").to_string();
    let announcement = only_announcement(&h).await;
    assert_eq!(
        announcement.announcement_type_id.map(|id| id.to_string()),
        Some(awards.clone()),
    );
    let html = body_string(h.get(&detail).await).await;
    assert_eq!(selected_option(&html, "announcement_type"), awards);
    assert!(html.contains(r#"<dd class="text-sm text-gray-900">Awards</dd>"#));

    let updated = h
        .hx_post(
            &format!("{detail}/update"),
            &[
                ("title", "Winners"),
                ("content", "Body"),
                ("announcement_type", &news),
            ],
        )
        .await;
    assert!(updated.headers().get("HX-Redirect").is_some());
    let announcement = only_announcement(&h).await;
    assert_eq!(
        announcement.announcement_type_id.map(|id| id.to_string()),
        Some(news.clone()),
    );
    assert!(matches!(
        announcement.announcement_type,
        AnnouncementType::News
    ));

    let list = body_string(h.get("/portal/admin/announcements").await).await;
    assert!(list.contains(">News</span>"));
    let filtered = body_string(
        h.get(&format!("/portal/admin/announcements?type={awards}"))
            .await,
    )
    .await;
    assert!(!filtered.contains("Winners"));

    // An unknown or missing type is an error on both paths.
    for submitted in ["Awards", ""] {
        let rejected = h
            .hx_post(
                &format!("{detail}/update"),
                &[
                    ("title", "Winners"),
                    ("content", "Body"),
                    ("announcement_type", submitted),
                ],
            )
            .await;
        assert!(rejected.headers().get("HX-Redirect").is_none());
        assert!(
            body_string(rejected).await.contains("Type is "),
            "{submitted:?}"
        );

        let resp = h
            .post(
                ANNOUNCEMENT_NEW,
                &[
                    ("title", "Another"),
                    ("content", "Body"),
                    ("announcement_type", submitted),
                ],
            )
            .await;
        assert!(
            location(&resp).starts_with(ANNOUNCEMENT_DRAFTS),
            "{submitted:?}"
        );
    }
    assert_eq!(h.announcement_count().await, 1);
}

// --- Editing: the page never contradicts itself ---------------------------

#[tokio::test]
async fn a_rejected_event_update_answers_with_an_alert_fragment() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let created = h.post(EVENT_NEW, &event_fields(&social, &[])).await;
    let detail = location(&created).trim_end_matches("?saved=1").to_string();

    let rejected = h
        .hx_post(
            &format!("{detail}/update"),
            &event_fields(&social, &[("title", " "), ("guest_price", "-1")]),
        )
        .await;
    assert_eq!(rejected.status(), StatusCode::OK, "htmx swaps only 2xx");
    assert!(rejected.headers().get("HX-Redirect").is_none());
    let html = body_string(rejected).await;
    assert!(!html.contains("<html"), "a fragment, not a page");
    assert!(html.contains("Title is required. Guest price: Price can&#x27;t be negative"));
    assert_eq!(only_event(&h).await.title, "Lockpicking <101> & Friends");
}

#[tokio::test]
async fn a_saved_event_update_reloads_the_page_so_every_part_shows_the_new_state() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let created = h
        .post(
            EVENT_NEW,
            &event_fields(&social, &[("visibility", "AdminOnly")]),
        )
        .await;
    let detail = location(&created).trim_end_matches("?saved=1").to_string();

    let saved = h
        .hx_post(
            &format!("{detail}/update"),
            &event_fields(&social, &[("visibility", "Public"), ("title", "Renamed")]),
        )
        .await;
    assert_eq!(saved.status(), StatusCode::OK);
    let landing = header_value(&saved, "HX-Redirect");
    assert_eq!(landing, format!("{detail}?saved=updated"));
    assert!(body_string(saved).await.is_empty(), "nothing to swap in");

    let html = body_string(h.get(&landing).await).await;
    assert!(html.contains("Event updated successfully. Visible on the public site and to members."));
    assert!(html.contains(r#"<h1 class="text-2xl font-bold text-gray-900">Renamed</h1>"#));
    assert!(html.contains(r#"<dd class="text-sm text-gray-900">Public</dd>"#));
    for stale in ["Lockpicking", "Visible to admins only", "Saved."] {
        assert!(!html.contains(stale), "stale: {stale}");
    }

    // The query flags are fixed words and a number; nothing is echoed.
    let probed = body_string(
        h.get(&format!(
            "{detail}?saved=updated&site=%3Cb%3Esent&future=%3Cb%3E3"
        ))
        .await,
    )
    .await;
    assert!(probed.contains("Event updated successfully."));
    assert!(!probed.contains("<b>") && !probed.contains("public site was"));
}

#[tokio::test]
async fn the_detail_page_reports_what_the_public_site_was_told() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let created = h.post(EVENT_NEW, &event_fields(&social, &[])).await;
    let detail = location(&created).trim_end_matches("?saved=1").to_string();

    let sent = body_string(h.get(&format!("{detail}?saved=updated&site=sent")).await).await;
    assert!(sent.contains("it will NOT appear on the public site. The public site was updated."));
    assert!(!sent.contains("was NOT updated"));

    let failed = body_string(h.get(&format!("{detail}?saved=updated&site=failed")).await).await;
    assert!(failed.contains("Event updated successfully."));
    assert!(failed.contains("The public site was NOT updated with this change."));
    assert!(failed.contains("Resend to public site"));

    let series = body_string(h.get(&format!("{detail}?saved=updated&future=3")).await).await;
    assert!(series.contains("Event updated. 3 future occurrences also updated."));
}

#[tokio::test]
async fn announcement_updates_and_publishing_reload_the_page_with_the_new_state() {
    let h = harness().await;
    let news = h.announcement_type("news").await;
    let created = h
        .post(
            ANNOUNCEMENT_NEW,
            &[
                ("title", "News"),
                ("content", "Body"),
                ("announcement_type", &news),
            ],
        )
        .await;
    let detail = location(&created).trim_end_matches("?saved=1").to_string();
    let update = format!("{detail}/update");

    let rejected = h
        .hx_post(
            &update,
            &[
                ("title", ""),
                ("content", "Body"),
                ("announcement_type", &news),
            ],
        )
        .await;
    assert_eq!(rejected.status(), StatusCode::OK, "htmx swaps only 2xx");
    assert!(rejected.headers().get("HX-Redirect").is_none());
    let html = body_string(rejected).await;
    assert!(!html.contains("<html"), "a fragment, not a page");
    assert!(html.contains("Title is required"));

    let saved = h
        .hx_post(
            &update,
            &[
                ("title", "News, edited"),
                ("content", ""),
                ("announcement_type", &news),
            ],
        )
        .await;
    let landing = header_value(&saved, "HX-Redirect");
    assert_eq!(landing, format!("{detail}?saved=updated"));
    let html = body_string(h.get(&landing).await).await;
    assert!(html.contains(
        "Announcement updated successfully. This is a DRAFT — not visible to anyone until published."
    ));
    assert!(html.contains(r#"<h1 class="text-2xl font-bold text-gray-900">News, edited</h1>"#));

    // Publishing: the header pill, the banner and the sidebar all turn
    // over together, because the browser is sent to a fresh page.
    let published = h.hx_post_urlencoded(&format!("{detail}/publish"), "").await;
    assert_eq!(published.status(), StatusCode::OK);
    let landing = header_value(&published, "HX-Redirect");
    assert_eq!(landing, format!("{detail}?saved=published"));
    let html = body_string(h.get(&landing).await).await;
    assert!(html.contains("Published — visible to members."));
    assert!(html.contains(r#"bg-green-100 text-green-800">Published</span>"#));
    assert!(html.contains("Unpublish"));
    for stale in ["DRAFT", "Draft — not visible", "Publish Now"] {
        assert!(!html.contains(stale), "stale: {stale}");
    }

    let unpublished = h
        .hx_post_urlencoded(&format!("{detail}/unpublish"), "")
        .await;
    let landing = header_value(&unpublished, "HX-Redirect");
    assert_eq!(landing, format!("{detail}?saved=unpublished"));
    let html = body_string(h.get(&landing).await).await;
    assert!(html.contains(
        "Announcement unpublished. This is a DRAFT — not visible to anyone until published."
    ));
    assert!(html.contains("Draft — not visible") && html.contains("Publish Now"));
    assert!(!html.contains(r#"text-green-800">Published</span>"#));
}

// --- HTMX controls navigate; they are not swapped into ---------------------

#[tokio::test]
async fn deleting_from_a_detail_page_sends_htmx_to_the_list() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let news = h.announcement_type("news").await;

    let created = h.post(EVENT_NEW, &event_fields(&social, &[])).await;
    let event = location(&created).trim_end_matches("?saved=1").to_string();
    let deleted = h
        .hx_post_urlencoded(&format!("{event}/delete"), "scope=this")
        .await;
    assert_eq!(deleted.status(), StatusCode::OK);
    assert_eq!(
        header_value(&deleted, "HX-Redirect"),
        "/portal/admin/events"
    );
    assert!(deleted.headers().get("location").is_none());
    assert_eq!(h.event_count().await, 0);

    let created = h
        .post(
            ANNOUNCEMENT_NEW,
            &[
                ("title", "News"),
                ("content", "Body"),
                ("announcement_type", &news),
            ],
        )
        .await;
    let announcement = location(&created).trim_end_matches("?saved=1").to_string();
    let deleted = h
        .hx_post_urlencoded(&format!("{announcement}/delete"), "")
        .await;
    assert_eq!(deleted.status(), StatusCode::OK);
    assert_eq!(
        header_value(&deleted, "HX-Redirect"),
        "/portal/admin/announcements",
    );
    assert_eq!(h.announcement_count().await, 0);
}

#[tokio::test]
async fn the_detail_page_controls_each_name_where_their_answer_goes() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let news = h.announcement_type("news").await;
    let created = h.post(EVENT_NEW, &event_fields(&social, &[])).await;
    let event = body_string(h.get(&location(&created)).await).await;
    let created = h
        .post(
            ANNOUNCEMENT_NEW,
            &[
                ("title", "News"),
                ("content", "Body"),
                ("announcement_type", &news),
            ],
        )
        .await;
    let announcement = body_string(h.get(&location(&created)).await).await;

    // An error alert from one of these lands in its own slot instead of
    // replacing the form that was posted.
    for (page, action, target) in [
        (&event, "/delete\"", "delete-result"),
        (&announcement, "/delete\"", "delete-result"),
        (&announcement, "/publish\"", "publish-result"),
    ] {
        let form = page.split(action).nth(1).expect("control present");
        let form = &form[..form.find('>').unwrap()];
        assert!(
            form.contains(&format!("hx-target=\"#{target}\"")),
            "{action}"
        );
        assert!(page.contains(&format!(r#"<div id="{target}""#)), "{target}");
    }
}

// --- Not found -------------------------------------------------------------

#[tokio::test]
async fn an_unknown_or_malformed_id_gets_a_not_found_page_in_the_layout() {
    let h = harness().await;
    for (uri, heading, back) in [
        (
            format!("/portal/admin/events/{}", Uuid::new_v4()),
            "Event not found",
            r#"<a href="/portal/admin/events""#,
        ),
        (
            "/portal/admin/events/not-a-uuid".to_string(),
            "Event not found",
            r#"<a href="/portal/admin/events""#,
        ),
        (
            format!("/portal/admin/announcements/{}", Uuid::new_v4()),
            "Announcement not found",
            r#"<a href="/portal/admin/announcements""#,
        ),
        (
            "/portal/admin/announcements/%3Cscript%3E".to_string(),
            "Announcement not found",
            r#"<a href="/portal/admin/announcements""#,
        ),
    ] {
        let resp = h.get(&uri).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
        let html = body_string(resp).await;
        assert!(html.starts_with("<!DOCTYPE html>"), "{uri}: full document");
        assert!(html.contains("<nav"), "{uri}: site layout");
        assert!(html.contains(heading), "{uri}");
        assert!(html.contains(back), "{uri}");
        assert!(!html.contains("<script>alert") && !html.contains("%3Cscript"));
    }
}

// --- A limit of 0 stored by an older version ------------------------------

#[tokio::test]
async fn an_event_with_a_stored_limit_of_zero_can_still_be_edited() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let created = h.post(EVENT_NEW, &event_fields(&social, &[])).await;
    let detail = location(&created).trim_end_matches("?saved=1").to_string();
    let update = format!("{detail}/update");
    sqlx::query("UPDATE events SET max_attendees = 0")
        .execute(&h.state.service_context.db_pool)
        .await
        .unwrap();

    // The field must not make the browser refuse to submit the form.
    let html = body_string(h.get(&detail).await).await;
    let field = html.split(r#"name="max_attendees""#).nth(1).unwrap();
    let field = &field[..field.find('>').unwrap()];
    assert!(
        field.contains(r#"value="0""#) && field.contains(r#"min="0""#),
        "{field}"
    );
    assert!(html.contains("This limit was saved by an older version and lets nobody register."));

    // Leaving the stored 0 alone no longer blocks an unrelated edit...
    let renamed = h
        .hx_post(
            &update,
            &event_fields(&social, &[("max_attendees", "0"), ("title", "Renamed")]),
        )
        .await;
    assert!(renamed.headers().get("HX-Redirect").is_some());
    let event = only_event(&h).await;
    assert_eq!(
        (event.title.as_str(), event.max_attendees),
        ("Renamed", Some(0))
    );

    // ...a different value below 1 is still refused...
    let negative = h
        .hx_post(&update, &event_fields(&social, &[("max_attendees", "-3")]))
        .await;
    assert!(body_string(negative)
        .await
        .contains("Max attendees must be 1 or more"));

    // ...and once it is fixed, 0 cannot be entered again.
    let fixed = h
        .hx_post(&update, &event_fields(&social, &[("max_attendees", "25")]))
        .await;
    assert!(fixed.headers().get("HX-Redirect").is_some());
    let html = body_string(h.get(&detail).await).await;
    assert!(html.contains(r#"min="1""#) && !html.contains("saved by an older version"));
    let zero = h
        .hx_post(&update, &event_fields(&social, &[("max_attendees", "0")]))
        .await;
    assert!(body_string(zero)
        .await
        .contains("Max attendees must be 1 or more"));
    assert_eq!(only_event(&h).await.max_attendees, Some(25));
}

// --- The stored row matches what the series form asked for ----------------

#[tokio::test]
async fn a_created_class_stores_its_pass_settings() {
    let h = harness().await;
    let social = h.event_type("social").await;
    // Occurrences are only materialized about a year ahead, so the class
    // has to start soon rather than at the far-future date used above.
    let in_days = |days| chrono::Utc::now() + chrono::Duration::days(days);
    let start = in_days(30).format("%Y-%m-%dT18:30").to_string();
    let until = in_days(90).format("%Y-%m-%dT00:00").to_string();
    let resp = h
        .post(
            EVENT_NEW,
            &event_fields(
                &social,
                &[
                    ("start_time", &start),
                    ("end_time", ""),
                    ("visibility", "Public"),
                    ("repeat_kind", "weekly"),
                    ("repeat_weekdays", "tue"),
                    ("repeat_until", &until),
                    ("series_member_price", "40"),
                    ("series_guest_price", "55"),
                    ("series_capacity", "20"),
                    ("series_guest_registration_enabled", "true"),
                ],
            ),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(
        location(&resp).ends_with("?saved=1"),
        "{:?}",
        h.drafts(FormDraftKind::Event).await,
    );

    let row = sqlx::query(
        "SELECT member_price_cents, guest_price_cents, guest_registration_enabled, \
         max_enrollments FROM event_series",
    )
    .fetch_one(&h.state.service_context.db_pool)
    .await
    .expect("one series");
    assert_eq!(row.get::<i64, _>("member_price_cents"), 4000);
    assert_eq!(row.get::<i64, _>("guest_price_cents"), 5500);
    assert!(row.get::<bool, _>("guest_registration_enabled"));
    assert_eq!(row.get::<Option<i64>, _>("max_enrollments"), Some(20));
}

#[tokio::test]
async fn a_series_sessions_visibility_is_shown_but_cannot_be_changed() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let pool = &h.state.service_context.db_pool;
    let visibilities = || async {
        sqlx::query_as::<_, (String, String)>(
            "SELECT title, visibility FROM events ORDER BY start_time",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    };

    // Sessions are only created inside the coming year, so the series
    // is dated from today rather than from the fixture's 2099.
    let first = chrono::Utc::now() + chrono::Duration::days(2);
    let start = first.format("%Y-%m-%dT18:30").to_string();
    let end = first.format("%Y-%m-%dT20:00").to_string();
    let until = (first + chrono::Duration::weeks(6))
        .format("%Y-%m-%dT00:00")
        .to_string();
    let weekday = first.format("%a").to_string().to_lowercase();
    let series = [
        ("visibility", "Public"),
        ("start_time", start.as_str()),
        ("end_time", end.as_str()),
        ("repeat_kind", "weekly"),
        ("repeat_weekdays", weekday.as_str()),
        ("repeat_until", until.as_str()),
    ];
    let created = h.post(EVENT_NEW, &event_fields(&social, &series)).await;
    assert_eq!(created.status(), StatusCode::SEE_OTHER);
    let detail = location(&created).split('?').next().unwrap().to_string();
    let sessions = visibilities().await;
    assert!(sessions.len() > 2, "{sessions:?}");

    let html = body_string(h.get(&detail).await).await;
    assert!(html.contains("<select disabled"));
    assert!(html.contains("Cannot be changed on a recurring event."));
    assert!(!html.contains(r#"name="visibility""#));

    // What the page submits: every field but the disabled one.
    let dated = |overrides: &[(&'static str, &'static str)]| {
        let mut fields = event_fields(
            &social,
            &[("start_time", start.as_str()), ("end_time", end.as_str())],
        );
        for (name, value) in overrides {
            match fields.iter_mut().find(|(field, _)| field == name) {
                Some(field) => field.1 = value,
                None => fields.push((name, value)),
            }
        }
        fields
    };
    let without_visibility = |overrides: &[(&'static str, &'static str)]| {
        let mut fields = dated(overrides);
        fields.retain(|(name, _)| *name != "visibility");
        fields
    };
    let update = format!("{detail}/update");

    let saved = h
        .hx_post(&update, &without_visibility(&[("title", "Renamed once")]))
        .await;
    assert!(saved.headers().get("HX-Redirect").is_some());
    let sessions = visibilities().await;
    assert_eq!(
        sessions.iter().filter(|(t, _)| t == "Renamed once").count(),
        1
    );
    assert!(sessions.iter().all(|(_, v)| v == "Public"), "{sessions:?}");

    let saved = h
        .hx_post(
            &update,
            &without_visibility(&[
                ("title", "Renamed onward"),
                ("edit_scope", "this_and_future"),
            ]),
        )
        .await;
    assert!(saved.headers().get("HX-Redirect").is_some());
    let sessions = visibilities().await;
    assert!(
        sessions.iter().all(|(t, _)| t == "Renamed onward"),
        "{sessions:?}"
    );
    assert!(sessions.iter().all(|(_, v)| v == "Public"), "{sessions:?}");

    // A request that names another visibility is refused whole.
    for scope in ["this", "this_and_future"] {
        let refused = h
            .hx_post(
                &update,
                &dated(&[
                    ("title", "Hidden"),
                    ("visibility", "AdminOnly"),
                    ("edit_scope", scope),
                ]),
            )
            .await;
        assert!(refused.headers().get("HX-Redirect").is_none(), "{scope}");
        assert!(
            body_string(refused)
                .await
                .contains("Visibility cannot be changed on a recurring event"),
            "{scope}"
        );
        let sessions = visibilities().await;
        assert!(
            sessions
                .iter()
                .all(|(t, v)| t == "Renamed onward" && v == "Public"),
            "{scope}: {sessions:?}"
        );
    }
}

#[tokio::test]
async fn a_one_off_events_visibility_is_still_editable() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let created = h.post(EVENT_NEW, &event_fields(&social, &[])).await;
    let detail = location(&created).trim_end_matches("?saved=1").to_string();

    let html = body_string(h.get(&detail).await).await;
    assert!(html.contains(r#"<select name="visibility""#));
    assert!(!html.contains("Cannot be changed on a recurring event"));

    let saved = h
        .hx_post(
            &format!("{detail}/update"),
            &event_fields(&social, &[("visibility", "Public")]),
        )
        .await;
    assert!(saved.headers().get("HX-Redirect").is_some());
    assert_eq!(
        only_event(&h).await.visibility,
        coterie::domain::EventVisibility::Public
    );
}
