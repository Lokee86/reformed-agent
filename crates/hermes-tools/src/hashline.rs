//! Opt-in hashline read/edit addressing (`[tools] hashline_edit = false`).
//!
//! Uses a full-file SHA-256 `file_revision` precondition alongside compact
//! 4-hex-character per-line anchors (`L<1-based>:<4-hex>`) computed from
//! deterministic SHA-256 digests of each line's UTF-8 bytes (excluding its
//! trailing `\r\n` or `\n`).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::Read;
use std::path::Path;

/// Maximum raw file / output byte size permitted for opt-in hashline patches (512 KiB).
pub const MAX_HASHLINE_PATCH_BYTES: usize = 512 * 1024;

/// Parsed `addressing` parameter mode for `read_file` and `patch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AddressingMode {
    Default,
    Hashline,
}

/// Rendered hashline view paired with the exact SHA-256 file revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HashlineView {
    pub file_revision: String,
    pub rendered: String,
    pub line_count: usize,
}

/// Inclusive range replacement anchored by `file_revision` and line hashes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HashlineEdit {
    pub file_revision: String,
    pub start: String,
    pub end: String,
    pub replacement_lines: Vec<String>,
}

/// Errors returned when validating or applying a hashline edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HashlineError {
    Disabled,
    StaleRevision {
        expected: String,
        actual: String,
    },
    InvalidAnchor(String),
    InvalidRange {
        start: usize,
        end: usize,
        line_count: usize,
    },
    HashMismatch {
        line: usize,
        expected: String,
        actual: String,
    },
    MixedLineEndings,
    EmbeddedNewlineInReplacement,
}

impl fmt::Display for HashlineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => write!(
                f,
                "hashline editing is disabled (enable [tools] hashline_edit = true)"
            ),
            Self::StaleRevision { expected, actual } => write!(
                f,
                "stale file_revision: expected {expected}, current file is {actual}"
            ),
            Self::InvalidAnchor(raw) => write!(
                f,
                "invalid hashline anchor '{raw}': expected L<1-based-line>:<4-hex>"
            ),
            Self::InvalidRange {
                start,
                end,
                line_count,
            } => write!(
                f,
                "invalid line range L{start}..=L{end} for file with {line_count} line(s)"
            ),
            Self::HashMismatch {
                line,
                expected,
                actual,
            } => write!(
                f,
                "hash mismatch at L{line}: expected {expected}, current line is {actual}"
            ),
            Self::MixedLineEndings => write!(
                f,
                "hashline edit refused: file mixes CRLF and LF line endings"
            ),
            Self::EmbeddedNewlineInReplacement => write!(
                f,
                "hashline edit refused: replacement_lines entries must not contain embedded newlines"
            ),
        }
    }
}

impl std::error::Error for HashlineError {}

/// Compute the deterministic lowercase hex SHA-256 revision of raw file bytes.
pub fn file_revision(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Compute the deterministic 4-hex-character anchor hash for a single line
/// (excluding any trailing `\r\n` or `\n`).
pub fn line_hash(line_without_ending: &str) -> String {
    let digest = Sha256::digest(line_without_ending.as_bytes());
    format!("{:02x}{:02x}", digest[0], digest[1])
}

/// Split file content into logical lines (without line endings), detected
/// line-ending separator (`"\r\n"` if any CRLF is present, else `"\n"`),
/// and whether the original file ended with a newline.
fn split_preserving_endings(content: &str) -> (Vec<&str>, &'static str, bool) {
    if content.is_empty() {
        return (Vec::new(), "\n", false);
    }
    let eol = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let trailing_newline = content.ends_with('\n');
    let mut lines = Vec::new();
    for raw in content.split_inclusive('\n') {
        let stripped = raw
            .strip_suffix("\r\n")
            .or_else(|| raw.strip_suffix('\n'))
            .unwrap_or(raw);
        lines.push(stripped);
    }
    (lines, eol, trailing_newline)
}

/// Render a file with 1-based `L<n>:<4-hex>| <line>` prefixes and its full
/// SHA-256 `file_revision`.
pub fn format_hashline_view(content: &str) -> HashlineView {
    let rev = file_revision(content.as_bytes());
    let (lines, _, _) = split_preserving_endings(content);
    let mut out = String::new();
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let num = idx + 1;
        let hash = line_hash(line);
        out.push_str(&format!("L{num}:{hash}| {line}"));
    }
    HashlineView {
        file_revision: rev,
        rendered: out,
        line_count: lines.len(),
    }
}

/// Parse an anchor of the form `L<1-based-line>:<4-lowercase-hex>`.
pub fn parse_anchor(anchor: &str) -> Result<(usize, String), HashlineError> {
    let rest = anchor
        .strip_prefix('L')
        .ok_or_else(|| HashlineError::InvalidAnchor(anchor.to_string()))?;
    let (num_str, hash_str) = rest
        .split_once(':')
        .ok_or_else(|| HashlineError::InvalidAnchor(anchor.to_string()))?;
    let line: usize = num_str
        .parse()
        .ok()
        .filter(|&n| n >= 1)
        .ok_or_else(|| HashlineError::InvalidAnchor(anchor.to_string()))?;
    if hash_str.len() != 4
        || !hash_str
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(HashlineError::InvalidAnchor(anchor.to_string()));
    }
    Ok((line, hash_str.to_string()))
}

/// Validate `file_revision`, anchor syntax, line bounds and both boundary line
/// hashes, then replace inclusive range `start..=end` with `replacement_lines`,
/// preserving existing line-ending conventions and untouched lines.
pub fn apply_hashline_edit(content: &str, edit: &HashlineEdit) -> Result<String, HashlineError> {
    let actual_rev = file_revision(content.as_bytes());
    if edit.file_revision != actual_rev {
        return Err(HashlineError::StaleRevision {
            expected: edit.file_revision.clone(),
            actual: actual_rev,
        });
    }
    let has_crlf = content.contains("\r\n");
    let has_bare_lf = content
        .as_bytes()
        .windows(2)
        .any(|w| w[1] == b'\n' && w[0] != b'\r')
        || content.starts_with('\n');
    if has_crlf && has_bare_lf {
        return Err(HashlineError::MixedLineEndings);
    }
    let (start_line, start_hash) = parse_anchor(&edit.start)?;
    let (end_line, end_hash) = parse_anchor(&edit.end)?;
    let (lines, eol, trailing_newline) = split_preserving_endings(content);
    let line_count = lines.len();
    if start_line > end_line || end_line > line_count {
        return Err(HashlineError::InvalidRange {
            start: start_line,
            end: end_line,
            line_count,
        });
    }
    let actual_start = line_hash(lines[start_line - 1]);
    if actual_start != start_hash {
        return Err(HashlineError::HashMismatch {
            line: start_line,
            expected: start_hash,
            actual: actual_start,
        });
    }
    let actual_end = line_hash(lines[end_line - 1]);
    if actual_end != end_hash {
        return Err(HashlineError::HashMismatch {
            line: end_line,
            expected: end_hash,
            actual: actual_end,
        });
    }

    let mut next: Vec<&str> =
        Vec::with_capacity(line_count - (end_line - start_line + 1) + edit.replacement_lines.len());
    next.extend_from_slice(&lines[..start_line - 1]);
    for rep in &edit.replacement_lines {
        let trimmed = rep
            .strip_suffix("\r\n")
            .or_else(|| rep.strip_suffix('\n'))
            .unwrap_or(rep.as_str());
        if trimmed.contains('\n') || trimmed.contains('\r') {
            return Err(HashlineError::EmbeddedNewlineInReplacement);
        }
        next.push(trimmed);
    }
    next.extend_from_slice(&lines[end_line..]);

    if next.is_empty() {
        return Ok(String::new());
    }
    let projected = projected_output_bytes(&next, eol.len(), trailing_newline);
    if projected > MAX_HASHLINE_PATCH_BYTES {
        return Err(HashlineError::InvalidAnchor(format!(
            "projected output size ({projected} bytes) exceeds {MAX_HASHLINE_PATCH_BYTES}-byte limit"
        )));
    }
    let mut result = String::with_capacity(projected);
    for (idx, line) in next.iter().enumerate() {
        if idx > 0 {
            result.push_str(eol);
        }
        result.push_str(line);
    }
    if trailing_newline {
        result.push_str(eol);
    }
    Ok(result)
}

fn projected_output_bytes(lines: &[&str], eol_len: usize, trailing_newline: bool) -> usize {
    let mut total: usize = 0;
    for (idx, line) in lines.iter().enumerate() {
        total = total.saturating_add(line.len());
        if idx > 0 {
            total = total.saturating_add(eol_len);
        }
    }
    if trailing_newline {
        total = total.saturating_add(eol_len);
    }
    total
}

/// Parse and strictly validate the optional `addressing` parameter.
///
/// Only an omitted key defaults to standard addressing; explicit `null`, empty
/// or unknown values fail closed.
pub(crate) fn parse_addressing_mode(
    params: &serde_json::Value,
) -> Result<AddressingMode, hermes_core::ToolError> {
    match params.get("addressing") {
        None => Ok(AddressingMode::Default),
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.eq_ignore_ascii_case("default") {
                Ok(AddressingMode::Default)
            } else if trimmed.eq_ignore_ascii_case("hashline") {
                Ok(AddressingMode::Hashline)
            } else {
                Err(hermes_core::ToolError::InvalidParams(format!(
                    "Unsupported addressing mode '{trimmed}'; expected 'default' or 'hashline'"
                )))
            }
        }
        Some(_) => Err(hermes_core::ToolError::InvalidParams(
            "Parameter 'addressing' must be a string ('default' or 'hashline')".into(),
        )),
    }
}

/// Reject mixed V4A / search-replace parameters when hashline mode is selected.
pub(crate) fn reject_conflicting_patch_params(
    params: &serde_json::Value,
) -> Result<(), hermes_core::ToolError> {
    for forbidden in ["patch", "v4a", "old_string", "new_string", "replace_all"] {
        if params.get(forbidden).is_some_and(|v| !v.is_null()) {
            return Err(hermes_core::ToolError::InvalidParams(format!(
                "Parameter '{forbidden}' cannot be combined with addressing='hashline'"
            )));
        }
    }
    Ok(())
}

/// Validate opt-in enablement and local backend capability before any target I/O.
pub(crate) fn require_hashline_enabled_and_local(
    is_local: bool,
    enabled: bool,
) -> Result<(), hermes_core::ToolError> {
    if !enabled {
        return Err(hermes_core::ToolError::InvalidParams(
            HashlineError::Disabled.to_string(),
        ));
    }
    if !is_local {
        return Err(hermes_core::ToolError::InvalidParams(
            "hashline addressing is only supported on the local backend".into(),
        ));
    }
    Ok(())
}

fn io_exec_err(action: &str, path: &str, err: impl fmt::Display) -> hermes_core::ToolError {
    hermes_core::ToolError::ExecutionFailed(format!("Failed to {action} '{path}': {err}"))
}

/// Open a regular file without following symlinks and read at most `max_bytes`
/// before allocating the full buffer.
fn read_regular_file_bounded_no_follow(
    path: &Path,
    display_path: &str,
    max_bytes: usize,
) -> Result<String, hermes_core::ToolError> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| io_exec_err("stat", display_path, e))?;
    if meta.file_type().is_symlink() {
        return Err(hermes_core::ToolError::InvalidParams(format!(
            "hashline refuses symlink path '{display_path}'"
        )));
    }
    if !meta.file_type().is_file() {
        return Err(hermes_core::ToolError::InvalidParams(format!(
            "hashline requires a regular file: '{display_path}'"
        )));
    }
    if meta.len() > max_bytes as u64 {
        return Err(hermes_core::ToolError::ExecutionFailed(format!(
            "Hashline size limit ({max_bytes} bytes) exceeded for '{display_path}'; hashline mode requires a bounded file"
        )));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT avoids following symlinks/junctions on open.
        opts.custom_flags(0x0020_0000);
    }
    let file = opts
        .open(path)
        .map_err(|e| io_exec_err("open", display_path, e))?;
    read_opened_regular_file_bounded(file, display_path, max_bytes)
}

fn read_opened_regular_file_bounded(
    file: std::fs::File,
    display_path: &str,
    max_bytes: usize,
) -> Result<String, hermes_core::ToolError> {
    let opened_meta = file
        .metadata()
        .map_err(|e| io_exec_err("stat", display_path, e))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT (0x0400) explicitly rejects every reparse point on the opened handle.
        if opened_meta.file_attributes() & 0x0400 != 0 {
            return Err(hermes_core::ToolError::InvalidParams(format!(
                "hashline refuses reparse point path '{display_path}'"
            )));
        }
    }
    if !opened_meta.file_type().is_file() {
        return Err(hermes_core::ToolError::InvalidParams(format!(
            "hashline requires a regular file: '{display_path}'"
        )));
    }
    let cap = max_bytes.saturating_add(1);
    let mut buf = Vec::new();
    file.take(cap as u64)
        .read_to_end(&mut buf)
        .map_err(|e| io_exec_err("read", display_path, e))?;
    if buf.len() > max_bytes {
        return Err(hermes_core::ToolError::ExecutionFailed(format!("Hashline size limit ({max_bytes} bytes) exceeded for '{display_path}'; hashline mode requires a bounded file")));
    }
    String::from_utf8(buf).map_err(|_| {
        hermes_core::ToolError::ExecutionFailed(format!(
            "hashline requires valid UTF-8 content: '{display_path}'"
        ))
    })
}

/// Execute an opt-in hashline `read_file` with local-backend, no-follow and size-limit enforcement.
pub(crate) async fn execute_hashline_read(
    effective_path: &str,
    display_path: &str,
    is_local: bool,
    enabled: bool,
    max_chars: usize,
) -> Result<String, hermes_core::ToolError> {
    require_hashline_enabled_and_local(is_local, enabled)?;
    let max_bytes = max_chars.saturating_mul(4);
    let raw =
        read_regular_file_bounded_no_follow(Path::new(effective_path), display_path, max_bytes)?;
    if raw.chars().count() > max_chars {
        return Err(hermes_core::ToolError::ExecutionFailed(format!(
            "Hashline read safety limit ({max_chars} chars) exceeded for '{display_path}'; hashline mode requires a bounded file (omit addressing='hashline' to use offset/limit pagination)"
        )));
    }
    let view = format_hashline_view(&raw);
    Ok(serde_json::json!({
        "addressing": "hashline",
        "path": display_path,
        "file_revision": view.file_revision,
        "line_count": view.line_count,
        "content": view.rendered,
    })
    .to_string())
}

/// Parse hashline edit parameters from a `patch` tool call.
pub(crate) fn parse_hashline_edit(
    params: &serde_json::Value,
) -> Result<HashlineEdit, hermes_core::ToolError> {
    let get_str = |key: &str| -> Result<String, hermes_core::ToolError> {
        params
            .get(key)
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .ok_or_else(|| {
                hermes_core::ToolError::InvalidParams(format!(
                    "Missing '{key}' parameter for hashline patch"
                ))
            })
    };
    let mut total_rep_bytes: usize = 0;
    let raw_lines = params
        .get("replacement_lines")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            hermes_core::ToolError::InvalidParams(
                "Missing 'replacement_lines' array for hashline patch".into(),
            )
        })?;
    if raw_lines.len() > MAX_HASHLINE_PATCH_BYTES / 2 {
        return Err(hermes_core::ToolError::ExecutionFailed(format!(
            "Hashline replacement_lines count exceeds {MAX_HASHLINE_PATCH_BYTES}-byte budget"
        )));
    }
    let mut replacement_lines = Vec::new();
    for item in raw_lines {
        let line = item.as_str().ok_or_else(|| {
            hermes_core::ToolError::InvalidParams(
                "All entries in 'replacement_lines' must be strings".into(),
            )
        })?;
        total_rep_bytes = total_rep_bytes.saturating_add(line.len().saturating_add(2));
        if total_rep_bytes > MAX_HASHLINE_PATCH_BYTES {
            return Err(hermes_core::ToolError::ExecutionFailed(format!(
                "Hashline replacement_lines exceed {MAX_HASHLINE_PATCH_BYTES}-byte limit"
            )));
        }
        replacement_lines.push(line.to_string());
    }

    Ok(HashlineEdit {
        file_revision: get_str("file_revision")?,
        start: get_str("start")?,
        end: get_str("end")?,
        replacement_lines,
    })
}

/// Apply an opt-in hashline patch under the shared per-file edit lock and write guard.
///
/// Note: `file_edit_lock` serialises cooperating in-process callers; concurrent
/// external writers outside this process cannot be excluded without OS mandatory locks.
pub(crate) async fn execute_hashline_patch(
    params: &serde_json::Value,
    is_local: bool,
    enabled: bool,
) -> Result<String, hermes_core::ToolError> {
    require_hashline_enabled_and_local(is_local, enabled)?;
    reject_conflicting_patch_params(params)?;
    let path = params
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| hermes_core::ToolError::InvalidParams("Missing 'path' parameter".into()))?;
    let edit = parse_hashline_edit(params)?;
    let absolute = crate::credential_guard::local_write_path(Path::new(path))
        .unwrap_or_else(|| std::path::PathBuf::from(path));
    let guard = crate::credential_guard::CredentialGuard::new();
    guard.check_write_access(&absolute, "")?;
    let lock = hermes_core::file_edit::file_edit_lock(&absolute).await;
    let _guard = lock.lock().await;
    let current = read_regular_file_bounded_no_follow(&absolute, path, MAX_HASHLINE_PATCH_BYTES)?;
    let updated = apply_hashline_edit(&current, &edit)
        .map_err(|err| hermes_core::ToolError::InvalidParams(err.to_string()))?;
    guard.check_write_access(&absolute, &updated)?;
    hermes_config::atomic_write_bytes_no_follow(&absolute, updated.as_bytes(), None)
        .map_err(|e| io_exec_err("write", path, e))?;
    Ok(serde_json::json!({
        "addressing": "hashline",
        "path": path,
        "file_revision": file_revision(updated.as_bytes()),
        "status": "ok",
    })
    .to_string())
}

#[cfg(test)]
#[path = "hashline_tests.rs"]
mod tests;
