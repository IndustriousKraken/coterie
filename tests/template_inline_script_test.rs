//! The Content-Security-Policy allows scripts only by per-request nonce
//! (`script-src 'nonce-…' 'strict-dynamic'`, no `'unsafe-inline'`, no
//! `'unsafe-eval'`). Under it the browser silently refuses:
//!
//! - every inline event-handler attribute (`onclick=`, `onsubmit=`, …),
//! - htmx's `hx-on:*` attributes (htmx evaluates them with `new Function`),
//! - every `<script>` tag that does not carry the nonce,
//! - `javascript:` URLs.
//!
//! Nothing fails server-side when one of those is written, and the page
//! looks right — the confirm dialog just never appears and the delete
//! goes through. So the templates are scanned here.
//!
//! Behaviour that used to be an inline handler is declared with data
//! attributes and implemented once in `static/js/actions.js`.

use std::path::{Path, PathBuf};

use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::Response,
};
use tower::ServiceExt;

mod common;
use common::{build_app_state, fresh_pool};

/// Nothing is exempt. Do not add to this list; use a data attribute and
/// `static/js/actions.js`.
const KNOWN_DEAD_HANDLERS: &[(&str, &str)] = &[];

fn files_under(dir: &Path, extension: &str, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            files_under(&path, extension, out);
        } else if path.extension().is_some_and(|e| e == extension) {
            out.push(path);
        }
    }
}

fn templates() -> Vec<(String, String)> {
    let mut paths = Vec::new();
    files_under(Path::new("templates"), "html", &mut paths);
    assert!(paths.len() > 50, "templates not found — wrong working dir?");
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path).expect("read template");
            (path.to_string_lossy().replace('\\', "/"), text)
        })
        .collect()
}

/// `text` with every `open … close` span blanked out (newlines kept, so
/// line numbers still match).
fn blank_spans(text: &str, open: &str, close: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(open) {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let end = after[open.len()..]
            .find(close)
            .map(|i| open.len() + i + close.len())
            .unwrap_or(after.len());
        out.extend(
            after[..end]
                .chars()
                .map(|c| if c == '\n' { '\n' } else { ' ' }),
        );
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// Blank the *contents* of `<script>` elements: JavaScript may assign
/// `el.onclick = …` or name a variable `once =` freely.
fn blank_script_bodies(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<script") {
        let Some(tag_end) = rest[start..].find('>').map(|i| start + i + 1) else {
            break;
        };
        out.push_str(&rest[..tag_end]);
        let body_end = rest[tag_end..]
            .find("</script")
            .map(|i| tag_end + i)
            .unwrap_or(rest.len());
        out.extend(
            rest[tag_end..body_end]
                .chars()
                .map(|c| if c == '\n' { '\n' } else { ' ' }),
        );
        rest = &rest[body_end..];
    }
    out.push_str(rest);
    out
}

/// Every attribute in `text` that the browser or htmx would treat as
/// inline script: `(line, attribute name)`.
fn inline_handler_attributes(text: &str) -> Vec<(usize, String)> {
    let markup = blank_script_bodies(text);
    let markup = blank_spans(&markup, "<!--", "-->");
    let markup = blank_spans(&markup, "{#", "#}");
    let markup = blank_spans(&markup, "{%", "%}");
    let markup = markup.to_ascii_lowercase();

    let mut found = Vec::new();
    for (index, line) in markup.lines().enumerate() {
        let bytes = line.as_bytes();
        for start in 0..bytes.len() {
            let at_word_start =
                start == 0 || bytes[start - 1].is_ascii_whitespace() || bytes[start - 1] == b'"';
            if !at_word_start {
                continue;
            }
            let word = &line[start..];
            let name_len = word
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b':' | b'.'))
                .count();
            let name = &word[..name_len];
            let is_handler = name.starts_with("hx-on")
                || (name.len() > 2
                    && name.starts_with("on")
                    && name.bytes().all(|b| b.is_ascii_lowercase()));
            if is_handler && word[name_len..].trim_start().starts_with('=') {
                found.push((index + 1, name.to_string()));
            }
        }
    }
    found
}

#[test]
fn the_scanner_sees_what_it_is_looking_for() {
    let sample = r#"<form onsubmit="return confirm('x')">
<button
    onClick = "go()">x</button>
<div hx-on::after-request="x()" hx-on:click='y()'></div>
<input data-on="Enabled" data-confirm="Sure?" name="only" value="on">
<!-- onclick="in a comment" -->
{% let once = "x" %}
<script nonce="n">el.onclick = go; var once = 1;</script>"#;
    assert_eq!(
        inline_handler_attributes(sample),
        vec![
            (1, "onsubmit".to_string()),
            (3, "onclick".to_string()),
            (4, "hx-on::after-request".to_string()),
            (4, "hx-on:click".to_string()),
        ]
    );
}

#[test]
fn no_template_has_an_inline_event_handler() {
    let mut offenders = Vec::new();
    let mut known_seen = 0;
    for (path, text) in templates() {
        for (line, attribute) in inline_handler_attributes(&text) {
            if KNOWN_DEAD_HANDLERS.contains(&(path.as_str(), attribute.as_str())) {
                known_seen += 1;
            } else {
                offenders.push(format!("{path}:{line}  {attribute}"));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "inline handlers never run under the CSP — declare the behaviour with a data \
         attribute handled in static/js/actions.js instead:\n{}",
        offenders.join("\n")
    );
    assert!(
        known_seen <= KNOWN_DEAD_HANDLERS.len(),
        "a listed exception may appear once, not spread"
    );
}

#[test]
fn no_template_uses_a_javascript_url() {
    for (path, text) in templates() {
        let markup = blank_script_bodies(&text).to_ascii_lowercase();
        assert!(
            !markup.contains("javascript:"),
            "{path} has a javascript: URL, which the CSP blocks"
        );
    }
}

/// How a `<script>` tag names its response's nonce: a page built on the
/// base layout through its `BaseContext`, a standalone page through a
/// field of its own. Both are filled from `CspNonce::current()`.
const NONCE_ATTRIBUTES: &[&str] = &[
    r#"nonce="{{ base.csp_nonce }}""#,
    r#"nonce="{{ csp_nonce }}""#,
];

/// `(line, tag)` for every `<script` opening tag outside a comment.
fn script_tags(text: &str) -> Vec<(usize, String)> {
    let markup = blank_spans(text, "<!--", "-->");
    let markup = blank_spans(&markup, "{#", "#}");
    let mut found = Vec::new();
    let mut offset = 0;
    while let Some(start) = markup[offset..].find("<script").map(|i| offset + i) {
        let end = markup[start..]
            .find('>')
            .map(|i| start + i)
            .unwrap_or(markup.len());
        let line = markup[..start].lines().count().max(1);
        found.push((line, markup[start..end].replace('\n', " ")));
        offset = end;
    }
    found
}

#[test]
fn every_script_tag_in_a_template_carries_the_nonce() {
    let mut offenders = Vec::new();
    for (path, text) in templates() {
        for (line, tag) in script_tags(&text) {
            if !NONCE_ATTRIBUTES.iter().any(|nonce| tag.contains(nonce)) {
                offenders.push(format!("{path}:{line}  {tag}"));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "with 'strict-dynamic' a <script> without the nonce is not executed, whatever \
         host it comes from:\n{}",
        offenders.join("\n")
    );
}

/// A fragment is swapped into a page that was sent earlier, under that
/// page's policy, and the nonce a fragment could render — its own
/// response's — means nothing there. htmx is told not to run script tags
/// in swapped markup at all (`allowScriptTags` in `actions.js`): if it
/// did, `'strict-dynamic'` would run every one of them, injected ones
/// included. Fragments declare behaviour with `data-load-action`.
#[test]
fn no_fragment_template_has_a_script_tag() {
    let mut offenders = Vec::new();
    for (path, text) in templates() {
        let is_page = text.contains("<html") || text.contains("{% extends");
        if is_page {
            continue;
        }
        for (line, tag) in script_tags(&text) {
            offenders.push(format!("{path}:{line}  {tag}"));
        }
    }
    assert!(
        offenders.is_empty(),
        "a <script> in an htmx fragment is not run by the page it lands in — use \
         data-load-action, handled in static/js/actions.js:\n{}",
        offenders.join("\n")
    );
}

/// The same holds for markup assembled in a handler with `format!`: it
/// is always a fragment.
#[test]
fn no_hand_built_html_has_a_script_tag() {
    let mut paths = Vec::new();
    files_under(Path::new("src"), "rs", &mut paths);
    assert!(paths.len() > 50, "sources not found — wrong working dir?");
    let mut offenders = Vec::new();
    for path in paths {
        let text = std::fs::read_to_string(&path).expect("read source");
        let production = text.split("#[cfg(test)]").next().unwrap_or_default();
        for (index, line) in production.lines().enumerate() {
            if !line.trim_start().starts_with("//") && line.contains("<script") {
                offenders.push(format!("{}:{}  {}", path.display(), index + 1, line.trim()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "a <script> built in a handler is not run by the page it lands in — use \
         data-load-action, handled in static/js/actions.js:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn the_shared_behaviour_script_is_loaded_by_every_page_that_needs_it() {
    let needs = [
        "data-confirm=",
        "data-action=",
        "data-load-action=",
        "data-sync-value=",
        "data-checked-into=",
        "data-refresh=",
        "data-clear-on-success",
    ];
    let script = r#"src="/static/js/actions.js""#;
    let by_path: std::collections::HashMap<String, String> = templates().into_iter().collect();
    assert!(
        by_path["templates/layouts/base.html"].contains(script),
        "the base layout loads actions.js"
    );
    for (path, text) in &by_path {
        if !needs.iter().any(|attribute| text.contains(attribute)) {
            continue;
        }
        // A page either extends the base layout, is a fragment swapped
        // into one that does, or loads the script itself.
        let standalone = text.contains("<html") && !text.contains("{% extends");
        assert!(
            !standalone || text.contains(script),
            "{path} uses data-* behaviours but is a standalone page that does not load actions.js"
        );
    }
}

async fn body_string(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).to_string()
}

#[tokio::test]
async fn the_behaviour_script_is_served_and_evaluates_nothing() {
    let state = build_app_state(fresh_pool().await).await;
    let app = coterie::web::create_web_routes(state);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/static/js/actions.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let script = body_string(resp).await;
    // Messages and selectors come from data attributes and are only ever
    // used as text or as selectors — never run or parsed as markup.
    for forbidden in [
        "eval(",
        "new Function",
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
    ] {
        assert!(
            !script.contains(forbidden),
            "actions.js must not use {forbidden}"
        );
    }
    // htmx re-creates the script tags of markup it swaps in, and
    // 'strict-dynamic' runs a script made by a nonced one whatever nonce
    // it carries. No fragment needs it, so it is switched off.
    assert!(
        script.contains("window.htmx.config.allowScriptTags = false;"),
        "htmx must not run script tags found in swapped markup"
    );
}
