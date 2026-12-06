//! Every HTML page has to go out with the Content-Security-Policy and
//! the other baseline security headers, and with that response's script
//! nonce on its script tags.
//!
//! The policy is added by a middleware layer. In axum 0.7 a layer added
//! to a router before `Router::merge` does not cover the routes merged
//! in afterwards, and the layer used to sit on the API router only — so
//! `/login` and the whole portal were served with no policy at all. The
//! pages are checked here both on the web router alone and merged the
//! way `main.rs` does.
//!
//! The nonce is drawn before the handler runs and rendered by the
//! templates. It used to be written into the finished body in place of a
//! `__CSP_NONCE__` placeholder, which also rewrote any stored text that
//! spelled the placeholder — handing the live nonce to exactly the
//! markup the policy exists to stop.

use axum::{
    body::Body,
    http::{header, HeaderMap, Request, StatusCode},
    response::Response,
    routing::get,
    Extension, Router,
};
use coterie::{
    api::{
        middleware::security_headers::{security_headers, CspNonce},
        state::AppState,
    },
    domain::{CreateMemberRequest, MemberStatus, UpdateMemberRequest},
};
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{build_app_state, fresh_pool};

const OLD_PLACEHOLDER: &str = "__CSP_NONCE__";

async fn body_string(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).to_string()
}

fn policy(headers: &HeaderMap, uri: &str) -> String {
    headers
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap_or_else(|| panic!("{uri} was sent without a Content-Security-Policy"))
        .to_str()
        .unwrap()
        .to_string()
}

fn nonce_in(csp: &str) -> String {
    csp.split(';')
        .map(str::trim)
        .find(|directive| directive.starts_with("script-src"))
        .expect("script-src directive")
        .split_whitespace()
        .find_map(|source| source.strip_prefix("'nonce-")?.strip_suffix('\''))
        .expect("a nonce source in script-src")
        .to_string()
}

/// An active admin named `full_name`, and a session cookie value for them.
async fn admin_session(state: &AppState, full_name: &str) -> (Uuid, String) {
    let repo = &state.service_context.member_repo;
    let member = repo
        .create(CreateMemberRequest {
            email: "csp-admin@example.com".into(),
            username: "csp_admin".into(),
            full_name: full_name.into(),
            password: "p4ssword_long_enough".into(),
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
    repo.set_admin(member.id, true).await.expect("set admin");
    let (_, session) = state
        .service_context
        .auth_service
        .create_session(member.id, 24)
        .await
        .expect("create session");
    (member.id, session)
}

/// The page went out with the policy, every script tag in it carries the
/// nonce the policy names, and the nonce is nowhere else in it. Returns
/// the page.
async fn assert_csp_enforced(resp: Response, uri: &str) -> String {
    let headers = resp.headers().clone();
    let csp = policy(&headers, uri);
    let script_src = csp
        .split(';')
        .map(str::trim)
        .find(|directive| directive.starts_with("script-src"))
        .expect("script-src directive");
    assert!(
        !script_src.contains("'unsafe-inline'"),
        "{uri}: {script_src}"
    );
    assert!(!script_src.contains("'unsafe-eval'"), "{uri}: {script_src}");
    assert!(csp.contains("frame-ancestors 'none'"), "{uri}: {csp}");
    assert!(csp.contains("object-src 'none'"), "{uri}: {csp}");
    let form_action = csp
        .split(';')
        .map(str::trim)
        .find(|directive| directive.starts_with("form-action"))
        .unwrap_or_else(|| panic!("{uri}: no form-action directive in {csp}"));
    // Checkout is there for the public registration forms, whose post is
    // answered with a redirect to it; nothing else may receive a form.
    assert_eq!(
        form_action, "form-action 'self' https://checkout.stripe.com",
        "{uri}"
    );
    assert!(!csp.contains("unpkg.com"), "{uri}: {csp}");
    assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY", "{uri}");
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff", "{uri}");
    assert!(headers.contains_key(header::REFERRER_POLICY), "{uri}");

    let nonce = nonce_in(&csp);
    assert!(nonce.len() >= 22, "nonce carries at least 128 bits");

    let html = body_string(resp).await;
    let expected = format!(r#"nonce="{nonce}""#);
    let scripts: Vec<&str> = html
        .match_indices("<script")
        .map(|(i, _)| &html[i..])
        .collect();
    assert!(!scripts.is_empty(), "{uri}: page has scripts");
    for script in &scripts {
        let tag = &script[..script.find('>').unwrap_or(script.len())];
        assert!(
            tag.contains(&expected),
            "{uri}: script without the nonce: {tag}"
        );
    }
    assert_eq!(
        html.matches(nonce.as_str()).count(),
        scripts.len(),
        "{uri}: the nonce appears outside a script tag"
    );
    html
}

#[tokio::test]
async fn html_pages_are_sent_with_the_policy_and_a_matching_nonce() {
    let state = build_app_state(fresh_pool().await).await;
    let (_, session) = admin_session(&state, "Csp Admin").await;

    // The web router on its own and the merged app as main.rs builds it:
    // a layer added to one router before `merge` does not cover the
    // other's routes, which is how these pages once shipped with no
    // policy at all.
    let web = coterie::web::create_web_routes(state.clone());
    let merged = coterie::api::create_app(state.clone()).merge(web.clone());

    for app in [web, merged] {
        for (uri, signed_in) in [
            ("/login", false),
            ("/forgot-password", false),
            ("/reset-password?token=not-a-token", false),
            ("/verify?token=not-a-token", false),
            ("/portal/dashboard", true),
            ("/portal/payments/statement/2026", true),
            ("/portal/admin/types", true),
            ("/portal/admin/settings", true),
            ("/portal/admin/types/event/not-a-uuid", true),
        ] {
            let mut request = Request::builder().uri(uri);
            if signed_in {
                request = request.header(header::COOKIE, format!("session={session}"));
            }
            let resp = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert!(
                matches!(resp.status(), StatusCode::OK | StatusCode::NOT_FOUND),
                "{uri} answered {}",
                resp.status()
            );
            assert_csp_enforced(resp, uri).await;
        }
    }
}

#[tokio::test]
async fn two_requests_never_share_a_nonce() {
    let state = build_app_state(fresh_pool().await).await;
    let app = coterie::web::create_web_routes(state);
    let mut seen = Vec::new();
    for _ in 0..2 {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/login")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        seen.push(
            resp.headers()[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .to_string(),
        );
    }
    assert_ne!(seen[0], seen[1]);
}

/// Text a member or admin typed is data. The old placeholder inside it
/// is shown as typed, on a full page and in an htmx fragment, and the
/// response's nonce is not written into it.
#[tokio::test]
async fn stored_text_spelling_the_old_placeholder_is_rendered_as_written() {
    let state = build_app_state(fresh_pool().await).await;
    let name = format!("X{OLD_PLACEHOLDER}X");
    let (member_id, session) = admin_session(&state, &name).await;
    let app = common::merged_router(state);
    let get_page = |uri: String, htmx: bool| {
        let mut request = Request::builder()
            .uri(uri)
            .header(header::COOKIE, format!("session={session}"));
        if htmx {
            request = request.header("HX-Request", "true");
        }
        app.clone().oneshot(request.body(Body::empty()).unwrap())
    };

    for uri in [
        format!("/portal/admin/members/{member_id}"),
        "/portal/profile".to_string(),
    ] {
        let resp = get_page(uri.clone(), false).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        let html = assert_csp_enforced(resp, &uri).await;
        assert!(html.contains(&name), "{uri}: the name is shown as stored");
    }

    let uri = "/portal/admin/members";
    let resp = get_page(uri.to_string(), true).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{uri} as a fragment");
    let nonce = nonce_in(&policy(resp.headers(), uri));
    let fragment = body_string(resp).await;
    assert!(!fragment.contains("<html"), "the table alone: {fragment}");
    assert!(fragment.contains(&name), "the name is shown as stored");
    assert!(
        !fragment.contains(&nonce),
        "the fragment's nonce was written into it"
    );
    assert!(
        !fragment.contains("<script"),
        "a fragment carries no script"
    );
}

/// The value a handler finds in its request extension, the value a
/// template would render, and the value in the policy header are one and
/// the same for a request, however many requests are in flight and
/// whichever worker thread picks each one up after an await.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_requests_each_get_their_own_nonce_throughout() {
    async fn echo(Extension(stored): Extension<CspNonce>) -> String {
        let before = CspNonce::current();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        format!("{} {} {}", stored.as_str(), before, CspNonce::current())
    }

    let state = build_app_state(fresh_pool().await).await;
    let app = Router::new()
        .route("/echo", get(echo))
        .layer(axum::middleware::from_fn_with_state(
            state,
            security_headers,
        ));

    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..64 {
        let app = app.clone();
        requests.spawn(async move {
            let request = Request::builder().uri("/echo").body(Body::empty()).unwrap();
            let resp = app.oneshot(request).await.unwrap();
            let nonce = nonce_in(&policy(resp.headers(), "/echo"));
            (nonce, body_string(resp).await)
        });
    }

    let mut seen = std::collections::HashSet::new();
    while let Some(joined) = requests.join_next().await {
        let (nonce, body) = joined.unwrap();
        assert_eq!(body, format!("{nonce} {nonce} {nonce}"));
        assert!(seen.insert(nonce), "two requests shared a nonce");
    }
    assert_eq!(seen.len(), 64);
    assert_eq!(CspNonce::current(), "", "no nonce outside a request");
}
