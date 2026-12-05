//! A stored integration secret is only ever used with the destination it
//! was saved for. The UniFi connection test and the UniFi and email
//! settings saves all take a destination from the request; none of them
//! may pair a new destination with the stored password.
//!
//! Run: cargo test --features test-utils --test stored_secret_destination_test

use std::{sync::Arc, time::Duration};

use coterie::{
    auth::SecretCrypto,
    error::AppError,
    service::settings_service::{SettingsService, UpdateEmailConfig, UpdateUnifiConfig},
};
use sqlx::SqlitePool;
use uuid::Uuid;

#[path = "common/admin_forms.rs"]
mod admin_forms;
mod common;

use admin_forms::{body_string, harness};
use common::fresh_pool;

const STORED_URL: &str = "https://controller.example";

fn settings_service(pool: &SqlitePool) -> Arc<SettingsService> {
    let crypto = Arc::new(SecretCrypto::new("test-secret-please-ignore"));
    Arc::new(SettingsService::new(pool.clone(), crypto))
}

fn unifi(controller_url: &str, username: &str, password: Option<&str>) -> UpdateUnifiConfig {
    UpdateUnifiConfig {
        enabled: true,
        controller_url: controller_url.into(),
        username: username.into(),
        site_id: "default".into(),
        accept_invalid_certs: false,
        password: password.map(Into::into),
    }
}

fn email(host: &str, port: u16, username: &str, password: Option<&str>) -> UpdateEmailConfig {
    UpdateEmailConfig {
        mode: "smtp".into(),
        from_address: "club@example.com".into(),
        from_name: "Club".into(),
        smtp_host: host.into(),
        smtp_port: port,
        smtp_username: username.into(),
        smtp_password: password.map(Into::into),
    }
}

async fn with_stored_unifi(pool: &SqlitePool) -> Arc<SettingsService> {
    let svc = settings_service(pool);
    svc.update_unifi_config(unifi(STORED_URL, "svc", Some("stored-pw")), Uuid::nil())
        .await
        .unwrap();
    svc
}

async fn with_stored_email(pool: &SqlitePool) -> Arc<SettingsService> {
    let svc = settings_service(pool);
    svc.update_email_config(
        email("smtp.example.com", 587, "mailer", Some("stored-pw")),
        Uuid::nil(),
    )
    .await
    .unwrap();
    svc
}

fn is_bad_request<T: std::fmt::Debug>(result: Result<T, AppError>) -> bool {
    matches!(result, Err(AppError::BadRequest(_)))
}

#[tokio::test]
async fn unifi_test_uses_the_stored_password_for_the_stored_destination() {
    let pool = fresh_pool().await;
    let svc = with_stored_unifi(&pool).await;

    for url in [STORED_URL, "https://controller.example/"] {
        assert_eq!(
            svc.unifi_test_password(url, "svc", "").await.unwrap(),
            "stored-pw"
        );
    }
}

#[tokio::test]
async fn unifi_test_withholds_the_stored_password_from_another_destination() {
    let pool = fresh_pool().await;
    let svc = with_stored_unifi(&pool).await;

    for (url, username) in [
        ("https://elsewhere.example", "svc"),
        ("https://controller.example:8443", "svc"),
        ("https://controller.example.elsewhere.example", "svc"),
        (STORED_URL, "someone-else"),
    ] {
        assert!(
            is_bad_request(svc.unifi_test_password(url, username, "").await),
            "{url} as {username} must need a typed password"
        );
    }
}

#[tokio::test]
async fn unifi_test_sends_a_typed_password_anywhere() {
    let pool = fresh_pool().await;
    let svc = with_stored_unifi(&pool).await;

    assert_eq!(
        svc.unifi_test_password("https://elsewhere.example", "other", "typed-pw")
            .await
            .unwrap(),
        "typed-pw"
    );
}

#[tokio::test]
async fn unifi_save_keeps_the_password_only_for_the_same_destination() {
    let pool = fresh_pool().await;
    let svc = with_stored_unifi(&pool).await;
    let actor = Uuid::nil();

    assert!(is_bad_request(
        svc.update_unifi_config(unifi("https://elsewhere.example", "svc", None), actor)
            .await
    ));
    assert!(is_bad_request(
        svc.update_unifi_config(unifi(STORED_URL, "someone-else", None), actor)
            .await
    ));
    let cfg = svc.get_unifi_config().await.unwrap();
    assert_eq!(
        cfg.controller_url, STORED_URL,
        "a refused save writes nothing"
    );
    assert_eq!(cfg.username, "svc");
    assert_eq!(cfg.password, "stored-pw");

    svc.update_unifi_config(
        unifi("https://elsewhere.example", "svc", Some("new-pw")),
        actor,
    )
    .await
    .unwrap();
    let cfg = svc.get_unifi_config().await.unwrap();
    assert_eq!(cfg.controller_url, "https://elsewhere.example");
    assert_eq!(cfg.password, "new-pw");
}

#[tokio::test]
async fn unifi_save_without_a_stored_password_may_set_any_destination() {
    let pool = fresh_pool().await;
    let svc = settings_service(&pool);

    svc.update_unifi_config(unifi(STORED_URL, "svc", None), Uuid::nil())
        .await
        .unwrap();
    assert_eq!(
        svc.get_unifi_config().await.unwrap().controller_url,
        STORED_URL
    );
}

#[tokio::test]
async fn email_save_keeps_the_password_only_for_the_same_server() {
    let pool = fresh_pool().await;
    let svc = with_stored_email(&pool).await;
    let actor = Uuid::nil();

    for changed in [
        email("smtp.elsewhere.example", 587, "mailer", None),
        email("smtp.example.com", 2525, "mailer", None),
        email("smtp.example.com", 587, "someone-else", None),
    ] {
        assert!(is_bad_request(
            svc.update_email_config(changed, actor).await
        ));
    }
    let cfg = svc.get_email_config().await.unwrap();
    assert_eq!(
        cfg.smtp_host, "smtp.example.com",
        "a refused save writes nothing"
    );
    assert_eq!(cfg.smtp_port, 587);
    assert_eq!(cfg.smtp_username, "mailer");
    assert_eq!(cfg.smtp_password, "stored-pw");

    svc.update_email_config(
        email("smtp.elsewhere.example", 587, "mailer", Some("new-pw")),
        actor,
    )
    .await
    .unwrap();
    let cfg = svc.get_email_config().await.unwrap();
    assert_eq!(cfg.smtp_host, "smtp.elsewhere.example");
    assert_eq!(cfg.smtp_password, "new-pw");
}

#[tokio::test]
async fn email_save_with_the_password_blank_still_changes_other_fields() {
    let pool = fresh_pool().await;
    let svc = with_stored_email(&pool).await;

    let mut same_server = email("smtp.example.com", 587, "mailer", None);
    same_server.from_name = "Renamed".into();
    svc.update_email_config(same_server, Uuid::nil())
        .await
        .unwrap();

    let cfg = svc.get_email_config().await.unwrap();
    assert_eq!(cfg.from_name, "Renamed");
    assert_eq!(cfg.smtp_password, "stored-pw");
}

#[tokio::test]
async fn email_save_may_move_server_while_clearing_the_password() {
    let pool = fresh_pool().await;
    let svc = with_stored_email(&pool).await;

    svc.update_email_config(
        email("smtp.elsewhere.example", 587, "mailer", Some("")),
        Uuid::nil(),
    )
    .await
    .unwrap();

    let cfg = svc.get_email_config().await.unwrap();
    assert_eq!(cfg.smtp_host, "smtp.elsewhere.example");
    assert_eq!(cfg.smtp_password, "");
}

#[tokio::test]
async fn unifi_test_endpoint_does_not_contact_a_new_url_with_the_stored_password() {
    let h = harness().await;
    h.state
        .service_context
        .settings_service
        .update_unifi_config(unifi(STORED_URL, "svc", Some("stored-pw")), Uuid::nil())
        .await
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = format!("http://{}", listener.local_addr().unwrap());

    let body = serde_urlencoded::to_string([
        ("controller_url", target.as_str()),
        ("username", ""),
        ("password", ""),
    ])
    .unwrap();
    let resp = h
        .hx_post_urlencoded("/portal/admin/settings/unifi/test", &body)
        .await;
    let html = body_string(resp).await;

    assert!(
        html.contains("Enter the password"),
        "the result must ask for the password: {html}"
    );
    assert!(!html.contains("stored-pw"));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), listener.accept())
            .await
            .is_err(),
        "nothing may be sent to a URL the stored password was not saved for"
    );
}

#[tokio::test]
async fn email_settings_page_reports_a_refused_server_change() {
    let h = harness().await;
    let svc = h.state.service_context.settings_service.clone();
    svc.update_email_config(
        email("smtp.example.com", 587, "mailer", Some("stored-pw")),
        Uuid::nil(),
    )
    .await
    .unwrap();

    let resp = h
        .post_urlencoded(
            "/portal/admin/settings/email",
            &[
                ("mode", "smtp"),
                ("from_address", "club@example.com"),
                ("from_name", "Club"),
                ("smtp_host", "smtp.elsewhere.example"),
                ("smtp_port", "587"),
                ("smtp_username", "mailer"),
                ("smtp_password", ""),
            ],
        )
        .await;
    let html = body_string(resp).await;

    assert!(
        html.contains("Re-enter the SMTP password"),
        "the page must say why the save was refused"
    );
    assert!(!html.contains("Email settings saved."));
    assert_eq!(
        svc.get_email_config().await.unwrap().smtp_host,
        "smtp.example.com"
    );
}
