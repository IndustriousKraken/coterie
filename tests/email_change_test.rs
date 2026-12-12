//! Changing the email address on an account.
//!
//! A member's own change waits for them to open a link mailed to the new
//! address, in their own session, and press Confirm. An administrator's
//! change takes effect at once and leaves the new address to be verified.
//! Either way the old address is told and Stripe's copy follows.
//!
//! Run with: cargo test --features test-utils --test email_change_test

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::{
    body::{to_bytes, Body},
    http::{header, Request, StatusCode},
    Router,
};
use coterie::{
    api::state::AppState,
    auth::email_tokens,
    domain::{CreateMemberRequest, Member, MemberStatus, UpdateMemberRequest},
    email::{EmailMessage, EmailSender},
    error::Result as CoterieResult,
    payments::{
        fake_gateway::{FakeCall, FakeStripeGateway},
        gateway::StripeGateway,
        StripeClient,
    },
    repository::{SqliteMemberRepository, SqlitePaymentRepository},
};
use sqlx::SqlitePool;
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{build_app_state_with_email_sender, fresh_pool, merged_router};

const PASSWORD: &str = "Corr3ctHorseBattery";
const OLD_EMAIL: &str = "ada@oldjob.example";
const NEW_EMAIL: &str = "ada@newjob.example";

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
            app: coterie::web::create_web_routes(state.clone()),
            state,
            mailbox,
        }
    }

    /// An Active member with a verified address, and a session for them.
    async fn member(&self, email: &str, username: &str, is_admin: bool) -> (Member, String) {
        let repo = &self.state.service_context.member_repo;
        let member = repo
            .create(CreateMemberRequest {
                email: email.to_string(),
                username: username.to_string(),
                full_name: "Ada Lovelace".to_string(),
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
        repo.mark_email_verified(member.id).await.expect("verify");
        if is_admin {
            repo.set_admin(member.id, true).await.expect("set admin");
        }
        let member = self.reload(member.id).await;
        let (_, token) = self
            .state
            .service_context
            .auth_service
            .create_session(member.id, 24)
            .await
            .expect("create session");
        (member, token)
    }

    async fn reload(&self, id: Uuid) -> Member {
        self.state
            .service_context
            .member_repo
            .find_by_id(id)
            .await
            .unwrap()
            .expect("member exists")
    }

    async fn get(&self, uri: &str, session: Option<&str>) -> (StatusCode, String) {
        let mut request = Request::builder().uri(uri);
        if let Some(session) = session {
            request = request.header(header::COOKIE, format!("session={session}"));
        }
        self.send(&self.app, request.body(Body::empty()).unwrap())
            .await
    }

    async fn post(&self, uri: &str, session: &str, form: &[(&str, &str)]) -> (StatusCode, String) {
        self.post_to(&self.app, uri, session, form).await
    }

    async fn post_to(
        &self,
        app: &Router,
        uri: &str,
        session: &str,
        form: &[(&str, &str)],
    ) -> (StatusCode, String) {
        let body = serde_urlencoded::to_string(form).unwrap();
        let request = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::COOKIE, format!("session={session}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        self.send(app, request).await
    }

    async fn send(&self, app: &Router, request: Request<Body>) -> (StatusCode, String) {
        let resp = app.clone().oneshot(request).await.unwrap();
        let status = resp.status();
        let header = |name: &str| {
            resp.headers()
                .get(name)
                .map(|v| v.to_str().unwrap().to_string())
        };
        // An HTMX answer that sends the browser elsewhere has no body:
        // what the member sees is the toast, so that stands in for it.
        let redirected = header("HX-Redirect").map(|to| {
            format!(
                "redirect to {to} with {}",
                header("X-Toast").unwrap_or_default()
            )
        });
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (
            status,
            redirected.unwrap_or_else(|| String::from_utf8_lossy(&bytes).into_owned()),
        )
    }

    async fn request_change(&self, session: &str, new_email: &str) -> (StatusCode, String) {
        self.post(
            "/portal/profile/email",
            session,
            &[
                ("csrf_token", "x"),
                ("new_email", new_email),
                ("current_password", PASSWORD),
            ],
        )
        .await
    }

    async fn confirm(&self, session: &str, token: &str) -> (StatusCode, String) {
        self.post(
            "/portal/profile/email/confirm",
            session,
            &[("csrf_token", "x"), ("token", token)],
        )
        .await
    }

    /// Everything mailed so far, once the background queue has drained.
    async fn mail(&self) -> Vec<EmailMessage> {
        self.state.service_context.integration_manager.flush().await;
        self.mailbox.0.lock().unwrap().clone()
    }

    async fn mail_to(&self, address: &str) -> Vec<EmailMessage> {
        self.mail()
            .await
            .into_iter()
            .filter(|m| m.to == address)
            .collect()
    }

    /// The token in the confirmation link last mailed to `address`.
    async fn mailed_token(&self, address: &str, marker: &str) -> String {
        let mail = self.mail_to(address).await;
        let body = &mail.last().expect("a message to the address").text_body;
        let start = body.find(marker).expect("link in the message") + marker.len();
        body[start..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect()
    }

    async fn audit_rows(&self, action: &str, member_id: Uuid) -> Vec<(Option<String>, String)> {
        sqlx::query_as(
            "SELECT actor_id, COALESCE(old_value, '') || ' -> ' || COALESCE(new_value, '') \
             FROM audit_logs WHERE action = ? AND entity_id = ?",
        )
        .bind(action)
        .bind(member_id.to_string())
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn admin_update(
        &self,
        session: &str,
        member: &Member,
        email: Option<&str>,
        full_name: &str,
    ) -> String {
        let type_id = member.membership_type_id.to_string();
        let mut form = vec![
            ("csrf_token", "x"),
            ("full_name", full_name),
            ("membership_type_id", type_id.as_str()),
            ("notes", ""),
        ];
        // `member` is the member as the admin's page showed them.
        if let Some(email) = email {
            form.push(("email", email));
            form.push(("email_was", member.email.as_str()));
        }
        let (status, body) = self
            .post(
                &format!("/portal/admin/members/{}/update", member.id),
                session,
                &form,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
}

const PROFILE_LINK: &str = "/portal/profile?email_change=";
const VERIFY_LINK: &str = "/verify?token=";

// ---------------------------------------------------------------------
// A member's own change
// ---------------------------------------------------------------------

#[tokio::test]
async fn a_request_mails_the_new_address_and_changes_nothing() {
    let h = Harness::new().await;
    let (member, session) = h.member(OLD_EMAIL, "ada", false).await;

    let (status, body) = h.request_change(&session, NEW_EMAIL).await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("redirect to /portal/profile with {\"message\":\"Confirmation link sent."),
        "{body}"
    );
    let mail = h.mail().await;
    assert_eq!(mail.len(), 1, "one message, to the new address");
    assert_eq!(mail[0].to, NEW_EMAIL);
    for part in [&mail[0].html_body, &mail[0].text_body] {
        assert!(part.contains(PROFILE_LINK), "{part}");
        assert!(part.contains("You asked to change"), "{part}");
    }
    assert_eq!(h.reload(member.id).await.email, OLD_EMAIL);
    assert_eq!(
        h.audit_rows("request_email_change", member.id).await,
        vec![(
            Some(member.id.to_string()),
            format!("{OLD_EMAIL} -> {NEW_EMAIL}")
        )]
    );
}

#[tokio::test]
async fn a_request_needs_the_current_password() {
    let h = Harness::new().await;
    let (member, session) = h.member(OLD_EMAIL, "ada", false).await;

    let (status, body) = h
        .post(
            "/portal/profile/email",
            &session,
            &[
                ("csrf_token", "x"),
                ("new_email", NEW_EMAIL),
                ("current_password", "not-the-password"),
            ],
        )
        .await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Current password is incorrect"), "{body}");
    assert!(h.mail().await.is_empty());
    assert!(h
        .audit_rows("request_email_change", member.id)
        .await
        .is_empty());
    let (_, page) = h.get("/portal/profile", Some(&session)).await;
    assert!(!page.contains("Waiting for you to open the link"));
}

#[tokio::test]
async fn opening_the_link_asks_and_confirming_makes_the_change() {
    let h = Harness::new().await;
    let (member, session) = h.member(OLD_EMAIL, "ada", false).await;
    let reset =
        email_tokens::create_password_reset_token(&h.pool, member.id, chrono::Duration::hours(1))
            .await
            .unwrap();
    h.request_change(&session, NEW_EMAIL).await;
    let token = h.mailed_token(NEW_EMAIL, PROFILE_LINK).await;

    // A mail scanner or a preview fetching the link changes nothing,
    // however often.
    for _ in 0..2 {
        let (status, page) = h
            .get(&format!("{PROFILE_LINK}{token}"), Some(&session))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            page.contains(
                "Change your email address from ada@oldjob.example to ada@newjob.example?"
            ),
            "the page asks"
        );
        assert!(page.contains("Confirm New Email Address"));
    }
    assert_eq!(h.reload(member.id).await.email, OLD_EMAIL);

    let (status, body) = h.confirm(&session, &token).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("Your email address has been changed"),
        "{body}"
    );

    let changed = h.reload(member.id).await;
    assert_eq!(changed.email, NEW_EMAIL);
    assert!(
        changed.email_verified(),
        "the link proved the address is theirs"
    );
    assert_eq!(
        h.audit_rows("change_email", member.id).await,
        vec![(
            Some(member.id.to_string()),
            format!("{OLD_EMAIL} -> {NEW_EMAIL}")
        )]
    );

    let notice = h.mail_to(OLD_EMAIL).await;
    assert_eq!(notice.len(), 1, "the old address is told");
    assert!(
        notice[0].subject.contains("was changed"),
        "{}",
        notice[0].subject
    );
    for part in [&notice[0].text_body, &notice[0].html_body] {
        assert!(
            !part.contains(NEW_EMAIL),
            "whoever reads the old mailbox now is not told the new address"
        );
        assert!(
            !part.contains("admin@example.com"),
            "the placeholder contact address is not offered as where to turn"
        );
        assert!(part.contains("contact an administrator"), "{part}");
    }
    assert!(!notice[0].html_body.contains("by an administrator"));

    assert!(
        email_tokens::consume_password_reset_token(&h.pool, &reset.token)
            .await
            .unwrap()
            .is_none(),
        "a reset link mailed to the old address no longer works"
    );

    let (_, again) = h.confirm(&session, &token).await;
    assert!(again.contains("has already been used"), "{again}");
    let (_, page) = h
        .get(&format!("{PROFILE_LINK}{token}"), Some(&session))
        .await;
    assert!(page.contains("This email confirmation link is invalid"));
}

#[tokio::test]
async fn the_link_opens_the_sign_in_page_for_someone_not_signed_in() {
    let h = Harness::new().await;
    let (member, session) = h.member(OLD_EMAIL, "ada", false).await;
    h.request_change(&session, NEW_EMAIL).await;
    let token = h.mailed_token(NEW_EMAIL, PROFILE_LINK).await;

    let resp = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("{PROFILE_LINK}{token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert!(resp.status().is_redirection());
    let location = resp.headers()[header::LOCATION].to_str().unwrap();
    assert!(location.starts_with("/login?redirect="), "{location}");
    assert_eq!(h.reload(member.id).await.email, OLD_EMAIL);
}

#[tokio::test]
async fn a_link_is_no_use_in_another_members_session() {
    let h = Harness::new().await;
    let (ada, ada_session) = h.member(OLD_EMAIL, "ada", false).await;
    let (grace, grace_session) = h.member("grace@example.com", "grace", false).await;
    h.request_change(&ada_session, NEW_EMAIL).await;
    let token = h.mailed_token(NEW_EMAIL, PROFILE_LINK).await;

    let (_, page) = h
        .get(&format!("{PROFILE_LINK}{token}"), Some(&grace_session))
        .await;
    assert!(page.contains("This email confirmation link is invalid"));
    assert!(!page.contains(NEW_EMAIL), "nor does it say what it was for");

    let (_, body) = h.confirm(&grace_session, &token).await;
    assert!(body.contains("has not changed"), "{body}");
    assert_eq!(h.reload(grace.id).await.email, "grace@example.com");
    assert_eq!(h.reload(ada.id).await.email, OLD_EMAIL);

    // And Ada's link still works for Ada.
    let (_, body) = h.confirm(&ada_session, &token).await;
    assert!(
        body.contains("Your email address has been changed"),
        "{body}"
    );
}

#[tokio::test]
async fn an_address_another_member_holds_is_answered_as_a_free_one_is() {
    let h = Harness::new().await;
    let (ada, session) = h.member(OLD_EMAIL, "ada", false).await;
    h.member("grace@example.com", "grace", false).await;

    let (free_status, free_body) = h.request_change(&session, "free@example.com").await;
    let (taken_status, taken_body) = h.request_change(&session, "Grace@Example.com").await;

    assert_eq!(taken_status, free_status);
    assert_eq!(
        taken_body.replace("Grace@Example.com", "<address>"),
        free_body.replace("free@example.com", "<address>"),
    );
    assert!(
        h.mail_to("Grace@Example.com").await.is_empty()
            && h.mail_to("grace@example.com").await.is_empty(),
        "the member who holds the address is not mailed a link to someone else's account"
    );
    let (_, page) = h.get("/portal/profile", Some(&session)).await;
    assert!(
        page.contains("Waiting for you to open the link we sent to Grace@Example.com"),
        "and the profile reads as it would for a free address"
    );
    assert_eq!(h.reload(ada.id).await.email, OLD_EMAIL);
}

#[tokio::test]
async fn an_unusable_address_is_refused() {
    let h = Harness::new().await;
    let (_, session) = h.member(OLD_EMAIL, "ada", false).await;

    for bad in [
        "",
        "not-an-address",
        "two words@example.com",
        "a@b\u{7}.example",
    ] {
        let (_, body) = h.request_change(&session, bad).await;
        assert!(
            body.contains("Enter a valid email address"),
            "{bad:?}: {body}"
        );
    }
    let (_, body) = h.request_change(&session, "ADA@oldjob.example").await;
    assert!(
        body.contains("That is already your email address"),
        "{body}"
    );
    assert!(h.mail().await.is_empty());
}

#[tokio::test]
async fn a_later_request_retires_the_earlier_link() {
    let h = Harness::new().await;
    let (member, session) = h.member(OLD_EMAIL, "ada", false).await;
    h.request_change(&session, "first@example.com").await;
    let first = h.mailed_token("first@example.com", PROFILE_LINK).await;
    h.request_change(&session, NEW_EMAIL).await;
    let second = h.mailed_token(NEW_EMAIL, PROFILE_LINK).await;

    let (_, body) = h.confirm(&session, &first).await;
    assert!(body.contains("has not changed"), "{body}");
    assert_eq!(h.reload(member.id).await.email, OLD_EMAIL);

    let (_, body) = h.confirm(&session, &second).await;
    assert!(
        body.contains("Your email address has been changed"),
        "{body}"
    );
}

#[tokio::test]
async fn a_link_stops_working_after_a_day_or_once_the_address_is_taken() {
    let h = Harness::new().await;
    let (member, session) = h.member(OLD_EMAIL, "ada", false).await;

    h.request_change(&session, "late@example.com").await;
    let expired = h.mailed_token("late@example.com", PROFILE_LINK).await;
    sqlx::query("UPDATE email_change_requests SET expires_at = datetime('now', '-1 minute')")
        .execute(&h.pool)
        .await
        .unwrap();
    let (_, body) = h.confirm(&session, &expired).await;
    assert!(body.contains("has not changed"), "{body}");

    h.request_change(&session, NEW_EMAIL).await;
    let token = h.mailed_token(NEW_EMAIL, PROFILE_LINK).await;
    h.member(NEW_EMAIL, "newcomer", false).await;
    let (_, body) = h.confirm(&session, &token).await;
    assert!(
        body.contains("That address can no longer be used"),
        "{body}"
    );
    assert_eq!(h.reload(member.id).await.email, OLD_EMAIL);
}

#[tokio::test]
async fn requests_are_capped_per_member_and_links_per_address() {
    let h = Harness::new().await;
    let (_, ada) = h.member(OLD_EMAIL, "ada", false).await;
    let (_, grace) = h.member("grace@example.com", "grace", false).await;

    for n in 0..3 {
        let (_, body) = h.request_change(&ada, "target@example.com").await;
        assert!(
            body.contains("Confirmation link sent"),
            "request {n}: {body}"
        );
    }
    let (_, body) = h.request_change(&grace, "target@example.com").await;
    assert!(
        body.contains("Confirmation link sent"),
        "the answer does not say the address has had its share: {body}"
    );
    assert_eq!(
        h.mail_to("target@example.com").await.len(),
        3,
        "one address is mailed three links an hour, whoever asks"
    );

    for n in 3..5 {
        let (_, body) = h
            .request_change(&ada, &format!("other{n}@example.com"))
            .await;
        assert!(
            body.contains("Confirmation link sent"),
            "request {n}: {body}"
        );
    }
    let (_, body) = h.request_change(&ada, "sixth@example.com").await;
    assert!(body.contains("Too many requests"), "{body}");
    assert!(h.mail_to("sixth@example.com").await.is_empty());
}

#[tokio::test]
async fn both_posts_need_a_csrf_token() {
    let h = Harness::new().await;
    let (member, session) = h.member(OLD_EMAIL, "ada", false).await;
    let app = merged_router(h.state.clone());

    for (uri, form) in [
        (
            "/portal/profile/email",
            vec![("new_email", NEW_EMAIL), ("current_password", PASSWORD)],
        ),
        ("/portal/profile/email/confirm", vec![("token", "anything")]),
    ] {
        let (status, _) = h.post_to(&app, uri, &session, &form).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
    }
    assert!(h.mail().await.is_empty());
    assert_eq!(h.reload(member.id).await.email, OLD_EMAIL);
}

// ---------------------------------------------------------------------
// An administrator's change
// ---------------------------------------------------------------------

#[tokio::test]
async fn an_admin_change_takes_effect_and_the_new_address_is_left_to_verify() {
    let h = Harness::new().await;
    let (admin, admin_session) = h.member("admin@example.com", "admin", true).await;
    let (member, _) = h.member(OLD_EMAIL, "ada", false).await;
    let reset =
        email_tokens::create_password_reset_token(&h.pool, member.id, chrono::Duration::hours(1))
            .await
            .unwrap();

    let body = h
        .admin_update(&admin_session, &member, Some(NEW_EMAIL), "Ada Lovelace")
        .await;

    assert!(
        body.contains("A verification link was sent to the new email address"),
        "{body}"
    );
    assert!(
        body.contains(r#"data-load-action="reload""#),
        "the page reloads, so its Verified badge is not left stale"
    );
    let changed = h.reload(member.id).await;
    assert_eq!(changed.email, NEW_EMAIL);
    assert!(
        !changed.email_verified(),
        "nobody has shown they read mail there"
    );
    assert_eq!(
        h.audit_rows("change_email", member.id).await,
        vec![(
            Some(admin.id.to_string()),
            format!("{OLD_EMAIL} -> {NEW_EMAIL}")
        )]
    );
    assert!(
        email_tokens::consume_password_reset_token(&h.pool, &reset.token)
            .await
            .unwrap()
            .is_none(),
        "a reset link mailed to the old address no longer works"
    );

    let notice = h.mail_to(OLD_EMAIL).await;
    assert_eq!(notice.len(), 1);
    assert!(notice[0].html_body.contains("by an administrator."));
    assert!(!notice[0].text_body.contains(NEW_EMAIL));

    let to_new = h.mail_to(NEW_EMAIL).await;
    assert_eq!(to_new.len(), 1);
    assert!(to_new[0].text_body.contains("An administrator changed"));
    let token = h.mailed_token(NEW_EMAIL, VERIFY_LINK).await;
    let (status, page) = h.get(&format!("{VERIFY_LINK}{token}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains("Your email address has been verified."),
        "{page}"
    );
    assert!(
        !page.contains("will review your account"),
        "an established member is not awaiting approval"
    );
    assert!(h.reload(member.id).await.email_verified());
}

#[tokio::test]
async fn an_admin_cannot_move_a_member_onto_another_members_address() {
    let h = Harness::new().await;
    let (_, admin_session) = h.member("admin@example.com", "admin", true).await;
    let (member, _) = h.member(OLD_EMAIL, "ada", false).await;
    h.member("grace@example.com", "grace", false).await;

    let body = h
        .admin_update(
            &admin_session,
            &member,
            Some("GRACE@example.com"),
            "Renamed",
        )
        .await;

    assert!(body.contains("already in use"), "{body}");
    let unchanged = h.reload(member.id).await;
    assert_eq!(unchanged.email, OLD_EMAIL);
    assert_eq!(
        unchanged.full_name, "Ada Lovelace",
        "the rest of the form is not saved either"
    );
    assert!(unchanged.email_verified());
    assert!(h.mail().await.is_empty());

    let body = h
        .admin_update(&admin_session, &member, Some("not an address"), "Renamed")
        .await;
    assert!(body.contains("Enter a valid email address"), "{body}");
    assert_eq!(h.reload(member.id).await.full_name, "Ada Lovelace");
}

#[tokio::test]
async fn saving_the_form_without_touching_the_address_sends_nothing() {
    let h = Harness::new().await;
    let (_, admin_session) = h.member("admin@example.com", "admin", true).await;
    let (member, _) = h.member(OLD_EMAIL, "ada", false).await;

    for email in [Some(OLD_EMAIL), None] {
        let body = h
            .admin_update(&admin_session, &member, email, "Ada King")
            .await;
        assert!(body.contains("Member updated successfully!"), "{body}");
    }
    let saved = h.reload(member.id).await;
    assert_eq!(saved.full_name, "Ada King");
    assert_eq!(saved.email, OLD_EMAIL);
    assert!(saved.email_verified());

    // A change of letter case alone is the same mailbox.
    h.admin_update(
        &admin_session,
        &member,
        Some("Ada@OldJob.example"),
        "Ada King",
    )
    .await;
    let recased = h.reload(member.id).await;
    assert_eq!(recased.email, "Ada@OldJob.example");
    assert!(recased.email_verified());

    assert!(h.mail().await.is_empty());
    assert_eq!(h.audit_rows("change_email", member.id).await.len(), 1);
}

/// An admin's page can be older than the address: the member confirmed
/// their own change, or another admin saved, while it was open.
#[tokio::test]
async fn a_stale_admin_page_cannot_put_an_old_address_back() {
    let h = Harness::new().await;
    let (_, admin_session) = h.member("admin@example.com", "admin", true).await;
    let (as_shown, session) = h.member(OLD_EMAIL, "ada", false).await;
    h.request_change(&session, NEW_EMAIL).await;
    let token = h.mailed_token(NEW_EMAIL, PROFILE_LINK).await;
    h.confirm(&session, &token).await;
    let mail_before = h.mail().await.len();

    // Saving something else from the stale page leaves the address alone.
    let body = h
        .admin_update(&admin_session, &as_shown, Some(OLD_EMAIL), "Ada King")
        .await;
    assert!(body.contains("Member updated successfully!"), "{body}");
    let saved = h.reload(as_shown.id).await;
    assert_eq!(saved.full_name, "Ada King");
    assert_eq!(saved.email, NEW_EMAIL);
    assert!(saved.email_verified());

    // Editing the address on the stale page is refused, and says why.
    let body = h
        .admin_update(
            &admin_session,
            &as_shown,
            Some("ada@elsewhere.example"),
            "Ada Byron",
        )
        .await;
    assert!(body.contains("since this page was loaded"), "{body}");
    let saved = h.reload(as_shown.id).await;
    assert_eq!(saved.email, NEW_EMAIL);
    assert_eq!(saved.full_name, "Ada King", "nothing else was saved either");

    assert_eq!(h.mail().await.len(), mail_before, "and nobody was mailed");
    assert_eq!(h.audit_rows("change_email", as_shown.id).await.len(), 1);
}

/// Asking for a change proves the password of the time. Once the
/// password is changed, a link from before no longer counts.
#[tokio::test]
async fn a_password_change_retires_a_link_asked_for_before_it() {
    let h = Harness::new().await;
    let (member, session) = h.member(OLD_EMAIL, "ada", false).await;
    h.request_change(&session, NEW_EMAIL).await;
    let token = h.mailed_token(NEW_EMAIL, PROFILE_LINK).await;

    h.state
        .service_context
        .member_repo
        .update_password_hash(member.id, "$argon2id$replaced")
        .await
        .unwrap();

    let (_, body) = h.confirm(&session, &token).await;
    assert!(body.contains("has not changed"), "{body}");
    assert_eq!(h.reload(member.id).await.email, OLD_EMAIL);
    let (_, page) = h.get("/portal/profile", Some(&session)).await;
    assert!(!page.contains("Waiting for you to open the link"), "{page}");
}

#[tokio::test]
async fn a_member_cannot_reach_the_admin_form() {
    let h = Harness::new().await;
    let (ada, ada_session) = h.member(OLD_EMAIL, "ada", false).await;
    let (grace, _) = h.member("grace@example.com", "grace", false).await;

    let (status, _) = h
        .post(
            &format!("/portal/admin/members/{}/update", grace.id),
            &ada_session,
            &[
                ("csrf_token", "x"),
                ("full_name", "Grace"),
                ("email", "taken-over@example.com"),
                ("membership_type_id", &ada.membership_type_id.to_string()),
            ],
        )
        .await;

    assert!(status.is_redirection(), "{status}");
    assert_eq!(h.reload(grace.id).await.email, "grace@example.com");
}

// ---------------------------------------------------------------------
// Stripe's copy of the address
// ---------------------------------------------------------------------

#[tokio::test]
async fn stripes_copy_of_the_address_follows() {
    let h = Harness::new().await;
    let fake = Arc::new(FakeStripeGateway::new());
    let gateway: Arc<dyn StripeGateway> = fake.clone();
    let client = Arc::new(StripeClient::with_gateway(
        gateway,
        Arc::new(SqlitePaymentRepository::new(h.pool.clone())),
        Arc::new(SqliteMemberRepository::new(h.pool.clone())),
    ));
    h.state
        .service_context
        .stripe_handle
        .install_for_test(Some(client), None);
    let (_, admin_session) = h.member("admin@example.com", "admin", true).await;
    let (member, session) = h.member(OLD_EMAIL, "ada", false).await;
    let (no_customer, _) = h.member("grace@example.com", "grace", false).await;
    h.state
        .service_context
        .member_repo
        .set_stripe_customer_id(member.id, "cus_ada")
        .await
        .unwrap();

    h.request_change(&session, NEW_EMAIL).await;
    let token = h.mailed_token(NEW_EMAIL, PROFILE_LINK).await;
    h.confirm(&session, &token).await;
    h.admin_update(
        &admin_session,
        &no_customer,
        Some("grace@newjob.example"),
        "Grace",
    )
    .await;
    h.mail().await;

    let updates: Vec<_> = fake
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            FakeCall::UpdateCustomerEmail { customer_id, email } => Some((customer_id, email)),
            _ => None,
        })
        .collect();
    assert_eq!(
        updates,
        vec![("cus_ada".to_string(), NEW_EMAIL.to_string())],
        "the member with a Stripe customer, and only that one"
    );
}
