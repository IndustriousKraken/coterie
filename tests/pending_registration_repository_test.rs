//! The contract of `PendingRegistrationRepository`, against in-memory
//! SQLite: the per-address cap is counted with the insert, a token is
//! consumed at most once, a failed claim can put it back, and pruning
//! removes only what has expired.
//!
//! Run with: cargo test --features test-utils --test pending_registration_repository_test

use chrono::{Duration, Utc};
use coterie::{
    domain::{Event, EventType, EventVisibility, RegistrationTarget},
    repository::{
        EventRepository, NewPendingRegistration, PendingRegistrationRepository,
        SqliteEventRepository, SqlitePendingRegistrationRepository,
    },
};
use sqlx::SqlitePool;
use uuid::Uuid;

mod common;
use common::{fresh_pool, make_member};

async fn make_event(pool: &SqlitePool) -> Uuid {
    let now = Utc::now();
    SqliteEventRepository::new(pool.clone())
        .create(Event {
            id: Uuid::new_v4(),
            title: "Lockpicking 101".to_string(),
            description: String::new(),
            event_type: EventType::Workshop,
            event_type_id: None,
            visibility: EventVisibility::Public,
            start_time: now + Duration::days(7),
            end_time: None,
            timezone: "UTC".to_string(),
            location: None,
            max_attendees: None,
            rsvp_required: true,
            member_price_cents: 0,
            guest_price_cents: 0,
            guest_registration_enabled: true,
            image_url: None,
            created_by: make_member(pool).await,
            created_at: now,
            updated_at: now,
            series_id: None,
            occurrence_index: None,
        })
        .await
        .unwrap()
        .id
}

fn pending(event_id: Uuid, token_hash: &str, email: &str) -> NewPendingRegistration {
    NewPendingRegistration {
        token_hash: token_hash.to_string(),
        target: RegistrationTarget::Event(event_id),
        guest_name: "Ada Lovelace".to_string(),
        guest_email: email.to_string(),
        expires_at: Utc::now() + Duration::minutes(60),
    }
}

async fn rows(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM pending_guest_registrations")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_cap_counts_an_address_whatever_its_case_and_only_inside_the_window() {
    let pool = fresh_pool().await;
    let repo = SqlitePendingRegistrationRepository::new(pool.clone());
    let event_id = make_event(&pool).await;
    let hour_ago = Utc::now() - Duration::minutes(60);

    assert!(repo
        .create_within_cap(pending(event_id, "h1", "ada@example.com"), 2, hour_ago)
        .await
        .unwrap());
    assert!(repo
        .create_within_cap(pending(event_id, "h2", "ADA@example.com"), 2, hour_ago)
        .await
        .unwrap());
    assert!(
        !repo
            .create_within_cap(pending(event_id, "h3", "Ada@Example.com"), 2, hour_ago)
            .await
            .unwrap(),
        "the third for one address is over a cap of two"
    );
    assert_eq!(rows(&pool).await, 2, "and was not stored");

    assert!(
        repo.create_within_cap(pending(event_id, "h4", "bob@example.com"), 2, hour_ago)
            .await
            .unwrap(),
        "another address has its own count"
    );

    // Rows older than the window no longer count.
    sqlx::query(
        "UPDATE pending_guest_registrations SET created_at = datetime('now', '-2 hours') \
         WHERE token_hash = 'h1'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(repo
        .create_within_cap(pending(event_id, "h5", "ada@example.com"), 2, hour_ago)
        .await
        .unwrap());
}

#[tokio::test]
async fn a_token_is_found_until_consumed_and_consumed_only_once() {
    let pool = fresh_pool().await;
    let repo = SqlitePendingRegistrationRepository::new(pool.clone());
    let event_id = make_event(&pool).await;
    let since = Utc::now() - Duration::minutes(60);
    repo.create_within_cap(pending(event_id, "h1", "ada@example.com"), 5, since)
        .await
        .unwrap();

    let found = repo.find_live("h1").await.unwrap().expect("live");
    assert_eq!(found.target, RegistrationTarget::Event(event_id));
    assert_eq!(found.guest_name, "Ada Lovelace");
    assert_eq!(found.guest_email, "ada@example.com");
    assert!(
        repo.find_live("h1").await.unwrap().is_some(),
        "looking does not use it up"
    );
    assert!(repo.find_live("unknown").await.unwrap().is_none());

    let consumed = repo.consume("h1").await.unwrap().expect("first consume");
    assert_eq!(consumed, found);
    assert!(repo.consume("h1").await.unwrap().is_none(), "single-use");
    assert!(repo.find_live("h1").await.unwrap().is_none());

    // A claim that failed puts the token back, with its expiry unmoved.
    repo.release(consumed.id).await.unwrap();
    assert_eq!(repo.find_live("h1").await.unwrap(), Some(found));
    repo.release(Uuid::new_v4()).await.unwrap();
}

#[tokio::test]
async fn an_expired_token_is_neither_found_nor_consumed_and_is_pruned_by_cutoff() {
    let pool = fresh_pool().await;
    let repo = SqlitePendingRegistrationRepository::new(pool.clone());
    let event_id = make_event(&pool).await;
    let since = Utc::now() - Duration::minutes(60);
    for hash in ["old", "fresh"] {
        repo.create_within_cap(pending(event_id, hash, "ada@example.com"), 5, since)
            .await
            .unwrap();
    }
    sqlx::query(
        "UPDATE pending_guest_registrations SET expires_at = datetime('now', '-2 days') \
         WHERE token_hash = 'old'",
    )
    .execute(&pool)
    .await
    .unwrap();

    assert!(repo.find_live("old").await.unwrap().is_none());
    assert!(repo.consume("old").await.unwrap().is_none());

    let day_ago = Utc::now() - Duration::hours(24);
    assert_eq!(repo.delete_expired_before(day_ago).await.unwrap(), 1);
    assert_eq!(repo.delete_expired_before(day_ago).await.unwrap(), 0);
    assert!(repo.find_live("fresh").await.unwrap().is_some());
}

#[tokio::test]
async fn a_pending_registration_goes_when_its_event_is_deleted() {
    let pool = fresh_pool().await;
    let repo = SqlitePendingRegistrationRepository::new(pool.clone());
    let event_id = make_event(&pool).await;
    let since = Utc::now() - Duration::minutes(60);
    repo.create_within_cap(pending(event_id, "h1", "ada@example.com"), 5, since)
        .await
        .unwrap();

    sqlx::query("DELETE FROM events WHERE id = ?")
        .bind(event_id.to_string())
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(rows(&pool).await, 0);
}
