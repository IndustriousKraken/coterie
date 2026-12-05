//! Companion to `auth_hardening_test.rs`: the same hardening pass,
//! tested at the library surface it added rather than over HTTP.
//!
//! Run with: cargo test --features test-utils --test auth_hardening_api_test

use coterie::{
    domain::{validate_username, CreateMemberRequest},
    repository::{MemberRepository, SqliteMemberRepository},
};
use sqlx::SqlitePool;
use uuid::Uuid;

mod common;
use common::fresh_pool;

async fn member(pool: &SqlitePool) -> Uuid {
    SqliteMemberRepository::new(pool.clone())
        .create(CreateMemberRequest {
            email: format!("u-{}@example.com", Uuid::new_v4()),
            username: format!("u_{}", Uuid::new_v4().simple()),
            full_name: "Test User".to_string(),
            password: "Correct-Horse-9-Battery".to_string(),
            membership_type_id: None,
            ..Default::default()
        })
        .await
        .expect("create member")
        .id
}

// ---------------------------------------------------------------------
// A2
// ---------------------------------------------------------------------

#[test]
fn usernames_are_letters_digits_dot_underscore_hyphen() {
    for ok in ["alice", "Alice.B", "a_b-c.9", &"x".repeat(100)] {
        assert!(validate_username(ok).is_ok(), "{ok:?}");
    }
    for bad in [
        "",
        "alice@example.com",
        "@",
        "al ice",
        "al/ice",
        "älice",
        &"x".repeat(101),
    ] {
        assert!(validate_username(bad).is_err(), "{bad:?}");
    }
}

#[tokio::test]
async fn usernames_containing_an_at_sign_are_counted_for_the_startup_warning() {
    let pool = fresh_pool().await;
    let repo = SqliteMemberRepository::new(pool.clone());
    let legacy = member(&pool).await;
    member(&pool).await;
    assert_eq!(repo.count_usernames_containing_at().await.unwrap(), 0);

    sqlx::query("UPDATE members SET username = 'old@style' WHERE id = ?")
        .bind(legacy.to_string())
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(repo.count_usernames_containing_at().await.unwrap(), 1);
}

// ---------------------------------------------------------------------
// A4
// ---------------------------------------------------------------------

#[test]
fn the_default_log_filter_is_info_level() {
    use tracing_subscriber::{filter::LevelFilter, EnvFilter, Layer, Registry};
    let filter = EnvFilter::new(coterie::util::request_log::DEFAULT_LOG_FILTER);
    assert_eq!(
        <EnvFilter as Layer<Registry>>::max_level_hint(&filter),
        Some(LevelFilter::INFO)
    );
}
