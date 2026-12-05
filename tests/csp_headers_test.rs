//! Every HTML page has to go out with the Content-Security-Policy and
//! the other baseline security headers, and with the per-request nonce
//! substituted into its script tags.
//!
//! The policy is added by a middleware layer. In axum 0.7 a layer added
//! to a router before `Router::merge` does not cover the routes merged
//! in afterwards, and the layer used to sit on the API router only — so
//! `/login` and the whole portal were served with no policy at all, with
//! `nonce="__CSP_NONCE__"` left in the markup. The pages are checked
//! here both on the web router alone and merged the way `main.rs` does.

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    response::Response,
};
use coterie::domain::{CreateMemberRequest, MemberStatus, UpdateMemberRequest};
use tower::ServiceExt;

mod common;
use common::{build_app_state, fresh_pool};

async fn body_string(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).to_string()
}

/// The page went out with the policy, and every script tag in it carries
/// the nonce the policy names.
async fn assert_csp_enforced(resp: Response, uri: &str) {
    let headers = resp.headers().clone();
    let csp = headers
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap_or_else(|| panic!("{uri} was sent without a Content-Security-Policy"))
        .to_str()
        .unwrap()
        .to_string();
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

    let nonce = script_src
        .split_whitespace()
        .find_map(|source| source.strip_prefix("'nonce-")?.strip_suffix('\''))
        .expect("a nonce source in script-src");
    assert!(nonce.len() >= 22, "nonce carries at least 128 bits");

    let html = body_string(resp).await;
    assert!(
        !html.contains("__CSP_NONCE__"),
        "{uri}: the nonce placeholder was sent unsubstituted"
    );
    let expected = format!(r#"nonce="{nonce}""#);
    let scripts: Vec<&str> = html
        .match_indices("<script")
        .map(|(i, _)| &html[i..])
        .collect();
    assert!(!scripts.is_empty(), "{uri}: page has scripts");
    for script in scripts {
        let tag = &script[..script.find('>').unwrap_or(script.len())];
        assert!(
            tag.contains(&expected),
            "{uri}: script without the nonce: {tag}"
        );
    }
}

#[tokio::test]
async fn html_pages_are_sent_with_the_policy_and_a_matching_nonce() {
    let state = build_app_state(fresh_pool().await).await;
    let repo = &state.service_context.member_repo;
    let member = repo
        .create(CreateMemberRequest {
            email: "csp-admin@example.com".into(),
            username: "csp_admin".into(),
            full_name: "Csp Admin".into(),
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

    // The web router on its own and the merged app as main.rs builds it:
    // a layer added to one router before `merge` does not cover the
    // other's routes, which is how these pages once shipped with no
    // policy at all.
    let web = coterie::web::create_web_routes(state.clone());
    let merged = coterie::api::create_app(state.clone()).merge(web.clone());

    for app in [web, merged] {
        for (uri, signed_in) in [
            ("/login", false),
            ("/portal/dashboard", true),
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
