//! Local-file exfiltration and URL/SSRF safety guards for the vision backend.

use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use base64::Engine;
use serde_json::{json, Value};

use crate::credential_guard::{CredentialGuard, ProtectedPaths};
use crate::tools::url_safety::{
    authority_ambiguity, is_always_blocked_ip, is_blocked_ip, is_metadata_hostname,
};
use hermes_config::file_safety::{normalize_path_lexical, ReadSafetyGuard};
use hermes_core::ToolError;

pub(super) const MAX_LOCAL_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

pub(super) fn invalid(msg: impl Into<String>) -> ToolError {
    ToolError::InvalidParams(msg.into())
}

pub(super) fn exec_err(msg: impl Into<String>) -> ToolError {
    ToolError::ExecutionFailed(msg.into())
}

pub(super) fn image_read_err(display: &str, err: impl std::fmt::Display) -> ToolError {
    exec_err(format!("Failed to read image '{display}': {err}"))
}

pub(super) fn parse_checked_http_url(raw: &str) -> Option<reqwest::Url> {
    let trimmed = raw.trim();
    if raw.chars().any(char::is_control) || authority_ambiguity(trimmed, false).is_some() {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    matches!(parsed.scheme(), "http" | "https").then_some(parsed)
}

pub(super) fn is_strict_loopback_vision_url(raw: &str) -> bool {
    parse_checked_http_url(raw).is_some_and(|parsed| {
        parsed.host_str().is_some_and(|host| {
            host.eq_ignore_ascii_case("localhost")
                || host
                    .trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
    })
}

pub(super) fn extract_url_scheme(raw: &str) -> Option<&str> {
    let (scheme, _) = raw.split_once(':')?;
    let valid = scheme.len() >= 2
        && scheme.as_bytes()[0].is_ascii_alphabetic()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
    valid.then_some(scheme)
}

pub(super) fn is_localhost_host(trimmed: &str) -> bool {
    trimmed == "localhost" || trimmed.ends_with(".localhost") || trimmed == "localhost.localdomain"
}

pub(super) fn is_blocked_image_host(host: &str) -> bool {
    let host = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    let trimmed = host.trim_end_matches('.');
    if trimmed.is_empty() || is_localhost_host(trimmed) || is_metadata_hostname(trimmed) {
        return true;
    }
    trimmed
        .parse::<IpAddr>()
        .is_ok_and(|ip| is_blocked_ip(&ip) || is_always_blocked_ip(&ip))
}

pub(super) fn validate_image_url(image_url: &str) -> bool {
    parse_checked_http_url(image_url)
        .is_some_and(|parsed| parsed.host_str().is_some_and(|h| !is_blocked_image_host(h)))
}

pub(super) fn validate_remote_image_url_content(
    trimmed: &str,
    scheme: &str,
) -> Result<Value, ToolError> {
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(invalid(format!(
            "Unsupported image URL scheme '{scheme}': blocked by vision URL safety policy"
        )));
    }
    let Some(parsed) = parse_checked_http_url(trimmed)
        .filter(|url| url.host_str().is_some_and(|h| !is_blocked_image_host(h)))
    else {
        return Err(invalid("Image URL is blocked by vision URL safety policy"));
    };
    Ok(json!({"type": "image_url", "image_url": {"url": parsed.as_str()}}))
}

pub(super) fn detect_image_mime_from_bytes(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP".as_slice()) {
        Some("image/webp")
    } else {
        None
    }
}

fn has_windows_reserved_device(raw: &str) -> bool {
    raw.split(['/', '\\']).any(|seg| {
        let up = seg
            .split('.')
            .next()
            .unwrap_or(seg)
            .trim_end_matches(' ')
            .to_ascii_uppercase();
        matches!(
            up.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || matches!(
            up.as_bytes(),
            [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9']
        )
    })
}

fn is_nt_namespace_prefix(raw: &str) -> bool {
    let bs = raw.replace('/', "\\").to_ascii_lowercase();
    bs.starts_with("\\??\\") || bs.starts_with("\\device\\") || bs.starts_with("\\global??\\")
}

pub(super) fn validate_local_image_path_syntax(raw: &str, windows: bool) -> Result<(), ToolError> {
    let b = raw.as_bytes();
    if b.len() >= 2 && matches!(b[0], b'/' | b'\\') && matches!(b[1], b'/' | b'\\') {
        return Err(invalid(
            "Access denied: UNC and device image paths are not allowed",
        ));
    }
    if is_nt_namespace_prefix(raw) {
        return Err(invalid(
            "Access denied: NT namespace image paths are not allowed",
        ));
    }
    if raw.split(['/', '\\']).any(|seg| seg == "..") {
        return Err(invalid(
            "Access denied: parent directory traversal is not allowed",
        ));
    }
    validate_windows_drive_and_stream(raw, windows)
}

fn has_drive_prefix(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn has_windows_ambiguous_segment(raw: &str) -> bool {
    raw.split(['/', '\\'])
        .any(|seg| !seg.is_empty() && seg != "." && seg.ends_with(['.', ' ']))
}

fn validate_windows_drive_and_stream(raw: &str, windows: bool) -> Result<(), ToolError> {
    let b = raw.as_bytes();
    let has_drive = has_drive_prefix(b);
    if has_drive && !matches!(b.get(2), Some(b'/' | b'\\')) {
        return Err(invalid(
            "Access denied: drive-relative image paths are not allowed",
        ));
    }
    if !windows {
        return Ok(());
    }
    let after_drive = if has_drive { &raw[2..] } else { raw };
    if after_drive.contains(':') {
        return Err(invalid(
            "Access denied: alternate data streams are not allowed",
        ));
    }
    if has_windows_reserved_device(raw) || has_windows_ambiguous_segment(raw) {
        return Err(invalid(
            "Access denied: reserved or ambiguous Windows image paths are not allowed",
        ));
    }
    Ok(())
}

fn strip_home_tilde(raw: &str) -> Option<&str> {
    if raw == "~" {
        Some("")
    } else if let Some(rest) = raw.strip_prefix("~/") {
        Some(rest)
    } else {
        raw.strip_prefix("~\\")
    }
}

pub(super) fn expand_local_tilde_with(
    raw: &str,
    home: Option<&Path>,
    windows: bool,
) -> Result<PathBuf, ToolError> {
    if !raw.starts_with('~') {
        return Ok(PathBuf::from(raw));
    }
    let Some(rest) = strip_home_tilde(raw) else {
        return Err(invalid(
            "Access denied: cross-user tilde image paths are not allowed",
        ));
    };
    let Some(home) = home else {
        return Err(invalid("Cannot expand '~': home directory unavailable"));
    };
    if rest.is_empty() {
        return Ok(home.to_path_buf());
    }
    if rest.starts_with(['/', '\\']) || (windows && has_drive_prefix(rest.as_bytes())) {
        return Err(invalid("Access denied: invalid tilde image path"));
    }
    Ok(home.join(rest))
}

pub(super) fn resolve_deepest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    for ancestor in path.ancestors().skip(1) {
        if let Ok(canon) = std::fs::canonicalize(ancestor) {
            return path
                .strip_prefix(ancestor)
                .ok()
                .map(|rest| canon.join(rest));
        }
    }
    None
}

fn check_path_against_guards(
    path: &Path,
    guard: &CredentialGuard,
    protected: &ProtectedPaths,
) -> Result<(), ToolError> {
    let lexical = normalize_path_lexical(path);
    let slash_form = PathBuf::from(path.to_string_lossy().replace('\\', "/"));
    for candidate in [path, lexical.as_path(), slash_form.as_path()] {
        if crate::tools::file::is_blocked_device_path(candidate) {
            return Err(exec_err(format!(
                "Access denied: '{}' is a blocked device path",
                path.display()
            )));
        }
        guard.check_read_access(candidate)?;
    }
    if protected.contains(path) {
        return Err(exec_err(format!(
            "Access denied: '{}' is a protected credential path",
            path.display()
        )));
    }
    Ok(())
}

fn check_safety_chain(
    expanded: &Path,
    guard: &CredentialGuard,
    safety: &ReadSafetyGuard,
    protected: &ProtectedPaths,
) -> Result<(), ToolError> {
    let (block_err, chain) = safety.check_read_chain(expanded);
    if let Some(err) = block_err {
        return Err(exec_err(err));
    }
    for hop in &chain {
        check_path_against_guards(hop, guard, protected)?;
    }
    Ok(())
}

fn resolve_and_guard_local_image(
    expanded: &Path,
    raw: &str,
    home: Option<&Path>,
) -> Result<PathBuf, ToolError> {
    let guard = CredentialGuard::new();
    let safety = ReadSafetyGuard::new();
    let protected = ProtectedPaths::with_roots(home, Some(&hermes_config::hermes_home()));
    check_path_against_guards(expanded, &guard, &protected)?;
    check_safety_chain(expanded, &guard, &safety, &protected)?;
    let abs = std::path::absolute(expanded).unwrap_or_else(|_| expanded.to_path_buf());
    let ancestor = resolve_deepest_existing_ancestor(&abs).unwrap_or(abs);
    check_path_against_guards(&ancestor, &guard, &protected)?;
    let canon = std::fs::canonicalize(expanded).map_err(|e| image_read_err(raw, e))?;
    check_path_against_guards(&canon, &guard, &protected)?;
    Ok(canon)
}

pub(super) fn read_bounded_bytes(
    reader: impl Read,
    max_bytes: u64,
    display: &str,
) -> Result<Vec<u8>, ToolError> {
    let mut data = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut data)
        .map_err(|e| image_read_err(display, e))?;
    if data.len() as u64 > max_bytes {
        return Err(invalid(format!(
            "Image file exceeds {max_bytes}-byte limit: '{display}'"
        )));
    }
    Ok(data)
}

fn open_and_read_local_image(
    canon: &Path,
    raw: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, ToolError> {
    let meta = std::fs::metadata(canon).map_err(|e| image_read_err(raw, e))?;
    if !meta.is_file() {
        return Err(invalid(format!(
            "Image path must be a regular file: '{raw}'"
        )));
    }
    if meta.len() > max_bytes {
        return Err(invalid(format!(
            "Image file exceeds {max_bytes}-byte limit: '{raw}'"
        )));
    }
    let file = std::fs::File::open(canon).map_err(|e| image_read_err(raw, e))?;
    read_bounded_bytes(file, max_bytes, raw)
}

pub(super) fn read_local_image_data_url(
    raw: &str,
    home: Option<&Path>,
    windows: bool,
    max_bytes: u64,
) -> Result<Value, ToolError> {
    validate_local_image_path_syntax(raw, windows)?;
    let expanded = expand_local_tilde_with(raw, home, windows)?;
    let canon = resolve_and_guard_local_image(&expanded, raw, home)?;
    let data = open_and_read_local_image(&canon, raw, max_bytes)?;
    let Some(mime) = detect_image_mime_from_bytes(&data) else {
        return Err(invalid(format!(
            "Unsupported or invalid image file format: '{raw}'"
        )));
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(&data);
    Ok(json!({"type": "image_url", "image_url": {"url": format!("data:{mime};base64,{encoded}")}}))
}
