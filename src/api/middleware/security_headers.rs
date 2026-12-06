use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{header, HeaderValue},
    middleware::Next,
    response::Response,
};
use base64::Engine;
use rand::RngCore;

use crate::api::state::AppState;

tokio::task_local! {
    static CURRENT_NONCE: CspNonce;
}

/// The script nonce of one request: the value its
/// Content-Security-Policy header names and its `<script>` tags carry.
///
/// [`security_headers`] draws it before the handler runs, stores it as
/// a request extension, and keeps it in a task-local for as long as the
/// request is being served. The task-local is what lets
/// `BaseContext::for_member` / `for_anon` pick it up without every
/// handler that renders a page taking one more extractor.
#[derive(Clone, Debug)]
pub struct CspNonce(Arc<str>);

impl CspNonce {
    fn generate() -> Self {
        // 24 random bytes → 32 base64 chars, well above the 128-bit minimum.
        let mut bytes = [0u8; 24];
        rand::rng().fill_bytes(&mut bytes);
        Self(
            base64::engine::general_purpose::STANDARD
                .encode(bytes)
                .into(),
        )
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The nonce of the request being served on this task, or an empty
    /// string outside one (a template rendered directly in a test, or
    /// on a task spawned away from the request). Empty fails closed: no
    /// policy ever names an empty nonce, so such a script cannot run.
    pub fn current() -> String {
        CURRENT_NONCE
            .try_with(|nonce| nonce.as_str().to_owned())
            .unwrap_or_default()
    }
}

/// Adds baseline security response headers including a strict
/// Content-Security-Policy with a per-request script nonce.
///
/// Why nonces and not 'unsafe-inline': removing 'unsafe-inline' from
/// `script-src` is the single biggest XSS-mitigation lever in CSP.
/// An injected `<script>` payload no longer executes because it
/// can't carry a matching nonce.
///
/// The nonce reaches a page only through its rendering context
/// ([`CspNonce`]); the response body is never rewritten. A body-wide
/// substitution of a placeholder would hand the live nonce to any
/// stored or injected text that spelled the placeholder, which is
/// exactly the markup the policy exists to stop.
///
/// `'strict-dynamic'` lets nonced scripts (HTMX, Alpine, our inline
/// bootstrap) load further scripts transitively without each chained
/// load needing its own nonce — important for Stripe.js, which
/// dynamically injects more script tags.
///
/// The same trust would reach any `<script>` in markup htmx swaps in:
/// htmx re-creates script elements it finds there, and a script made by
/// a nonced one runs whatever nonce it carries, or none. So
/// `static/js/actions.js` sets `htmx.config.allowScriptTags = false`,
/// and fragments declare behaviour with data attributes instead of
/// carrying scripts.
///
/// Alpine.js: served via the CSP build (no `Function()` constructor),
/// so we don't need `'unsafe-eval'`.
///
/// Every script is served from this origin except Stripe.js, loaded
/// from js.stripe.com on payment pages only.
///
/// `form-action` keeps a form — including one injected into a page —
/// from posting anywhere but here. Stripe Checkout is listed because
/// the public registration forms are plain form posts that this server
/// answers with a redirect to it, and browsers apply `form-action` to
/// the redirect as well as to the form's own target.
pub async fn security_headers(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let nonce = CspNonce::generate();
    request.extensions_mut().insert(nonce.clone());

    let mut response = CURRENT_NONCE.scope(nonce.clone(), next.run(request)).await;
    let headers = response.headers_mut();

    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );

    let nonce = nonce.as_str();
    let csp = format!(
        "default-src 'self'; \
         script-src 'self' 'nonce-{nonce}' 'strict-dynamic' https://js.stripe.com; \
         style-src 'self' 'unsafe-inline'; \
         img-src 'self' data:; \
         connect-src 'self' https://api.stripe.com; \
         frame-src https://js.stripe.com https://hooks.stripe.com https://challenges.cloudflare.com; \
         frame-ancestors 'none'; \
         object-src 'none'; \
         base-uri 'self'; \
         form-action 'self' https://checkout.stripe.com",
    );
    if let Ok(value) = HeaderValue::from_str(&csp) {
        headers.insert(header::CONTENT_SECURITY_POLICY, value);
    }

    // HSTS only meaningful on TLS deployments — sending it over plain HTTP
    // is ignored by browsers but sending it at all on dev would be noise.
    if state.settings.server.cookies_are_secure() {
        headers.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000; includeSubDomains"),
        );
    }

    response
}
