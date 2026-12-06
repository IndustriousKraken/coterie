//! `POST /public/signup` does not say whether an email address already
//! has an account.
//!
//! A registered address gets the status and body a new one gets, and no
//! member id. What tells the two apart is the mail: a new address is sent
//! its verification link, a registered one a notice that someone tried
//! to sign up with it. A taken username is still reported, by the same
//! rule whatever the email.
//!
//! Run with: cargo test --features test-utils --test signup_enumeration_test

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::{
    body::{to_bytes, Body},
    http::{header, Request, StatusCode},
    Router,
};
use coterie::{
    api::state::AppState,
    domain::{CreateMemberRequest, MemberStatus, UpdateMemberRequest},
    email::{EmailMessage, EmailSender},
    error::Result as CoterieResult,
};
use sqlx::SqlitePool;
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{build_app_state_with_email_sender, fresh_pool, merged_router};

const PASSWORD: &str = "Corr3ctHorseBattery";
const MEMBER_EMAIL: &str = "ada@example.com";
const MEMBER_USERNAME: &str = "ada";
const MEMBER_NAME: &str = "Ada Lovelace";

#[derive(Default)]
struct Mailbox(Mutex<Vec<EmailMessage>>);

#[async_trait]
impl EmailSender for Mailbox {
    async fn send(&self, message: &EmailMessage) -> CoterieResult<()> {
        self.0.lock().unwrap().push(message.clone());
        Ok(())
    }
}

struct Harness {
    pool: SqlitePool,
    state: AppState,
    app: Router,
    mailbox: Arc<Mailbox>,
}

impl Harness {
    async fn new() -> Self {
        let pool = fresh_pool().await;
        let mailbox = Arc::new(Mailbox::default());
        let state = build_app_state_with_email_sender(pool.clone(), None, mailbox.clone()).await;
        state
            .admin_exists_observed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Self {
            pool,
            app: merged_router(state.clone()),
            state,
            mailbox,
        }
    }

    /// An established account: Active, as an approved member is.
    async fn member(&self, email: &str, username: &str, full_name: &str) -> Uuid {
        let repo = &self.state.service_context.member_repo;
        let member = repo
            .create(CreateMemberRequest {
                email: email.to_string(),
                username: username.to_string(),
                full_name: full_name.to_string(),
                password: PASSWORD.to_string(),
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
        member.id
    }

    async fn signup(&self, email: &str, username: &str) -> (StatusCode, String) {
        self.signup_as(email, username, "Mallory Typed This", "An0therPassw0rd!")
            .await
    }

    async fn signup_as(
        &self,
        email: &str,
        username: &str,
        full_name: &str,
        password: &str,
    ) -> (StatusCode, String) {
        let body = serde_json::json!({
            "email": email,
            "username": username,
            "full_name": full_name,
            "password": password,
        });
        let resp = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/public/signup")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Everything mailed so far, once the background queue has drained.
    async fn mail(&self) -> Vec<EmailMessage> {
        self.state.service_context.integration_manager.flush().await;
        self.mailbox.0.lock().unwrap().clone()
    }

    async fn member_count(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM members")
            .fetch_one(&self.pool)
            .await
            .expect("count members")
    }
}

#[tokio::test]
async fn a_registered_email_is_answered_exactly_as_a_new_one() {
    let h = Harness::new().await;
    h.member(MEMBER_EMAIL, MEMBER_USERNAME, MEMBER_NAME).await;

    let (new_status, new_body) = h.signup("grace@example.com", "grace").await;
    let (taken_status, taken_body) = h.signup(MEMBER_EMAIL, "someone_new").await;

    assert_eq!(new_status, StatusCode::CREATED, "{new_body}");
    assert_eq!(taken_status, new_status, "{taken_body}");
    assert_eq!(taken_body, new_body, "the two bodies are byte-identical");

    let json: serde_json::Value = serde_json::from_str(&taken_body).unwrap();
    assert!(
        json.get("member_id").is_none(),
        "an id would tell the two apart: {json}"
    );
    assert_eq!(json["status"], "Pending");
    assert!(json.get("checkout_url").is_none());
}

#[tokio::test]
async fn a_case_variant_of_a_registered_email_is_answered_the_same_way() {
    let h = Harness::new().await;
    h.member(MEMBER_EMAIL, MEMBER_USERNAME, MEMBER_NAME).await;

    let (status, _) = h.signup("ADA@Example.com", "someone_new").await;

    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(h.member_count().await, 1, "and no second account");
}

#[tokio::test]
async fn a_registered_address_gets_a_notice_and_the_account_is_untouched() {
    let h = Harness::new().await;
    let member_id = h.member(MEMBER_EMAIL, MEMBER_USERNAME, MEMBER_NAME).await;
    let before: (String, String, String) =
        sqlx::query_as("SELECT username, full_name, password_hash FROM members WHERE id = ?")
            .bind(member_id.to_string())
            .fetch_one(&h.pool)
            .await
            .unwrap();

    let (status, _) = h.signup(MEMBER_EMAIL, "someone_new").await;
    assert_eq!(status, StatusCode::CREATED);

    let mail = h.mail().await;
    assert_eq!(mail.len(), 1, "one message: the notice");
    let notice = &mail[0];
    assert_eq!(notice.to, MEMBER_EMAIL);
    assert!(
        notice.subject.contains("tried to sign up"),
        "{}",
        notice.subject
    );
    for body in [&notice.html_body, &notice.text_body] {
        assert!(body.contains("http://127.0.0.1/login"), "sign-in link");
        assert!(
            body.contains("http://127.0.0.1/forgot-password"),
            "password-reset link"
        );
        assert!(
            body.contains(MEMBER_NAME),
            "addressed to the account holder"
        );
        assert!(
            !body.contains("Mallory") && !body.contains("someone_new"),
            "nothing the caller typed is mailed to the member"
        );
        assert!(!body.contains("/verify?token="), "no verification link");
    }

    assert_eq!(h.member_count().await, 1, "no account was created");
    let after: (String, String, String) =
        sqlx::query_as("SELECT username, full_name, password_hash FROM members WHERE id = ?")
            .bind(member_id.to_string())
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!(after, before, "the existing account is unchanged");
    let tokens: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM email_verification_tokens")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(tokens, 0, "and no verification token was issued for it");
}

#[tokio::test]
async fn the_notice_is_sent_once_an_hour_however_often_it_is_caused() {
    let h = Harness::new().await;
    h.member(MEMBER_EMAIL, MEMBER_USERNAME, MEMBER_NAME).await;

    let mut answers = Vec::new();
    for attempt in 0..4 {
        answers.push(h.signup(MEMBER_EMAIL, &format!("someone_{attempt}")).await);
    }

    assert!(
        answers.iter().all(|answer| *answer == answers[0]),
        "the answer does not change when the notice is withheld: {answers:?}"
    );
    assert_eq!(answers[0].0, StatusCode::CREATED);
    assert_eq!(h.mail().await.len(), 1);
}

#[tokio::test]
async fn a_new_signup_is_mailed_its_verification_link() {
    let h = Harness::new().await;

    let (status, _) = h.signup("grace@example.com", "grace").await;
    assert_eq!(status, StatusCode::CREATED);

    let mail = h.mail().await;
    assert_eq!(mail.len(), 1);
    assert_eq!(mail[0].to, "grace@example.com");
    assert!(mail[0].text_body.contains("http://127.0.0.1/verify?token="));
    assert_eq!(h.member_count().await, 1);
}

/// The username rule is the same whatever the email, so a caller who
/// knows a taken username learns nothing about an email by pairing them.
#[tokio::test]
async fn a_taken_username_is_refused_alike_for_a_new_and_a_registered_email() {
    let h = Harness::new().await;
    h.member(MEMBER_EMAIL, MEMBER_USERNAME, MEMBER_NAME).await;
    h.member("grace@example.com", "grace", "Grace Hopper").await;

    let new_email = h.signup("nobody@example.com", MEMBER_USERNAME).await;
    let other_members_email = h.signup("grace@example.com", MEMBER_USERNAME).await;
    let its_own_email = h.signup(MEMBER_EMAIL, MEMBER_USERNAME).await;

    assert_eq!(new_email.0, StatusCode::CONFLICT, "{}", new_email.1);
    assert_eq!(other_members_email, new_email);
    assert_eq!(its_own_email, new_email);
    assert_eq!(h.member_count().await, 2);
}

/// Submitting the same signup twice must not say whether the first one
/// created the account or found one already there.
#[tokio::test]
async fn a_signup_sent_twice_is_answered_the_same_both_times() {
    let h = Harness::new().await;
    h.member(MEMBER_EMAIL, MEMBER_USERNAME, MEMBER_NAME).await;

    let first_new = h.signup("grace@example.com", "grace").await;
    let second_new = h
        .signup_as("grace@example.com", "grace", "Grace", "ADifferentPassw0rd!")
        .await;
    let first_registered = h.signup(MEMBER_EMAIL, "someone_new").await;
    let second_registered = h.signup(MEMBER_EMAIL, "someone_new").await;

    assert_eq!(first_new.0, StatusCode::CREATED);
    assert_eq!(second_new, first_new);
    assert_eq!(first_registered, first_new);
    assert_eq!(second_registered, first_new);
    assert_eq!(h.member_count().await, 2, "the member, and grace once");
}

/// Reusing a username in a second signup must not say whether the first
/// signup's email was new (it took the username) or registered (it did not).
#[tokio::test]
async fn reusing_a_username_does_not_reveal_whether_the_first_email_was_registered() {
    let h = Harness::new().await;
    h.member(MEMBER_EMAIL, MEMBER_USERNAME, MEMBER_NAME).await;

    let registered_first = h.signup(MEMBER_EMAIL, "probe_one").await;
    let registered_probe = h.signup("mallory1@example.com", "probe_one").await;

    let new_first = h.signup("fresh@example.com", "probe_two").await;
    let new_probe = h.signup("mallory2@example.com", "probe_two").await;

    assert_eq!(registered_first.0, StatusCode::CREATED);
    assert_eq!(registered_first, new_first);
    assert_eq!(new_probe.0, StatusCode::CONFLICT, "{}", new_probe.1);
    assert_eq!(registered_probe, new_probe);

    // The registered address asking again, with the same or another
    // username, is still answered as a new signup would be.
    assert_eq!(h.signup(MEMBER_EMAIL, "probe_one").await, registered_first);
    assert_eq!(
        h.signup(MEMBER_EMAIL, "probe_three").await,
        registered_first
    );
}
