pub fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Truncate `s` to at most `max_chars` characters on a UTF-8 char
/// boundary, returning a borrowed sub-slice (no allocation). Unlike
/// `&s[..n]`, this never panics on multi-byte content.
pub fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Characters that can end a line or reorder the text around them:
/// the C0/C1 controls (CR, LF, TAB, NUL …), the Unicode line and
/// paragraph separators, and the bidirectional overrides and isolates.
fn breaks_a_line(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{2028}' | '\u{2029}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

/// Reduce untrusted text to one line of at most `max_chars` characters:
/// every line-breaking or direction-changing character becomes a space,
/// runs of whitespace collapse, and anything past the limit is replaced
/// by an ellipsis.
///
/// This is what makes member-supplied text safe to place in an email
/// subject — a header cannot be injected through a value that cannot
/// contain a line break — and keeps it from breaking the layout of a
/// plain-text notification body.
pub fn single_line(s: &str, max_chars: usize) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if breaks_a_line(c) { ' ' } else { c })
        .collect();
    let mut out = String::with_capacity(cleaned.len());
    for word in cleaned.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.chars().count() > max_chars {
        let mut cut = truncate_chars(&out, max_chars.saturating_sub(1)).to_string();
        cut.push('…');
        return cut;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_line_removes_every_kind_of_line_break() {
        assert_eq!(
            single_line("Talk\r\nBcc: evil@example.com\n\tX: y", 200),
            "Talk Bcc: evil@example.com X: y"
        );
        assert_eq!(
            single_line("a\u{2028}b\u{2029}c\u{0}d\u{85}e", 200),
            "a b c d e"
        );
        assert_eq!(single_line("safe \u{202E}txet", 200), "safe txet");
        assert_eq!(single_line("  spaced   out  ", 200), "spaced out");
    }

    #[test]
    fn single_line_truncates_on_a_char_boundary_with_an_ellipsis() {
        let out = single_line(&"é".repeat(300), 120);
        assert_eq!(out.chars().count(), 120);
        assert!(out.ends_with('…'));
        assert_eq!(single_line("short", 120), "short");
    }

    #[test]
    fn truncate_chars_does_not_split_multibyte() {
        let multibyte = "é".repeat(200);
        let truncated = truncate_chars(multibyte.as_str(), 120);
        // Must cut on a char boundary (no panic) and keep exactly 120 chars.
        assert_eq!(truncated.chars().count(), 120);

        // ASCII shorter than the limit is returned unchanged.
        assert_eq!(truncate_chars("ascii", 100), "ascii");
    }
}
