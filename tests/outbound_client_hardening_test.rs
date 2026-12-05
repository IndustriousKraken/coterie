//! What the outbound clients refuse to do: the UniFi login probe sends a
//! password, so it goes only over verified TLS and never to a redirect
//! target; the public-site notifier sends a signed body, so it does not
//! follow redirects either.
//!
//! The stubs here are real sockets. The TLS one presents the self-signed
//! certificate in `tests/fixtures/` — a throwaway key pair generated for
//! this test and valid for `127.0.0.1` only.
//!
//! Run: cargo test --features test-utils --test outbound_client_hardening_test

use std::sync::{Arc, Mutex};

use coterie::{
    auth::SecretCrypto,
    domain::UpdateSettingRequest,
    integrations::{
        public_site::{PublicSiteNotifier, PublicSiteOutcome},
        unifi,
    },
    service::settings_service::{public_site_keys, SettingsService, UpdateUnifiConfig},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpListener,
};
use tokio_rustls::{
    rustls::{
        self,
        pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    },
    TlsAcceptor,
};
use uuid::Uuid;

#[path = "common/admin_forms.rs"]
mod admin_forms;
mod common;

use admin_forms::{body_string, harness};
use common::{fresh_pool, make_member};

const CERT: &[u8] = include_bytes!("fixtures/self_signed_cert.der");
const KEY: &[u8] = include_bytes!("fixtures/self_signed_key.der");

/// Every request a stub received, as `"<METHOD> <path>\n<body>"`.
type Seen = Arc<Mutex<Vec<String>>>;

/// The status line and extra headers a stub answers `path` with.
type Respond = fn(&str) -> &'static str;

fn ok(_path: &str) -> &'static str {
    "200 OK\r\n"
}

fn redirect_everything_but_the_target(path: &str) -> &'static str {
    if path == "/elsewhere" {
        "200 OK\r\n"
    } else {
        "307 Temporary Redirect\r\nLocation: /elsewhere\r\n"
    }
}

async fn serve<S>(mut stream: S, seen: Seen, respond: Respond)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head, body_start) = loop {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            return;
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break (String::from_utf8_lossy(&raw[..end]).to_string(), end + 4);
        }
    };
    let content_length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while raw.len() < body_start + content_length {
        match stream.read(&mut chunk).await {
            Ok(n) if n > 0 => raw.extend_from_slice(&chunk[..n]),
            _ => return,
        }
    }

    let mut request_line = head.lines().next().unwrap_or_default().split(' ');
    let method = request_line.next().unwrap_or_default();
    let path = request_line.next().unwrap_or_default();
    seen.lock().unwrap().push(format!(
        "{method} {path}\n{}",
        String::from_utf8_lossy(&raw[body_start..])
    ));

    let response = format!(
        "HTTP/1.1 {}Content-Length: 0\r\nConnection: close\r\n\r\n",
        respond(path)
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// A plain-HTTP stub. Returns its `http://` base URL.
async fn http_stub(respond: Respond) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let recorded = seen.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve(stream, recorded.clone(), respond));
        }
    });
    (base, seen)
}

/// A TLS stub presenting the self-signed fixture certificate. Returns
/// its `https://` base URL.
async fn https_stub(respond: Respond) -> (String, Seen) {
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(CERT)],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY)),
    )
    .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("https://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let recorded = seen.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let recorded = recorded.clone();
            tokio::spawn(async move {
                if let Ok(stream) = acceptor.accept(stream).await {
                    serve(stream, recorded, respond).await;
                }
            });
        }
    });
    (base, seen)
}

fn seen(seen: &Seen) -> Vec<String> {
    seen.lock().unwrap().clone()
}

#[tokio::test]
async fn unifi_sends_nothing_to_a_controller_whose_certificate_does_not_verify() {
    let (base, requests) = https_stub(ok).await;

    let (ok, detail) = unifi::test_connection(&base, "svc", "the-password", false).await;

    assert!(
        !ok,
        "an unverified certificate must fail the test: {detail}"
    );
    assert_eq!(seen(&requests), Vec::<String>::new());
}

#[tokio::test]
async fn unifi_reaches_a_self_signed_controller_once_the_setting_allows_it() {
    let (base, requests) = https_stub(ok).await;

    let (ok, detail) = unifi::test_connection(&base, "svc", "the-password", true).await;

    assert!(ok, "{detail}");
    let requests = seen(&requests);
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("POST /api/auth/login\n"));
    assert!(requests[0].contains("the-password"));
}

#[tokio::test]
async fn unifi_does_not_follow_a_redirect_with_the_password() {
    let (base, requests) = https_stub(redirect_everything_but_the_target).await;

    let (ok, _) = unifi::test_connection(&base, "svc", "the-password", true).await;

    assert!(!ok, "a redirect is not a successful login");
    let requests = seen(&requests);
    assert!(!requests.is_empty(), "the stub was reached");
    assert!(
        requests.iter().all(|r| !r.contains("/elsewhere")),
        "the redirect target must not be requested: {requests:?}"
    );
}

#[tokio::test]
async fn unifi_refuses_to_send_the_password_over_plain_http() {
    let (base, requests) = http_stub(ok).await;

    let (ok, detail) = unifi::test_connection(&base, "svc", "the-password", true).await;

    assert!(!ok);
    assert!(detail.contains("https://"), "{detail}");
    assert_eq!(seen(&requests), Vec::<String>::new());
}

#[tokio::test]
async fn accepting_invalid_certificates_is_off_until_an_admin_saves_it_on() {
    let pool = fresh_pool().await;
    let svc = SettingsService::new(
        pool.clone(),
        Arc::new(SecretCrypto::new("test-secret-please-ignore")),
    );
    assert!(!svc.get_unifi_config().await.unwrap().accept_invalid_certs);

    svc.update_unifi_config(
        UpdateUnifiConfig {
            enabled: true,
            controller_url: "https://192.168.1.1".into(),
            username: "svc".into(),
            site_id: "default".into(),
            accept_invalid_certs: true,
            password: Some("pw".into()),
        },
        Uuid::nil(),
    )
    .await
    .unwrap();
    assert!(svc.get_unifi_config().await.unwrap().accept_invalid_certs);
}

#[tokio::test]
async fn the_unifi_settings_page_refuses_a_plain_http_controller_url() {
    let h = harness().await;

    let resp = h
        .post_urlencoded(
            "/portal/admin/settings/unifi",
            &[
                ("enabled", "on"),
                ("controller_url", "http://192.168.1.1"),
                ("username", "svc"),
                ("site_id", "default"),
                ("password", "pw"),
            ],
        )
        .await;
    let html = body_string(resp).await;

    assert!(html.contains("Controller URL must start with"));
    let cfg = h
        .state
        .service_context
        .settings_service
        .get_unifi_config()
        .await
        .unwrap();
    assert_eq!(cfg.controller_url, "");
    assert_eq!(cfg.password, "");
}

#[tokio::test]
async fn the_unifi_test_endpoint_takes_certificate_acceptance_from_the_saved_setting() {
    let (base, requests) = https_stub(ok).await;
    let h = harness().await;
    let body = serde_urlencoded::to_string([
        ("controller_url", base.as_str()),
        ("username", "svc"),
        ("password", "the-password"),
        ("accept_invalid_certs", "on"),
    ])
    .unwrap();

    let html = body_string(
        h.hx_post_urlencoded("/portal/admin/settings/unifi/test", &body)
            .await,
    )
    .await;

    assert!(!html.contains("Authenticated"), "{html}");
    assert_eq!(seen(&requests), Vec::<String>::new());
}

#[tokio::test]
async fn the_public_site_notifier_does_not_follow_a_redirect() {
    let (base, requests) = http_stub(redirect_everything_but_the_target).await;
    let pool = fresh_pool().await;
    let admin = make_member(&pool).await;
    let settings = Arc::new(SettingsService::new(
        pool.clone(),
        Arc::new(SecretCrypto::new("test-secret-please-ignore")),
    ));
    for (key, value) in [
        (public_site_keys::ENDPOINT_URL, format!("{base}/hook")),
        (public_site_keys::SECRET, "shared-secret".to_string()),
    ] {
        settings
            .update_setting(
                key,
                UpdateSettingRequest {
                    value,
                    reason: None,
                },
                admin,
            )
            .await
            .unwrap();
    }

    let outcome = PublicSiteNotifier::new(settings)
        .notify("event", Uuid::new_v4(), "updated")
        .await;

    assert_eq!(
        outcome,
        PublicSiteOutcome::Failed("the site answered HTTP 307".to_string())
    );
    let requests = seen(&requests);
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].starts_with("POST /hook\n"));
}
