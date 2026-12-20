//! Strict URL sanitiser for Markdown links.

/// Sanitises a Markdown link destination. Allows only `https://`, `http://`, `mailto:`,
/// in-page `#fragment` links, and scheme-free relative paths; blocks `javascript:`,
/// `data:`, `vbscript:`, `file:`, protocol-relative `//`, backslashes, and control chars.
#[must_use]
pub fn sanitize_url(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || has_disallowed_chars(trimmed) {
        return None;
    }
    if trimmed.starts_with("//") {
        return None;
    }
    if has_allowed_scheme(trimmed) || is_safe_relative(trimmed) {
        return Some(trimmed.to_owned());
    }
    None
}

fn has_disallowed_chars(value: &str) -> bool {
    value.chars().any(|ch| ch.is_whitespace() || ch == '\\')
}

fn has_allowed_scheme(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

fn is_safe_relative(value: &str) -> bool {
    if value.starts_with('#') {
        return true;
    }
    let prefix_end = value.find(['/', '?', '#']).unwrap_or(value.len());
    !value[..prefix_end].contains(':')
}
