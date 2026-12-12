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

// ---------------------------------------------------------------------
// A5 + I12
// ---------------------------------------------------------------------

mod member_budget {
    use coterie::api::state::{CredentialLimiter, StepUpFactor};
    use std::net::IpAddr;
    use std::time::Duration;
    use uuid::Uuid;

    fn limiter() -> CredentialLimiter {
        CredentialLimiter::new(5, 20, Duration::from_secs(15 * 60))
    }

    fn ip() -> IpAddr {
        IpAddr::from([203, 0, 113, 7])
    }

    #[test]
    fn five_failures_close_that_members_budget_for_that_factor_only() {
        let limiter = limiter();
        let (member, other) = (Uuid::new_v4(), Uuid::new_v4());
        for _ in 0..5 {
            assert!(limiter.check_member(ip(), member, StepUpFactor::SecondFactor, "test"));
            limiter.record_member_failure(member, StepUpFactor::SecondFactor);
        }
        assert!(!limiter.check_member(ip(), member, StepUpFactor::SecondFactor, "test"));
        assert!(limiter.check_member(ip(), member, StepUpFactor::Password, "test"));
        assert!(limiter.check_member(ip(), other, StepUpFactor::SecondFactor, "test"));
    }

    #[test]
    fn the_member_budget_and_the_typed_identifier_budget_do_not_touch() {
        let limiter = limiter();
        let member = Uuid::new_v4();
        for _ in 0..5 {
            limiter.record_member_failure(member, StepUpFactor::SecondFactor);
        }
        // Not reachable by typing the id as a login identifier, and not
        // counted against the address.
        assert!(limiter.check(ip(), &member.to_string(), "test"));

        for _ in 0..5 {
            limiter.record_failure(ip(), &member.to_string());
        }
        assert!(limiter.check_member(ip(), member, StepUpFactor::Password, "test"));
    }

    #[test]
    fn the_member_budget_refills_when_the_window_passes() {
        let limiter = CredentialLimiter::new(1, 20, Duration::from_millis(30));
        let member = Uuid::new_v4();
        limiter.record_member_failure(member, StepUpFactor::Password);
        assert!(!limiter.check_member(ip(), member, StepUpFactor::Password, "test"));
        std::thread::sleep(Duration::from_millis(60));
        assert!(limiter.check_member(ip(), member, StepUpFactor::Password, "test"));
    }
}

// ---------------------------------------------------------------------
// A9
// ---------------------------------------------------------------------

mod session_secret {
    use coterie::config::{AuthConfig, SessionSecretStrength};

    fn strength(secret: &str) -> SessionSecretStrength {
        AuthConfig {
            session_secret: secret.to_string(),
            session_duration_hours: 24,
            totp_issuer: "Coterie".to_string(),
        }
        .session_secret_strength()
    }

    /// The value assigned to the secret in a shipped example file.
    fn shipped_value(file: &str, key: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
        let text = std::fs::read_to_string(&path).expect("read example file");
        text.lines()
            .find_map(|line| line.trim().strip_prefix(key))
            .unwrap_or_else(|| panic!("{file} sets no {key}"))
            .trim_matches(|c: char| c == '"' || c.is_whitespace())
            .to_string()
    }

    #[test]
    fn every_shipped_example_value_is_refused() {
        for (file, key) in [
            (".env.example", "COTERIE__AUTH__SESSION_SECRET="),
            ("deploy/.env.staging", "COTERIE__AUTH__SESSION_SECRET="),
            ("config.toml", "session_secret ="),
        ] {
            let value = shipped_value(file, key);
            assert_eq!(
                strength(&value),
                SessionSecretStrength::Placeholder,
                "{file} ships {value:?}; the server must refuse to start on it"
            );
        }
        assert_eq!(
            strength("  Replace-With-A-Long-Random-String\n"),
            SessionSecretStrength::Placeholder
        );
    }

    #[test]
    fn a_short_secret_is_flagged_and_a_generated_one_is_not() {
        assert_eq!(
            strength("deadbeef"),
            SessionSecretStrength::Short { bytes: 8 }
        );
        assert_eq!(
            strength(&"a".repeat(31)),
            SessionSecretStrength::Short { bytes: 31 }
        );
        // `openssl rand -hex 32`
        assert_eq!(
            strength("9f2c4e1ab07d5c3388e6f0a1b2c3d4e5f60718293a4b5c6d7e8f901a2b3c4d5e"),
            SessionSecretStrength::Ok
        );
    }
}

// ---------------------------------------------------------------------
// I6
// ---------------------------------------------------------------------

mod pruning {
    use super::{fresh_pool, member};
    use chrono::{Duration, Utc};
    use coterie::auth::{email_tokens, PendingLoginService};
    use sqlx::SqlitePool;

    async fn rows(pool: &SqlitePool, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn tokens_are_pruned_once_well_past_expiry_and_not_before() {
        let pool = fresh_pool().await;
        let member_id = member(&pool).await;

        // Per table: one live, one just expired, one long expired.
        for ttl in [Duration::hours(1), Duration::hours(-1), Duration::days(-8)] {
            email_tokens::create_verification_token(&pool, member_id, ttl)
                .await
                .unwrap();
            email_tokens::create_password_reset_token(&pool, member_id, ttl)
                .await
                .unwrap();
        }

        assert_eq!(
            email_tokens::prune_expired_tokens(&pool).await.unwrap(),
            (1, 1, 0)
        );
        assert_eq!(rows(&pool, "password_reset_tokens").await, 2);
        assert_eq!(rows(&pool, "email_verification_tokens").await, 2);
        assert_eq!(
            email_tokens::prune_expired_tokens(&pool).await.unwrap(),
            (0, 0, 0)
        );
    }

    #[tokio::test]
    async fn expired_pending_logins_are_removed() {
        let pool = fresh_pool().await;
        let member_id = member(&pool).await;
        let service = PendingLoginService::new(pool.clone());
        let live = service.create(member_id, false, "someone").await.unwrap();
        service.create(member_id, false, "someone").await.unwrap();
        sqlx::query(
            "UPDATE pending_logins SET expires_at = ? \
             WHERE id = (SELECT MAX(id) FROM pending_logins)",
        )
        .bind((Utc::now() - Duration::minutes(1)).naive_utc())
        .execute(&pool)
        .await
        .unwrap();

        assert_eq!(service.cleanup_expired().await.unwrap(), 1);
        assert_eq!(rows(&pool, "pending_logins").await, 1);
        let _ = live;
    }

    #[test]
    fn the_hourly_task_prunes_pending_logins_and_tokens() {
        let main_rs = include_str!("../src/main.rs");
        let hourly = &main_rs[main_rs
            .find("Spawn background cleanup task (runs hourly)")
            .expect("hourly cleanup task")..];
        let hourly = &hourly[..hourly.find("Spawn daily").expect("next task")];
        for call in [
            "cleanup_expired_sessions()",
            "pending_login_service.cleanup_expired()",
            "email_tokens::prune_expired_tokens(",
        ] {
            assert!(hourly.contains(call), "the hourly task must call {call}");
        }
    }
}
