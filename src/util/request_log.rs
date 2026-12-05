//! Request tracing for the merged router, and the default log filter.
//!
//! One `request` span per request and one "finished processing request"
//! event when the response is ready, both at INFO so they survive the
//! default filter. The span records the path **without the query
//! string**: `/reset-password?token=…` and `/verify?token=…` carry a
//! single-use credential there, and the log must not become a second
//! copy of it.

use axum::{body::Body, http::Request};
use tower_http::trace::{DefaultOnResponse, HttpMakeClassifier, TraceLayer};
use tracing::{Level, Span};

/// Used when `RUST_LOG` is unset: the same three targets as before, at
/// info instead of debug. Debug output includes whole email bodies in
/// email mode `log`, so it has to be asked for.
pub const DEFAULT_LOG_FILTER: &str = "coterie=info,tower_http=info,axum=info";

pub fn layer() -> TraceLayer<HttpMakeClassifier, fn(&Request<Body>) -> Span> {
    TraceLayer::new_for_http()
        .make_span_with(request_span as fn(&Request<Body>) -> Span)
        .on_response(DefaultOnResponse::new().level(Level::INFO))
}

fn request_span(request: &Request<Body>) -> Span {
    tracing::info_span!(
        "request",
        method = %request.method(),
        path = %request.uri().path(),
    )
}
