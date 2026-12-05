//! `FormDraftRepository` against a real (in-memory) SQLite database:
//! the contract documented on the trait, plus what the schema itself
//! guarantees.
//!
//! Run: cargo test --test form_draft_repository_test

use coterie::{
    domain::{FormDraftContent, FormDraftCounts, FormDraftKind},
    repository::{FormDraftRepository, SqliteFormDraftRepository},
};
use sqlx::SqlitePool;
use uuid::Uuid;

mod common;
use common::{fresh_pool, make_member};

fn content(title: &str, image_url: Option<&str>, errors: &[&str]) -> FormDraftContent {
    FormDraftContent {
        form_json: format!(r#"{{"title":"{title}"}}"#),
        image_url: image_url.map(str::to_string),
        errors: errors.iter().map(|e| e.to_string()).collect(),
    }
}

async fn setup() -> (SqlitePool, SqliteFormDraftRepository, Uuid) {
    let pool = fresh_pool().await;
    let member = make_member(&pool).await;
    (pool.clone(), SqliteFormDraftRepository::new(pool), member)
}

#[tokio::test]
async fn a_created_draft_reads_back_with_its_author_and_problems() {
    let (_pool, repo, member) = setup().await;
    let created = repo
        .create(
            FormDraftKind::Event,
            member,
            content(
                "Picnic",
                Some("uploads/a.png"),
                &["Title is required", "It's \"late\""],
            ),
        )
        .await
        .unwrap();

    let found = repo
        .find(FormDraftKind::Event, created.id)
        .await
        .unwrap()
        .expect("found");
    assert_eq!(found.kind, FormDraftKind::Event);
    assert_eq!(found.created_by, Some(member));
    assert_eq!(found.created_by_name.as_deref(), Some("Test User"));
    assert_eq!(found.form_json, r#"{"title":"Picnic"}"#);
    assert_eq!(found.image_url.as_deref(), Some("uploads/a.png"));
    assert_eq!(found.errors, ["Title is required", "It's \"late\""]);
    assert_eq!(found.created_at, found.updated_at);
}

#[tokio::test]
async fn lookups_are_scoped_by_kind() {
    let (_pool, repo, member) = setup().await;
    let event = repo
        .create(FormDraftKind::Event, member, content("E", None, &[]))
        .await
        .unwrap();
    let announcement = repo
        .create(FormDraftKind::Announcement, member, content("A", None, &[]))
        .await
        .unwrap();

    let other = FormDraftKind::Announcement;
    assert!(repo.find(other, event.id).await.unwrap().is_none());
    assert!(repo
        .update(other, event.id, content("X", None, &[]))
        .await
        .unwrap()
        .is_none());
    assert!(repo.delete(other, event.id).await.unwrap().is_none());
    assert!(repo
        .find(FormDraftKind::Event, event.id)
        .await
        .unwrap()
        .is_some());

    let events = repo.list(FormDraftKind::Event).await.unwrap();
    assert_eq!(events.iter().map(|d| d.id).collect::<Vec<_>>(), [event.id]);
    let announcements = repo.list(other).await.unwrap();
    assert_eq!(
        announcements.iter().map(|d| d.id).collect::<Vec<_>>(),
        [announcement.id],
    );
    assert_eq!(
        repo.counts().await.unwrap(),
        FormDraftCounts {
            events: 1,
            announcements: 1,
        },
    );
}

#[tokio::test]
async fn counts_are_zero_without_drafts() {
    let (_pool, repo, _member) = setup().await;
    assert_eq!(repo.counts().await.unwrap(), FormDraftCounts::default());
    assert!(repo.list(FormDraftKind::Event).await.unwrap().is_empty());
}

#[tokio::test]
async fn update_replaces_the_content_in_place_and_bumps_the_draft_up_the_list() {
    let (pool, repo, member) = setup().await;
    let older = repo
        .create(
            FormDraftKind::Event,
            member,
            content("Older", Some("uploads/a.png"), &["x"]),
        )
        .await
        .unwrap();
    let newer = repo
        .create(FormDraftKind::Event, member, content("Newer", None, &[]))
        .await
        .unwrap();
    // Creation times can tie at the clock's resolution; make the order
    // under test unambiguous.
    sqlx::query("UPDATE admin_form_drafts SET updated_at = '2000-01-01 00:00:00' WHERE id = ?")
        .bind(older.id.to_string())
        .execute(&pool)
        .await
        .unwrap();
    let listed = repo.list(FormDraftKind::Event).await.unwrap();
    assert_eq!(
        listed.iter().map(|d| d.id).collect::<Vec<_>>(),
        [newer.id, older.id]
    );

    let updated = repo
        .update(FormDraftKind::Event, older.id, content("Edited", None, &[]))
        .await
        .unwrap()
        .expect("still there");
    assert_eq!(updated.id, older.id);
    assert_eq!(updated.form_json, r#"{"title":"Edited"}"#);
    assert!(updated.image_url.is_none() && updated.errors.is_empty());
    assert_eq!(
        updated.created_by,
        Some(member),
        "authorship is not rewritten"
    );
    assert!(updated.updated_at > newer.updated_at);

    let listed = repo.list(FormDraftKind::Event).await.unwrap();
    assert_eq!(
        listed.iter().map(|d| d.id).collect::<Vec<_>>(),
        [older.id, newer.id]
    );
    assert_eq!(listed.len(), 2, "an update never inserts");
}

#[tokio::test]
async fn updating_a_draft_that_is_gone_writes_nothing() {
    let (_pool, repo, _member) = setup().await;
    let updated = repo
        .update(
            FormDraftKind::Event,
            Uuid::new_v4(),
            content("Ghost", None, &[]),
        )
        .await
        .unwrap();
    assert!(updated.is_none());
    assert_eq!(repo.counts().await.unwrap().total(), 0);
}

#[tokio::test]
async fn delete_hands_back_the_row_once_and_is_idempotent() {
    let (_pool, repo, member) = setup().await;
    let draft = repo
        .create(
            FormDraftKind::Event,
            member,
            content("Doomed", Some("uploads/a.png"), &[]),
        )
        .await
        .unwrap();

    let deleted = repo
        .delete(FormDraftKind::Event, draft.id)
        .await
        .unwrap()
        .expect("the row that was removed");
    assert_eq!(deleted.id, draft.id);
    assert_eq!(deleted.image_url.as_deref(), Some("uploads/a.png"));

    assert!(repo
        .delete(FormDraftKind::Event, draft.id)
        .await
        .unwrap()
        .is_none());
    assert!(repo
        .find(FormDraftKind::Event, draft.id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn a_draft_outlives_the_member_who_started_it() {
    let (pool, repo, member) = setup().await;
    let draft = repo
        .create(
            FormDraftKind::Announcement,
            member,
            content("Orphan", Some("uploads/a.png"), &[]),
        )
        .await
        .unwrap();

    sqlx::query("DELETE FROM members WHERE id = ?")
        .bind(member.to_string())
        .execute(&pool)
        .await
        .expect("delete member");

    let found = repo
        .find(FormDraftKind::Announcement, draft.id)
        .await
        .unwrap()
        .expect("the draft and its image reference survive");
    assert!(found.created_by.is_none() && found.created_by_name.is_none());
    assert_eq!(found.image_url.as_deref(), Some("uploads/a.png"));
}

#[tokio::test]
async fn unreadable_stored_values_do_not_fail_the_read() {
    let (pool, repo, member) = setup().await;
    let draft = repo
        .create(
            FormDraftKind::Event,
            member,
            content("Fine", None, &["one"]),
        )
        .await
        .unwrap();
    sqlx::query("UPDATE admin_form_drafts SET form_json = '{broken', errors_json = 'nope'")
        .execute(&pool)
        .await
        .unwrap();

    let found = repo
        .find(FormDraftKind::Event, draft.id)
        .await
        .unwrap()
        .expect("found");
    assert_eq!(found.form_json, "{broken", "handed back as stored");
    assert!(found.errors.is_empty());
    assert_eq!(repo.list(FormDraftKind::Event).await.unwrap().len(), 1);
}

#[tokio::test]
async fn the_schema_refuses_a_kind_it_does_not_know() {
    let (pool, _repo, _member) = setup().await;
    let result = sqlx::query(
        "INSERT INTO admin_form_drafts (id, kind, form_json) VALUES ('x', 'member', '{}')",
    )
    .execute(&pool)
    .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn an_image_is_in_use_only_when_a_saved_item_points_at_it() {
    let (pool, repo, member) = setup().await;
    repo.create(
        FormDraftKind::Event,
        member,
        content("Draft", Some("uploads/draft.png"), &[]),
    )
    .await
    .unwrap();
    assert!(
        !repo.image_in_use("uploads/draft.png").await.unwrap(),
        "another draft holding a path does not make it a saved item's",
    );
    assert!(!repo.image_in_use("uploads/nowhere.png").await.unwrap());

    sqlx::query(
        "INSERT INTO events (id, title, description, event_type, visibility, start_time, \
         image_url, created_by) \
         VALUES ('e1', 'Real', '', 'Meeting', 'MembersOnly', '2099-01-01 00:00:00', \
         'uploads/event.png', ?)",
    )
    .bind(member.to_string())
    .execute(&pool)
    .await
    .expect("insert event");
    sqlx::query(
        "INSERT INTO announcements (id, title, content, announcement_type, image_url, created_by) \
         VALUES ('a1', 'Real', '', 'News', 'uploads/announcement.png', ?)",
    )
    .bind(member.to_string())
    .execute(&pool)
    .await
    .expect("insert announcement");

    assert!(repo.image_in_use("uploads/event.png").await.unwrap());
    assert!(repo.image_in_use("uploads/announcement.png").await.unwrap());
    assert!(!repo.image_in_use("uploads/draft.png").await.unwrap());
}
