//! Incomplete drafts of the admin "new event" / "new announcement"
//! forms, through the full app (CSRF layer included).
//!
//! A draft is the admin's unsaved work and nothing else: it is not an
//! event or an announcement, nobody but admins can see it, and it is
//! impossible to lose track of — every page that leads to one says so.

use axum::http::{header, StatusCode};
use coterie::domain::{FormDraft, FormDraftKind};
use sqlx::Row;
use uuid::Uuid;

#[path = "common/admin_forms.rs"]
mod admin_forms;
mod common;
use admin_forms::*;

const EVENTS: &str = "/portal/admin/events";
const ANNOUNCEMENTS: &str = "/portal/admin/announcements";

fn draft_url(draft: &FormDraft) -> String {
    let list = match draft.kind {
        FormDraftKind::Event => EVENTS,
        FormDraftKind::Announcement => ANNOUNCEMENTS,
    };
    format!("{list}/drafts/{}", draft.id)
}

/// An event draft with one problem: a negative member price.
async fn failed_event_draft(h: &Harness, overrides: &[(&str, &str)]) -> FormDraft {
    let social = h.event_type("social").await;
    let mut fields = event_fields(&social, &[("member_price", "-5")]);
    fields.extend_from_slice(overrides);
    let before = h.drafts(FormDraftKind::Event).await.len();
    let resp = h.post(EVENT_NEW, &fields).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let drafts = h.drafts(FormDraftKind::Event).await;
    assert_eq!(drafts.len(), before + 1);
    let draft = drafts
        .into_iter()
        .find(|draft| location(&resp).ends_with(&draft.id.to_string()))
        .expect("redirected to the new draft");
    assert_eq!(location(&resp), draft_url(&draft));
    draft
}

async fn audit_actions(h: &Harness, draft_id: Uuid) -> Vec<(String, String, String)> {
    sqlx::query(
        "SELECT action, actor_id, new_value FROM audit_logs \
         WHERE entity_type = 'form_draft' AND entity_id = ? ORDER BY rowid",
    )
    .bind(draft_id.to_string())
    .fetch_all(&h.state.service_context.db_pool)
    .await
    .expect("read audit log")
    .into_iter()
    .map(|row| (row.get("action"), row.get("actor_id"), row.get("new_value")))
    .collect()
}

// --- Resubmitting a draft --------------------------------------------------

#[tokio::test]
async fn fixing_a_draft_and_resubmitting_creates_the_event_and_removes_the_draft() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let draft = failed_event_draft(&h, &[]).await;

    let resp = h
        .post(
            &draft_url(&draft),
            &event_fields(&social, &[("member_price", "5"), ("title", "Fixed")]),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let landing = location(&resp);
    assert!(landing.starts_with("/portal/admin/events/") && landing.ends_with("?saved=1"));
    assert!(!landing.contains("/drafts/"), "{landing}");

    let events = h
        .state
        .service_context
        .event_repo
        .list(100, 0)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].title, "Fixed");
    assert_eq!(events[0].member_price_cents, 500);
    assert!(landing.contains(&events[0].id.to_string()));
    assert!(
        h.drafts(FormDraftKind::Event).await.is_empty(),
        "draft gone"
    );

    let html = body_string(h.get(&landing).await).await;
    assert!(html.contains("Saved. Visible to members only"));
    assert!(!html.contains("ncomplete draft"));

    // The draft's old address is a proper "not found", not an error.
    let gone = h.get(&draft_url(&draft)).await;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    let gone = body_string(gone).await;
    assert!(gone.contains("Incomplete draft not found") && gone.contains("<nav"));

    let actions = audit_actions(&h, draft.id).await;
    let admin = h.admin.member_id.to_string();
    assert_eq!(
        actions,
        [
            (
                "save_form_draft".to_string(),
                admin.clone(),
                "event".to_string()
            ),
            (
                "promote_form_draft".to_string(),
                admin,
                format!("event:{}", events[0].id),
            ),
        ],
    );
}

#[tokio::test]
async fn a_still_invalid_resubmission_updates_the_same_draft() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let draft = failed_event_draft(&h, &[]).await;

    let resp = h
        .post(
            &draft_url(&draft),
            &event_fields(
                &social,
                &[("member_price", "5"), ("title", ""), ("location", "Annex")],
            ),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&resp), draft_url(&draft), "back to the same draft");

    let drafts = h.drafts(FormDraftKind::Event).await;
    assert_eq!(drafts.len(), 1, "never a second draft");
    assert_eq!(drafts[0].id, draft.id);
    assert_eq!(drafts[0].errors, ["Title is required"], "problems replaced");
    assert_eq!(h.event_count().await, 0);

    let html = body_string(h.get(&draft_url(&draft)).await).await;
    assert!(html.contains("<li>Title is required</li>"));
    assert!(
        !html.contains("Price can&#x27;t be negative"),
        "the fixed one is gone"
    );
    assert!(html.contains(r#"value="Annex""#) && html.contains(r#"value="5""#));

    let actions: Vec<_> = audit_actions(&h, draft.id)
        .await
        .into_iter()
        .map(|(action, ..)| action)
        .collect();
    assert_eq!(actions, ["save_form_draft", "update_form_draft"]);
}

#[tokio::test]
async fn an_announcement_draft_is_fixed_and_published_the_same_way() {
    let h = harness().await;
    let news = h.announcement_type("news").await;
    let resp = h
        .post(
            ANNOUNCEMENT_NEW,
            &[
                ("title", "Quarterly results"),
                ("content", ""),
                ("announcement_type", &news),
            ],
        )
        .await;
    let draft_url = location(&resp);
    assert!(draft_url.starts_with("/portal/admin/announcements/drafts/"));
    assert_eq!(h.announcement_count().await, 0);

    // Still invalid: same draft.
    let again = h
        .post(
            &draft_url,
            &[
                ("title", ""),
                ("content", "Now with a body"),
                ("announcement_type", &news),
            ],
        )
        .await;
    assert_eq!(location(&again), draft_url);
    assert_eq!(h.drafts(FormDraftKind::Announcement).await.len(), 1);

    let fixed = h
        .post(
            &draft_url,
            &[
                ("title", "Quarterly results"),
                ("content", "Now with a body"),
                ("announcement_type", &news),
                ("publish_now", "true"),
            ],
        )
        .await;
    assert_eq!(fixed.status(), StatusCode::SEE_OTHER);
    let landing = location(&fixed);
    assert!(landing.ends_with("?saved=1") && !landing.contains("/drafts/"));
    assert_eq!(h.announcement_count().await, 1);
    assert!(h.drafts(FormDraftKind::Announcement).await.is_empty());
    let html = body_string(h.get(&landing).await).await;
    assert!(html.contains("Published — visible to members."));
}

#[tokio::test]
async fn a_draft_deleted_meanwhile_does_not_take_a_resubmission_with_it() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let draft = failed_event_draft(&h, &[]).await;
    let url = draft_url(&draft);
    let deleted = h.hx_post_urlencoded(&format!("{url}/delete"), "").await;
    assert_eq!(header_value(&deleted, "HX-Redirect"), EVENTS);

    // Still invalid: the work is kept under a new draft.
    let resp = h.post(&url, &event_fields(&social, &[("title", "")])).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let drafts = h.drafts(FormDraftKind::Event).await;
    assert_eq!(drafts.len(), 1);
    assert_ne!(drafts[0].id, draft.id);
    assert_eq!(location(&resp), draft_url(&drafts[0]));

    // Valid: the event is created all the same.
    let resp = h.post(&url, &event_fields(&social, &[])).await;
    assert!(location(&resp).ends_with("?saved=1"));
    assert_eq!(h.event_count().await, 1);
}

// --- Saving a draft on purpose ---------------------------------------------

#[tokio::test]
async fn save_as_draft_keeps_an_unfinished_form_without_validating_it() {
    let h = harness().await;
    // Nothing here would pass validation; none of it is checked.
    let resp = h
        .post(
            EVENT_NEW,
            &[
                ("title", "Summer picnic"),
                ("start_time", ""),
                ("member_price", "-1"),
                ("event_type", ""),
                ("save_draft", "true"),
            ],
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let drafts = h.drafts(FormDraftKind::Event).await;
    assert_eq!(drafts.len(), 1);
    assert_eq!(location(&resp), draft_url(&drafts[0]));
    assert!(drafts[0].errors.is_empty(), "{:?}", drafts[0].errors);
    assert_eq!(h.event_count().await, 0);

    let html = body_string(h.get(&location(&resp)).await).await;
    assert!(html.contains("Saved as an incomplete draft — not visible to anyone."));
    assert!(html.contains("No event has been created yet."));
    assert!(html.contains("Started by Test Admin"));
    assert!(
        html.contains("Incomplete draft — not visible"),
        "header pill"
    );
    assert!(!html.contains("NOT saved as an"), "neutral, not an error");
    assert!(!html.contains("is required") && !html.contains("Price can"));
    assert!(html.contains(r#"value="Summer picnic""#) && html.contains(r#"value="-1""#));
    assert!(html.contains("Delete incomplete draft"));
}

// An upload to a draft's own URL that breaks off before any field
// changes nothing. The page must say exactly that — not "was not saved"
// above "Saved as an incomplete draft".
#[tokio::test]
async fn a_submission_that_changes_nothing_does_not_claim_the_draft_was_saved() {
    let h = harness().await;
    let resp = h
        .post(
            EVENT_NEW,
            &[("title", "Summer picnic"), ("save_draft", "true")],
        )
        .await;
    let url = location(&resp);
    let before = h.drafts(FormDraftKind::Event).await.remove(0);

    let mut body = h.form(&[], false);
    body.extend_from_slice(
        format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nHalf a ti")
            .as_bytes(),
    );
    let resp = h.post_body(&url, body).await;
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = body_string(resp).await;
    assert!(html.contains("The event was not saved."));
    assert!(
        html.contains("The incomplete draft was not changed and is still not visible to anyone.")
    );
    assert!(!html.contains("Saved as an incomplete draft"));
    assert_eq!(
        html.matches("submit again").count(),
        1,
        "one problem banner"
    );
    assert!(html.contains(r#"value="Summer picnic""#), "shown as stored");
    assert!(html.contains(&format!(r#"<form action="{url}""#)));

    let after = h.drafts(FormDraftKind::Event).await;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].form_json, before.form_json);
    assert_eq!(after[0].updated_at, before.updated_at);
}

#[tokio::test]
async fn save_as_draft_on_a_draft_page_updates_it_and_clears_old_problems() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let draft = failed_event_draft(&h, &[]).await;

    // A complete, valid form — but the admin asked to keep it as a draft.
    let resp = h
        .post(
            &draft_url(&draft),
            &event_fields(&social, &[("title", "Not yet"), ("save_draft", "true")]),
        )
        .await;
    assert_eq!(location(&resp), draft_url(&draft));
    assert_eq!(h.event_count().await, 0, "save-as-draft never creates");
    let drafts = h.drafts(FormDraftKind::Event).await;
    assert_eq!(drafts.len(), 1);
    assert!(drafts[0].errors.is_empty());

    let html = body_string(h.get(&draft_url(&draft)).await).await;
    assert!(html.contains("Saved as an incomplete draft — not visible to anyone."));
    assert!(html.contains(r#"value="Not yet""#));
}

#[tokio::test]
async fn save_as_draft_works_for_announcements_too() {
    let h = harness().await;
    let resp = h
        .post(
            ANNOUNCEMENT_NEW,
            &[
                ("title", ""),
                ("content", "Half a thought"),
                ("save_draft", "true"),
            ],
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(h.announcement_count().await, 0);
    let html = body_string(h.get(&location(&resp)).await).await;
    assert!(html.contains("Saved as an incomplete draft — not visible to anyone."));
    assert!(html.contains("No announcement has been created yet."));
    assert!(html.contains("Half a thought</textarea>"));

    let list = body_string(h.get(ANNOUNCEMENTS).await).await;
    assert!(list.contains("Untitled"));
    assert!(list.contains("None recorded"));
}

// --- A draft is not an event -----------------------------------------------

#[tokio::test]
async fn a_draft_never_appears_where_events_and_announcements_are_read() {
    let h = harness().await;
    failed_event_draft(
        &h,
        &[("title", "Zzyzx Secret Draft"), ("visibility", "Public")],
    )
    .await;
    h.post(
        ANNOUNCEMENT_NEW,
        &[
            ("title", "Zzyzx Secret Draft"),
            ("content", ""),
            ("is_public", "true"),
        ],
    )
    .await;
    assert_eq!(h.drafts(FormDraftKind::Announcement).await.len(), 1);

    assert_eq!(h.event_count().await, 0);
    assert_eq!(h.announcement_count().await, 0);
    let member = h.login("Plain Member", false).await;
    for uri in [
        "/public/events",
        "/public/announcements",
        "/public/feed/calendar",
        "/public/feed/rss",
        "/portal/events",
        "/portal/api/events/list",
        "/portal/api/events/upcoming",
        "/portal/announcements",
        "/portal/dashboard",
    ] {
        let resp = h.get_as(&member, uri).await;
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        let body = body_string(resp).await;
        assert!(!body.contains("Zzyzx"), "{uri} leaks a draft");
        assert!(!body.contains("ncomplete draft"), "{uri} mentions drafts");
    }

    // The admin's own tables of real items do not list it either: it is
    // only in the drafts section above them.
    for (list, empty) in [
        (EVENTS, "No events found"),
        (ANNOUNCEMENTS, "No announcements found"),
    ] {
        let table = body_string(h.hx_get(list).await).await;
        assert!(table.contains(empty), "{list}: {table}");
        assert!(!table.contains("Zzyzx"), "{list}");
    }
}

// --- Deleting --------------------------------------------------------------

#[tokio::test]
async fn deleting_a_draft_removes_the_row_and_its_image() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let image = unique_png();
    let mut body = h.form(&event_fields(&social, &[("member_price", "-5")]), false);
    body.extend(file_part("poster.png", &image));
    let draft_url = location(&h.post_body(EVENT_NEW, body).await);
    let draft = h.drafts(FormDraftKind::Event).await.remove(0);
    assert!(draft.image_url.is_some() && h.upload_exists(&image));

    let deleted = h
        .hx_post_urlencoded(&format!("{draft_url}/delete"), "")
        .await;
    assert_eq!(deleted.status(), StatusCode::OK);
    assert_eq!(header_value(&deleted, "HX-Redirect"), EVENTS);
    assert!(h.drafts(FormDraftKind::Event).await.is_empty(), "row gone");
    assert!(!h.upload_exists(&image), "image file gone");
    assert_eq!(h.upload_count(), 0);

    // Deleting what is already gone is the outcome that was asked for.
    let again = h
        .hx_post_urlencoded(&format!("{draft_url}/delete"), "")
        .await;
    assert_eq!(header_value(&again, "HX-Redirect"), EVENTS);

    let actions: Vec<_> = audit_actions(&h, draft.id)
        .await
        .into_iter()
        .map(|(action, ..)| action)
        .collect();
    assert_eq!(actions, ["save_form_draft", "delete_form_draft"]);
}

#[tokio::test]
async fn the_delete_controls_ask_first_and_carry_no_inline_script() {
    let h = harness().await;
    let draft = failed_event_draft(&h, &[]).await;
    let url = draft_url(&draft);

    for page in [
        body_string(h.get(&url).await).await,
        body_string(h.get(EVENTS).await).await,
    ] {
        let form = page
            .split(&format!(r#"hx-post="{url}/delete""#))
            .nth(1)
            .expect("delete control");
        let form = &form[..form.find("</form>").unwrap()];
        assert!(
            form.contains(r#"hx-confirm="Delete this incomplete draft? This cannot be undone.""#)
        );
        assert!(form.contains(r#"name="csrf_token""#));
        for handler in [" onclick=\"", " onsubmit=\"", " onchange=\""] {
            assert!(!page.contains(handler), "inline handler {handler}");
        }
    }
}

// --- The draft's image -----------------------------------------------------

#[tokio::test]
async fn a_draft_image_is_replaced_removed_and_handed_to_the_event() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let invalid = event_fields(&social, &[("member_price", "-5")]);

    let first = unique_png();
    let mut body = h.form(&invalid, false);
    body.extend(file_part("first.png", &first));
    let url = location(&h.post_body(EVENT_NEW, body).await);
    assert!(h.upload_exists(&first));

    // A resubmission without a file keeps the image the draft holds.
    h.post(&url, &invalid).await;
    assert!(h.upload_exists(&first), "kept across a resubmission");

    // A new upload replaces it, and the old file goes.
    let second = unique_png();
    let mut body = h.form(&invalid, false);
    body.extend(file_part("second.png", &second));
    h.post_body(&url, body).await;
    assert!(!h.upload_exists(&first), "replaced file deleted");
    assert!(h.upload_exists(&second));
    assert_eq!(h.drafts(FormDraftKind::Event).await.len(), 1);

    // Promotion hands the image to the event: the draft is deleted, the
    // file the event now references is not.
    let resp = h.post(&url, &event_fields(&social, &[])).await;
    assert!(location(&resp).ends_with("?saved=1"));
    let events = h
        .state
        .service_context
        .event_repo
        .list(100, 0)
        .await
        .unwrap();
    assert!(events[0].image_url.is_some(), "event has the image");
    assert!(h.drafts(FormDraftKind::Event).await.is_empty());
    assert!(h.upload_exists(&second), "a file an event references stays");
    assert_eq!(h.upload_count(), 1, "and nothing else is left behind");
}

#[tokio::test]
async fn a_draft_image_the_created_event_does_not_use_is_deleted() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let invalid = event_fields(&social, &[("member_price", "-5")]);

    // Ticking "remove" on a resubmission drops the file with the draft
    // still in place.
    let removed = unique_png();
    let mut body = h.form(&invalid, false);
    body.extend(file_part("removed.png", &removed));
    let url = location(&h.post_body(EVENT_NEW, body).await);
    let mut fields = invalid.clone();
    fields.push(("remove_image", "true"));
    h.post(&url, &fields).await;
    assert!(!h.upload_exists(&removed));
    assert!(h.drafts(FormDraftKind::Event).await[0].image_url.is_none());

    // An image held by the draft and replaced in the very submission
    // that creates the event is not left behind either.
    let held = unique_png();
    let mut body = h.form(&invalid, false);
    body.extend(file_part("held.png", &held));
    h.post_body(&url, body).await;
    let replacement = unique_png();
    let mut body = h.form(&event_fields(&social, &[]), false);
    body.extend(file_part("replacement.png", &replacement));
    let resp = h.post_body(&url, body).await;
    assert!(location(&resp).ends_with("?saved=1"));
    assert!(
        !h.upload_exists(&held),
        "the draft's unused image is deleted"
    );
    assert!(h.upload_exists(&replacement));
    assert_eq!(h.upload_count(), 1, "one event, one file");
}

// --- Stored draft content is untrusted -------------------------------------

#[tokio::test]
async fn an_unreadable_draft_shows_an_error_and_offers_delete() {
    let h = harness().await;
    let draft = failed_event_draft(&h, &[]).await;
    let url = draft_url(&draft);

    for garbage in [
        "{not json",
        "",
        r#"{"title":["<script>alert(1)</script>"]}"#,
    ] {
        sqlx::query("UPDATE admin_form_drafts SET form_json = ?, errors_json = 'also broken'")
            .bind(garbage)
            .execute(&h.state.service_context.db_pool)
            .await
            .unwrap();

        let resp = h.get(&url).await;
        assert_eq!(resp.status(), StatusCode::OK, "{garbage:?}");
        let html = body_string(resp).await;
        assert!(html.contains("This incomplete draft cannot be opened."));
        assert!(html.contains("not visible to anyone"));
        assert!(html.contains(&format!(r#"hx-post="{url}/delete""#)));
        assert!(!html.contains("<script>alert"));

        // The list still shows it, so it can be found and removed.
        let list = h.get(EVENTS).await;
        assert_eq!(list.status(), StatusCode::OK);
        let list = body_string(list).await;
        assert!(list.contains("Untitled") && list.contains(&url));
    }

    // Resubmitting over it works: the stored content is simply replaced.
    let social = h.event_type("social").await;
    let resp = h.post(&url, &event_fields(&social, &[])).await;
    assert!(location(&resp).ends_with("?saved=1"));
    assert!(h.drafts(FormDraftKind::Event).await.is_empty());
}

#[tokio::test]
async fn markup_in_a_draft_is_escaped_on_the_draft_page_and_in_the_lists() {
    let h = harness().await;
    let probe = "<script>alert('xss')</script>";
    let draft = failed_event_draft(
        &h,
        &[
            ("title", probe),
            ("description", "</textarea><script>alert('xss')</script>"),
            ("location", "\"><script>alert('xss')</script>"),
            ("max_attendees", probe),
            ("event_type", probe),
        ],
    )
    .await;
    h.post(
        ANNOUNCEMENT_NEW,
        &[
            ("title", probe),
            ("content", "</textarea><script>alert('xss')</script>"),
        ],
    )
    .await;
    let announcement_draft = h.drafts(FormDraftKind::Announcement).await.remove(0);

    for uri in [
        draft_url(&draft),
        draft_url(&announcement_draft),
        EVENTS.to_string(),
        ANNOUNCEMENTS.to_string(),
    ] {
        let html = body_string(h.get(&uri).await).await;
        assert!(!html.contains("<script>alert"), "{uri}: unescaped markup");
        assert!(
            html.contains("&lt;script&gt;alert(&#x27;xss&#x27;)&lt;/script&gt;"),
            "{uri}: the title is shown, escaped",
        );
    }
}

// --- Drafts are impossible to miss -----------------------------------------

#[tokio::test]
async fn drafts_are_listed_above_the_admin_lists() {
    let h = harness().await;
    let none = body_string(h.get(EVENTS).await).await;
    assert!(
        !none.contains("ncomplete draft"),
        "no section without drafts"
    );

    let draft = failed_event_draft(&h, &[("guest_price", "-1")]).await;
    h.post(EVENT_NEW, &[("title", "  "), ("save_draft", "true")])
        .await;

    let html = body_string(h.get(EVENTS).await).await;
    assert!(html.contains("2 incomplete drafts — not visible to anyone."));
    let (section, table) = html
        .split_once(r#"id="events-table-container""#)
        .expect("events table follows");
    assert!(
        section.contains(r#"id="incomplete-drafts""#),
        "above the table"
    );
    assert!(section.contains("Lockpicking &lt;101&gt; &amp; Friends"));
    assert!(section.contains("Untitled"));
    assert!(section.contains("Test Admin"), "who saved it");
    assert!(
        section.contains(&draft.updated_at.format("%b %d, %Y").to_string()),
        "when"
    );
    assert!(section.contains("2 to fix") && section.contains("None recorded"));
    assert!(section.contains(&format!(r#"<a href="{}""#, draft_url(&draft))));
    assert!(section.contains(&format!(r#"hx-post="{}/delete""#, draft_url(&draft))));
    assert!(!table.contains("Lockpicking"), "not among the real events");

    // An announcement draft is on the announcements list, not here.
    let announcements = body_string(h.get(ANNOUNCEMENTS).await).await;
    assert!(!announcements.contains("ncomplete draft"));
    h.post(
        ANNOUNCEMENT_NEW,
        &[("title", "Half written"), ("content", "")],
    )
    .await;
    let announcements = body_string(h.get(ANNOUNCEMENTS).await).await;
    assert!(announcements.contains("1 incomplete draft — not visible to anyone."));
    assert!(announcements.contains("Half written"));
    assert!(!announcements.contains("Lockpicking"));
}

#[tokio::test]
async fn the_dashboard_tells_admins_about_drafts_and_nobody_else() {
    let h = harness().await;
    let notice = "/portal/admin/drafts/notice";
    let loader = r#"hx-get="/portal/admin/drafts/notice""#;

    let empty = h.get(notice).await;
    assert_eq!(empty.status(), StatusCode::OK);
    assert!(body_string(empty).await.is_empty(), "nothing to say");

    failed_event_draft(&h, &[]).await;
    h.post(
        ANNOUNCEMENT_NEW,
        &[("title", "Half written"), ("content", "")],
    )
    .await;
    let html = body_string(h.get(notice).await).await;
    assert!(html.contains("2 incomplete drafts — not visible to anyone:"));
    assert!(html.contains(
        r##"<a href="/portal/admin/events#incomplete-drafts" class="underline">1 event</a>"##
    ));
    assert!(html.contains(
        r##"<a href="/portal/admin/announcements#incomplete-drafts" class="underline">1 announcement</a>"##
    ));

    failed_event_draft(&h, &[]).await;
    let html = body_string(h.get(notice).await).await;
    assert!(html.contains("3 incomplete drafts") && html.contains(">2 events</a>"));

    // Where an admin lands after login asks for the notice; a member's
    // page does not, and cannot fetch it.
    let dashboard = body_string(h.get("/portal/dashboard").await).await;
    assert!(dashboard.contains(loader));
    let member = h.login("Plain Member", false).await;
    let dashboard = body_string(h.get_as(&member, "/portal/dashboard").await).await;
    assert!(!dashboard.contains(loader));
    let refused = h.get_as(&member, notice).await;
    assert_ne!(refused.status(), StatusCode::OK);
    assert!(!body_string(refused).await.contains("incomplete draft"));
}

#[tokio::test]
async fn a_draft_is_shared_by_all_admins() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let draft = failed_event_draft(&h, &[]).await;
    let other = h.login("Second Admin", true).await;

    let list = body_string(h.get_as(&other, EVENTS).await).await;
    assert!(list.contains(&draft_url(&draft)) && list.contains("Test Admin"));
    let page = h.get_as(&other, &draft_url(&draft)).await;
    assert_eq!(page.status(), StatusCode::OK);
    assert!(body_string(page).await.contains("Started by Test Admin"));

    let resp = h
        .post_as(&other, &draft_url(&draft), &event_fields(&social, &[]))
        .await;
    assert!(location(&resp).ends_with("?saved=1"));
    assert_eq!(h.event_count().await, 1);
    assert!(h.drafts(FormDraftKind::Event).await.is_empty());
    let promoted_by = audit_actions(&h, draft.id).await.remove(1).1;
    assert_eq!(promoted_by, other.member_id.to_string());
}

// --- Access ----------------------------------------------------------------

#[tokio::test]
async fn a_member_who_is_not_an_admin_cannot_reach_any_draft_route() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let event_draft = failed_event_draft(&h, &[]).await;
    h.post(
        ANNOUNCEMENT_NEW,
        &[("title", "Half written"), ("content", "")],
    )
    .await;
    let announcement_draft = h.drafts(FormDraftKind::Announcement).await.remove(0);
    let member = h.login("Plain Member", false).await;

    for draft in [&event_draft, &announcement_draft] {
        let url = draft_url(draft);

        let page = h.get_as(&member, &url).await;
        assert_ne!(page.status(), StatusCode::OK, "GET {url}");
        let page = body_string(page).await;
        assert!(!page.contains("Lockpicking") && !page.contains("Half written"));

        // A member's own valid token does not help: the gate is the role.
        let submit = h.post_as(&member, &url, &event_fields(&social, &[])).await;
        assert!(!submit.status().is_success(), "POST {url}");
        let save = h
            .post_as(
                &member,
                &url,
                &[("title", "Hijacked"), ("save_draft", "true")],
            )
            .await;
        assert!(!save.status().is_success(), "POST {url} save_draft");
        let delete = h.hx_post_as(&member, &format!("{url}/delete"), &[]).await;
        assert!(!delete.status().is_success(), "POST {url}/delete");
        assert!(delete.headers().get("HX-Redirect").is_none());
    }
    for new_form in [EVENT_NEW, ANNOUNCEMENT_NEW] {
        let save = h
            .post_as(
                &member,
                new_form,
                &[("title", "Mine"), ("save_draft", "true")],
            )
            .await;
        assert!(!save.status().is_success(), "POST {new_form}");
    }

    assert_eq!(h.event_count().await, 0);
    assert_eq!(h.announcement_count().await, 0);
    let events = h.drafts(FormDraftKind::Event).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].form_json, event_draft.form_json, "untouched");
    assert_eq!(h.drafts(FormDraftKind::Announcement).await.len(), 1);
}

#[tokio::test]
async fn draft_posts_are_refused_without_a_csrf_token() {
    let h = harness().await;
    let draft = failed_event_draft(&h, &[]).await;
    let url = draft_url(&draft);

    // A cross-site form can ride the session cookie but cannot know the
    // token: an admin's session alone must not be enough.
    let forged = h
        .post_body(
            &url,
            multipart(&[("title", "Forged"), ("save_draft", "true")], true),
        )
        .await;
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);
    let forged = h
        .post_body(&format!("{url}/delete"), multipart(&[], true))
        .await;
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);
    let forged = h
        .post_body(
            EVENT_NEW,
            multipart(&[("title", "Forged"), ("save_draft", "true")], true),
        )
        .await;
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);

    let drafts = h.drafts(FormDraftKind::Event).await;
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].form_json, draft.form_json);
}

#[tokio::test]
async fn a_draft_id_only_resolves_under_its_own_kind_and_must_be_a_uuid() {
    let h = harness().await;
    let draft = failed_event_draft(&h, &[]).await;

    for uri in [
        format!("{ANNOUNCEMENTS}/drafts/{}", draft.id),
        format!("{EVENTS}/drafts/{}", Uuid::new_v4()),
        format!("{EVENTS}/drafts/not-a-uuid"),
        format!("{EVENTS}/drafts/%3Cscript%3Ealert(1)%3C%2Fscript%3E"),
    ] {
        let resp = h.get(&uri).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
        let html = body_string(resp).await;
        assert!(html.contains("Incomplete draft not found") && html.contains("<nav"));
        assert!(!html.contains("<script>alert(1)"));
    }

    // A malformed id is not treated as "a draft that vanished".
    let resp = h
        .post(
            &format!("{EVENTS}/drafts/not-a-uuid"),
            &[("title", "x"), ("save_draft", "true")],
        )
        .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let resp = h
        .hx_post_urlencoded(&format!("{EVENTS}/drafts/not-a-uuid/delete"), "")
        .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    // Deleting under the wrong kind removes nothing.
    h.hx_post_urlencoded(&format!("{ANNOUNCEMENTS}/drafts/{}/delete", draft.id), "")
        .await;
    assert_eq!(h.drafts(FormDraftKind::Event).await.len(), 1);
}

// --- Uploads over the limit ------------------------------------------------

#[tokio::test]
async fn an_upload_over_the_body_limit_gets_a_readable_page_and_saves_nothing() {
    let h = harness().await;
    let social = h.event_type("social").await;
    let mut body = h.form(&event_fields(&social, &[]), false);
    body.extend(file_part("huge.png", &png_of(13 * 1024 * 1024)));

    let resp = h.post_body(EVENT_NEW, body.clone()).await;
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(header_value(&resp, header::CONTENT_TYPE.as_str()).starts_with("text/html"));
    let csp = header_value(&resp, header::CONTENT_SECURITY_POLICY.as_str());
    assert!(csp.contains("default-src 'none'"), "{csp}");
    let html = body_string(resp).await;
    assert!(html.starts_with("<!DOCTYPE html>"), "a whole document");
    assert!(html.contains("Upload too large"));
    assert!(html.contains("nothing was saved"));
    assert!(html.contains("The largest image that can be attached is 10 MB."));
    assert!(html.contains("Back button"));
    assert!(html.contains("/static/style.css"));
    assert!(!html.contains("<script"), "the page needs no script");

    // The same answer on a draft's own form.
    let draft = failed_event_draft(&h, &[]).await;
    let resp = h.post_body(&draft_url(&draft), body).await;
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    assert_eq!(h.event_count().await, 0);
    let drafts = h.drafts(FormDraftKind::Event).await;
    assert_eq!(drafts.len(), 1, "the oversized post made no draft");
    assert_eq!(drafts[0].form_json, draft.form_json, "and changed none");
}
