//! Low-level filesystem, locking, and validation primitives for write receipts.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

use super::{
    RecoveryReceiptError, MAX_CACHED_RESULT_BYTES, MAX_ID_LEN, MAX_JOURNAL_BYTES, MAX_TEXT_CHARS,
};

#[cfg(windows)]
const LOCK_OPEN_FLAGS: u32 = 0x0020_0000; // FILE_FLAG_OPEN_REPARSE_POINT

pub(super) fn check_journal_size(bytes: u64) -> Result<(), RecoveryReceiptError> {
    if bytes > MAX_JOURNAL_BYTES {
        return Err(RecoveryReceiptError::Io(format!(
            "write receipt journal exceeds {MAX_JOURNAL_BYTES} byte limit"
        )));
    }
    Ok(())
}

pub(super) fn read_regular_bounded_file(
    path: &Path,
    max_bytes: u64,
    label: &str,
) -> Result<Option<Vec<u8>>, RecoveryReceiptError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(RecoveryReceiptError::Io(err.to_string())),
    };
    if !meta.is_file() || is_redirect(&meta) {
        return Err(RecoveryReceiptError::Io(format!(
            "{label} must be a regular non-symlink file"
        )));
    }
    if meta.len() > max_bytes {
        return Err(RecoveryReceiptError::Io(format!(
            "{label} exceeds {max_bytes} byte limit"
        )));
    }
    fs::read(path)
        .map(Some)
        .map_err(|e| RecoveryReceiptError::Io(e.to_string()))
}

pub(super) fn read_cached_result(path: &Path) -> Result<Option<String>, RecoveryReceiptError> {
    let Some(bytes) = read_regular_bounded_file(
        path,
        MAX_CACHED_RESULT_BYTES as u64,
        "cached receipt result",
    )?
    else {
        return Ok(None);
    };
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|e| RecoveryReceiptError::CorruptJournal(e.to_string()))
}

pub(super) fn write_atomic_file(
    target: &Path,
    tmp_prefix: &str,
    payload: &[u8],
) -> Result<(), RecoveryReceiptError> {
    let tmp = target.with_file_name(format!(
        ".{tmp_prefix}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    if let Err(err) = write_and_rename_temp(&tmp, target, payload) {
        let _ = fs::remove_file(&tmp);
        return Err(RecoveryReceiptError::Io(err.to_string()));
    }
    Ok(())
}

fn create_dir_if_missing(link: &Path) -> std::io::Result<()> {
    match fs::create_dir(link) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(std::io::Error::new(
            e.kind(),
            format!("create receipt directory: {e}"),
        )),
    }
}

fn prepare_dir_link(link: &Path, create: bool) -> std::io::Result<()> {
    if create {
        create_dir_if_missing(link)?;
    }
    let meta = fs::symlink_metadata(link)?;
    if !meta.is_dir() || is_redirect(&meta) {
        return Err(std::io::Error::other("invalid receipt journal directory"));
    }
    if create {
        // A previous writer may have stopped between mkdir and the parent sync.
        sync_parent_dir(link)?;
    }
    Ok(())
}

pub(super) fn ensure_journal_dir(journal_path: &Path, create: bool) -> std::io::Result<&Path> {
    let dir = journal_path.parent().ok_or(ErrorKind::InvalidInput)?;
    let sessions = dir.parent().ok_or(ErrorKind::InvalidInput)?;
    for link in [sessions, dir] {
        prepare_dir_link(link, create)?;
    }
    Ok(dir)
}

// Lock a stable sibling, not the JSON file that each save replaces. Keep
// the handle alive from before load_records through the directory sync.
pub(super) fn open_journal_lock(journal_path: &Path) -> Result<fs::File, RecoveryReceiptError> {
    let io = |e: std::io::Error| RecoveryReceiptError::Io(e.to_string());
    let parent = ensure_journal_dir(journal_path, true).map_err(io)?;
    set_owner_only_dir(parent)?;

    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    opts.mode(0o600).custom_flags(no_follow(libc::O_NONBLOCK));
    #[cfg(windows)]
    opts.custom_flags(LOCK_OPEN_FLAGS);
    let lock = opts.open(journal_path.with_extension("lock")).map_err(io)?;
    let meta = lock.metadata().map_err(io)?;
    if !meta.is_file() || is_redirect(&meta) {
        return Err(RecoveryReceiptError::Io(
            "journal lock must be a regular file".to_string(),
        ));
    }
    lock.lock().map_err(io)?;
    Ok(lock)
}

#[cfg(unix)]
pub(super) fn no_follow(flags: i32) -> i32 {
    flags | libc::O_NOFOLLOW
}

#[cfg(any(windows, test))]
pub(super) fn is_reparse_point(attributes: u32) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub(super) fn is_redirect(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        is_reparse_point(meta.file_attributes())
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

pub(super) fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut opts = OpenOptions::new();
    #[cfg(not(windows))]
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(no_follow(libc::O_DIRECTORY));
    #[cfg(windows)]
    // Directory access and backup semantics, as for the turn checkpoint journal.
    opts.access_mode(0x0010_0083).custom_flags(0x0220_0000);
    opts.open(dir)?.sync_all()
}

pub(super) fn write_and_rename_temp(
    tmp: &Path,
    target: &Path,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(tmp)?;
    file.write_all(payload)?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, target)?;
    sync_parent_dir(target)
}

#[cfg(unix)]
pub(super) fn set_owner_only_dir(dir: &Path) -> Result<(), RecoveryReceiptError> {
    use std::os::unix::fs::PermissionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(no_follow(libc::O_DIRECTORY))
        .open(dir)
        .and_then(|file| file.set_permissions(fs::Permissions::from_mode(0o700)))
        .map_err(|e| RecoveryReceiptError::Io(e.to_string()))
}

#[cfg(not(unix))]
pub(super) fn set_owner_only_dir(_dir: &Path) -> Result<(), RecoveryReceiptError> {
    Ok(())
}

pub(super) fn validate_identifier(
    field: &'static str,
    raw: &str,
) -> Result<String, RecoveryReceiptError> {
    if raw.is_empty() || raw.len() > MAX_ID_LEN {
        return Err(RecoveryReceiptError::InvalidIdentifier {
            field,
            detail: format!("must be 1..={MAX_ID_LEN} bytes"),
        });
    }
    if raw == "." || raw.contains("..") {
        return Err(RecoveryReceiptError::InvalidIdentifier {
            field,
            detail: "path traversal segments are forbidden".to_string(),
        });
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(RecoveryReceiptError::InvalidIdentifier {
            field,
            detail: "contains disallowed characters".to_string(),
        });
    }
    Ok(raw.to_string())
}

pub(super) fn sanitize_bounded_text(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    cleaned.trim().chars().take(MAX_TEXT_CHARS).collect()
}
