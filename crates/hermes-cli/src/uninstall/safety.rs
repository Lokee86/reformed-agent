//! Low-level fail-closed filesystem safety primitives for `reformed uninstall`:
//! raw-byte `state.db*` family matching, canonicalised platform protected-path
//! guards, fail-closed Linux `/proc/self/mountinfo` parsing (with octal escape
//! decoding), and preflight mount/boundary tree scanning.

#[cfg(any(unix, test))]
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use hermes_core::AgentError;

pub(super) const MAX_RECURSION_DEPTH: usize = 128;

pub(super) const REFORMED_INSTALL_MARKER: &str = ".reformed-install";
pub(super) const REFORMED_INSTALL_CONTENT: &str = "reformed-agent\n";
pub(super) const REFORMED_HOME_NAMES: &[&str] = &[".reformed-agent", ".hermes-agent-ultra"];

pub(super) const FOREIGN_PROJECT_MARKERS: &[&str] = &[
    ".git",
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "go.mod",
];

const PRESERVED_USER_DATA_EXACT: &[&str] = &[
    REFORMED_INSTALL_MARKER,
    "profiles",
    "skills",
    "sessions",
    ".env",
    "vault.json",
    "vault.enc",
    "auth.json",
    "credentials.json",
    "lumio_token.json",
];

#[cfg(unix)]
const PROTECTED_SYSTEM_PREFIXES: &[&str] = &[
    "/bin",
    "/boot",
    "/dev",
    "/etc",
    "/lib",
    "/lib64",
    "/proc",
    "/root",
    "/sbin",
    "/sys",
    "/usr",
    "/System",
    "/Library",
    "/Applications",
];

#[cfg(unix)]
const PROTECTED_EXACT_ROOTS: &[&str] = &[
    "/home", "/opt", "/run", "/srv", "/tmp", "/var", "/Users", "/Volumes",
];

pub(super) fn name_matches(entry: &OsStr, expected: &str) -> bool {
    let Some(s) = entry.to_str() else {
        return false;
    };
    #[cfg(any(windows, target_os = "macos"))]
    {
        s.eq_ignore_ascii_case(expected)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        s == expected
    }
}

/// Raw-byte matching for the `state.db*` SQLite family (`state.db`,
/// `state.db-*`, `state.db.*`) without requiring UTF-8 conversion.
pub(super) fn is_state_db_family(name: &OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    const PREFIX: &[u8] = b"state.db";
    if bytes.len() < PREFIX.len() {
        return false;
    }
    if !bytes[..PREFIX.len()]
        .iter()
        .zip(PREFIX)
        .all(|(a, b)| a.to_ascii_lowercase() == *b)
    {
        return false;
    }
    bytes.len() == PREFIX.len() || matches!(bytes[PREFIX.len()], b'-' | b'.')
}

pub(super) fn is_preserved_entry(name: &OsStr) -> bool {
    is_state_db_family(name)
        || name.to_str().is_some_and(|s| {
            PRESERVED_USER_DATA_EXACT
                .iter()
                .any(|p| s.eq_ignore_ascii_case(p))
        })
}

/// Canonicalises an existing path, returning `Ok(None)` only when the path does
/// not exist and failing closed on unexpected permission or I/O errors.
pub(super) fn try_resolve_existing(path: &Path) -> Result<Option<PathBuf>, AgentError> {
    match fs::canonicalize(path) {
        Ok(canon) => Ok(Some(canon)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(AgentError::Config(format!(
            "Refusing to uninstall: cannot canonicalise {} ({e})",
            path.display()
        ))),
    }
}

pub(super) fn resolve_target_or_raw(path: &Path) -> Result<PathBuf, AgentError> {
    Ok(try_resolve_existing(path)?.unwrap_or_else(|| path.to_path_buf()))
}

/// Strips trailing directory separators and trailing `.` (`CurDir`) components
/// so `symlink_metadata` inspects the terminal symlink itself rather than
/// following it through `/path/to/link/` or `/path/to/link/.`.
pub(super) fn strip_trailing_curdir(path: &Path) -> PathBuf {
    path.components().collect()
}

/// Checks on Unix whether `target` or any of its ancestors shares `(dev, ino)`
/// with a protected directory (catching bind-mount aliases that `canonicalize`
/// cannot resolve back to the original mount path).
#[cfg(unix)]
pub(super) fn shares_inode_with_protected_prefix(
    target: &Path,
    protected_prefixes: &[PathBuf],
    protected_exact: &[PathBuf],
) -> Result<bool, AgentError> {
    use std::os::unix::fs::MetadataExt;
    let target_meta = fs::metadata(target).map_err(|e| io_err(target, e))?;
    let target_id = (target_meta.dev(), target_meta.ino());
    let mut exact_ids = HashSet::new();
    for p in protected_exact {
        if let Ok(m) = fs::metadata(p) {
            exact_ids.insert((m.dev(), m.ino()));
        }
    }
    if exact_ids.contains(&target_id) {
        return Ok(true);
    }
    let mut prefix_ids = HashSet::new();
    for p in protected_prefixes {
        if let Ok(m) = fs::metadata(p) {
            prefix_ids.insert((m.dev(), m.ino()));
        }
    }
    for anc in target.ancestors() {
        if fs::metadata(anc).is_ok_and(|m| prefix_ids.contains(&(m.dev(), m.ino()))) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(unix)]
pub(super) fn protected_unix_prefix_paths(user_home: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = PROTECTED_SYSTEM_PREFIXES
        .iter()
        .map(PathBuf::from)
        .collect();
    out.push(user_home.join(".hermes"));
    out
}

#[cfg(unix)]
pub(super) fn protected_unix_exact_paths(user_home: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = PROTECTED_EXACT_ROOTS.iter().map(PathBuf::from).collect();
    out.push(user_home.to_path_buf());
    out
}

pub(super) use crate::source_tree::is_symlink_or_reparse;

#[cfg(unix)]
pub(super) fn is_protected_system_path(resolved: &Path) -> Result<bool, AgentError> {
    for root in PROTECTED_SYSTEM_PREFIXES {
        let root_path = Path::new(root);
        if resolved == root_path
            || resolved.starts_with(root_path)
            || root_path.starts_with(resolved)
        {
            return Ok(true);
        }
        if let Some(canon) = try_resolve_existing(root_path)? {
            if resolved == canon || resolved.starts_with(&canon) || canon.starts_with(resolved) {
                return Ok(true);
            }
        }
    }
    for root in PROTECTED_EXACT_ROOTS {
        let root_path = Path::new(root);
        if resolved == root_path
            || try_resolve_existing(root_path)?.is_some_and(|canon| resolved == canon)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(windows)]
fn normalize_windows_str(path: &Path) -> String {
    path.to_string_lossy()
        .trim_start_matches(r"\\?\")
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\")
        .to_ascii_lowercase()
}

#[cfg(windows)]
fn normalize_windows_existing_or_raw(path: &Path) -> Result<String, AgentError> {
    Ok(normalize_windows_str(&resolve_target_or_raw(path)?))
}

#[cfg(windows)]
pub(super) fn is_protected_system_path(resolved: &Path) -> Result<bool, AgentError> {
    let norm = normalize_windows_existing_or_raw(resolved)?;
    let b = norm.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return Ok(true);
    }
    let drive = std::env::var("SystemDrive")
        .unwrap_or_else(|_| "C:".to_string())
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase();
    let mut protected_prefixes = vec![
        normalize_windows_existing_or_raw(Path::new(&format!(r"{drive}\Windows")))?,
        normalize_windows_existing_or_raw(Path::new(&format!(r"{drive}\Program Files")))?,
        normalize_windows_existing_or_raw(Path::new(&format!(r"{drive}\Program Files (x86)")))?,
        normalize_windows_existing_or_raw(Path::new(&format!(r"{drive}\ProgramData")))?,
    ];
    for env_key in [
        "SystemRoot",
        "WINDIR",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
    ] {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let p = normalize_windows_existing_or_raw(Path::new(trimmed))?;
                if !p.is_empty() && !protected_prefixes.contains(&p) {
                    protected_prefixes.push(p);
                }
            }
        }
    }
    let protected_exact = [
        normalize_windows_existing_or_raw(Path::new(&format!(r"{drive}\Users")))?,
        normalize_windows_existing_or_raw(Path::new(&format!(r"{drive}\Temp")))?,
    ];
    let norm_slash = format!(r"{norm}\");
    Ok(protected_prefixes
        .iter()
        .any(|p| norm == *p || norm.starts_with(&format!(r"{p}\")) || p.starts_with(&norm_slash))
        || protected_exact.contains(&norm))
}

#[cfg(target_os = "linux")]
pub(super) use super::mounts::load_linux_mount_entries;
#[cfg(all(test, target_os = "linux"))]
pub(super) use super::mounts::load_mount_entries_from;
#[cfg(any(target_os = "linux", test))]
pub(super) use super::mounts::{backing_path_aliases_protected, path_is_linux_mount};
#[cfg(test)]
pub(super) use super::mounts::{parse_mountinfo_entries, parse_mountinfo_targets};

pub(super) fn io_err(path: &Path, e: std::io::Error) -> AgentError {
    AgentError::Io(format!("Uninstall I/O error on {}: {e}", path.display()))
}

/// Shared boundary, device and Linux mount/bind-mount verification for every
/// non-symlink filesystem entry (both directories and regular files).
pub(super) fn verify_entry_boundary(
    path: &Path,
    meta: &fs::Metadata,
    boundary: &Path,
    #[cfg(unix)] root_dev: u64,
    #[cfg(any(target_os = "linux", test))] mounts: &HashSet<Vec<u8>>,
) -> Result<(), AgentError> {
    let resolved = fs::canonicalize(path).map_err(|e| io_err(path, e))?;
    if !resolved.starts_with(boundary) {
        return Err(AgentError::Config(format!(
            "Refusing to remove {}: target escapes validated installation boundary {}",
            path.display(),
            boundary.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != root_dev {
            return Err(AgentError::Config(format!(
                "Refusing to traverse mount boundary at {}",
                path.display()
            )));
        }
    }
    #[cfg(any(target_os = "linux", test))]
    if path_is_linux_mount(&resolved, mounts) {
        return Err(AgentError::Config(format!(
            "Refusing to traverse mount or bind-mount boundary at {}",
            path.display()
        )));
    }
    let _ = meta;
    Ok(())
}

/// Preflight safety scan across the entire non-symlink/non-reparse tree before
/// any deletion occurs so a nested mount boundary (dir or regular-file bind
/// mount) or escape refuses cleanly without leaving a partially removed directory.
pub(super) fn preflight_scan_tree(
    path: &Path,
    boundary: &Path,
    depth: usize,
    #[cfg(unix)] root_dev: u64,
    #[cfg(any(target_os = "linux", test))] mounts: &HashSet<Vec<u8>>,
) -> Result<(), AgentError> {
    if depth > MAX_RECURSION_DEPTH {
        return Err(AgentError::Config(format!(
            "Refusing to uninstall: directory tree exceeds maximum depth ({MAX_RECURSION_DEPTH}) at {}",
            path.display()
        )));
    }
    for entry in fs::read_dir(path).map_err(|e| io_err(path, e))? {
        let child = entry.map_err(|e| io_err(path, e))?.path();
        let meta = fs::symlink_metadata(&child).map_err(|e| io_err(&child, e))?;
        if is_symlink_or_reparse(&meta) {
            continue;
        }
        verify_entry_boundary(
            &child,
            &meta,
            boundary,
            #[cfg(unix)]
            root_dev,
            #[cfg(any(target_os = "linux", test))]
            mounts,
        )?;
        if meta.is_dir() {
            preflight_scan_tree(
                &child,
                boundary,
                depth + 1,
                #[cfg(unix)]
                root_dev,
                #[cfg(any(target_os = "linux", test))]
                mounts,
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "safety_tests.rs"]
mod tests;
