//! Filesystem locking, symlink/reparse checks and atomic CAS persistence for `STATE.md`.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use super::{
    is_valid_session_id, normalise_body, parse_verified_state_bytes, sha256_hex, ExplicitStateDoc,
    MAX_BODY_BYTES, MAX_STATE_FILE_BYTES, STATE_SCHEMA_VERSION,
};

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn reject_symlink_ancestors(path: &Path) -> Result<(), String> {
    let mut cur = path.parent();
    for _ in 0..2 {
        let Some(dir) = cur else { break };
        match fs::symlink_metadata(dir) {
            Ok(meta) if is_symlink_or_reparse(&meta) => {
                return Err(format!(
                    "refusing symlinked STATE.md parent directory: {}",
                    dir.display()
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "cannot inspect STATE.md parent directory {}: {e}",
                    dir.display()
                ));
            }
        }
        cur = dir.parent();
    }
    Ok(())
}

/// OS-managed advisory lock guard on `.STATE.md.lock`. The lockfile is never
/// unlinked on drop so there is no unlink-vs-recreate race and abrupt process
/// termination releases the OS lock automatically without leaving stale locks.
struct StateLockGuard {
    _file: fs::File,
}

impl StateLockGuard {
    fn open_lock_file_rw(parent: &Path) -> Result<fs::File, String> {
        let lock_path = parent.join(".STATE.md.lock");
        if let Ok(meta) = fs::symlink_metadata(&lock_path) {
            if is_symlink_or_reparse(&meta) {
                return Err("refusing symlinked STATE.md lock file".to_string());
            }
        }
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("cannot open STATE.md lock file: {e}"))
    }

    fn acquire_exclusive(parent: &Path) -> Result<Self, String> {
        let file = Self::open_lock_file_rw(parent)?;
        file.lock()
            .map_err(|e| format!("cannot acquire exclusive STATE.md lock: {e}"))?;
        Ok(Self { _file: file })
    }

    fn acquire_shared_if_present(parent: &Path) -> Result<Option<Self>, String> {
        let lock_path = parent.join(".STATE.md.lock");
        match fs::symlink_metadata(&lock_path) {
            Ok(meta) if is_symlink_or_reparse(&meta) => {
                return Err("refusing symlinked STATE.md lock file".to_string());
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("cannot inspect STATE.md lock file: {e}")),
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .open(&lock_path)
            .map_err(|e| format!("cannot open STATE.md lock file: {e}"))?;
        file.lock_shared()
            .map_err(|e| format!("cannot acquire shared STATE.md lock: {e}"))?;
        Ok(Some(Self { _file: file }))
    }
}

fn verify_opened_file_identity(pre: &fs::Metadata, post: &fs::Metadata) -> Result<(), String> {
    if !post.is_file() {
        return Err("STATE.md must be a regular file".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if post.dev() != pre.dev() || post.ino() != pre.ino() {
            return Err("STATE.md identity changed during open (TOCTOU)".to_string());
        }
    }
    let _ = pre;
    Ok(())
}

/// Reads and verifies `STATE.md` from disk under a shared OS lock when present,
/// refusing symlinks, symlinked parent directories, non-regular files and oversized payloads.
pub fn read_verified_state(
    path: &Path,
    expected_session_id: &str,
) -> Result<(ExplicitStateDoc, String), String> {
    read_verified_state_with_hook(path, expected_session_id, || {})
}

fn read_verified_state_with_hook<F: FnOnce()>(
    path: &Path,
    expected_session_id: &str,
    after_first_read: F,
) -> Result<(ExplicitStateDoc, String), String> {
    reject_symlink_ancestors(path)?;
    let lock = match path.parent() {
        Some(parent) => StateLockGuard::acquire_shared_if_present(parent)?,
        None => None,
    };
    let result = read_verified_state_unlocked(path, expected_session_id);
    after_first_read();
    if lock.is_none() {
        if let Some(_late_lock) = path
            .parent()
            .map(StateLockGuard::acquire_shared_if_present)
            .transpose()?
            .flatten()
        {
            return read_verified_state_unlocked(path, expected_session_id);
        }
    }
    result
}

fn read_verified_state_unlocked(
    path: &Path,
    expected_session_id: &str,
) -> Result<(ExplicitStateDoc, String), String> {
    reject_symlink_ancestors(path)?;
    let pre = fs::symlink_metadata(path).map_err(|e| format!("cannot stat STATE.md: {e}"))?;
    if is_symlink_or_reparse(&pre) {
        return Err("refusing to read symlink STATE.md".to_string());
    }
    if !pre.file_type().is_file() {
        return Err("STATE.md must be a regular file".to_string());
    }
    let file = fs::File::open(path).map_err(|e| format!("cannot open STATE.md: {e}"))?;
    let post = file
        .metadata()
        .map_err(|e| format!("cannot fstat STATE.md: {e}"))?;
    verify_opened_file_identity(&pre, &post)?;
    let mut bytes = Vec::new();
    file.take((MAX_STATE_FILE_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read STATE.md: {e}"))?;
    if bytes.len() > MAX_STATE_FILE_BYTES {
        return Err("STATE.md file exceeds maximum allowed size".to_string());
    }
    parse_verified_state_bytes(&bytes, expected_session_id)
}

/// Atomically writes `STATE.md` under an exclusive OS-managed per-directory lock
/// (`Some((prev_revision, prev_full_sha256))` for updates, `None` for
/// no-clobber initial creation). Enforces monotonic `revision` and
/// non-decreasing `curated_through_turn`.
pub fn write_state_cas(
    path: &Path,
    session_id: &str,
    revision: u64,
    curated_through_turn: u64,
    raw_body: &str,
    expected_prev: Option<(u64, &str)>,
) -> Result<(ExplicitStateDoc, String), String> {
    if !is_valid_session_id(session_id) {
        return Err(format!("invalid session_id: '{session_id}'"));
    }
    let body = normalise_body(raw_body);
    if body.len() > MAX_BODY_BYTES {
        return Err("STATE.md body exceeds size limit".to_string());
    }

    reject_symlink_ancestors(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| "STATE.md path has no parent directory".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("cannot create STATE.md dir: {e}"))?;
    sync_ancestors(parent)?;
    reject_symlink_ancestors(path)?;
    let _lock = StateLockGuard::acquire_exclusive(parent)?;

    match expected_prev {
        None => {
            if revision == 0 {
                return Err("initial revision must be >= 1".to_string());
            }
            if fs::symlink_metadata(path).is_ok() {
                return Err(
                    "STATE.md already exists; pass expected_prev for CAS update".to_string()
                );
            }
        }
        Some((prev_rev, prev_digest)) => {
            if revision <= prev_rev {
                return Err(format!(
                    "revision {revision} must strictly exceed previous revision {prev_rev}"
                ));
            }
            let (existing, actual_digest) = read_verified_state_unlocked(path, session_id)?;
            if existing.revision != prev_rev || actual_digest != prev_digest {
                return Err("STATE.md CAS mismatch: file changed concurrently".to_string());
            }
            if curated_through_turn < existing.curated_through_turn {
                return Err(format!(
                    "curated_through_turn {curated_through_turn} cannot regress below {}",
                    existing.curated_through_turn
                ));
            }
        }
    }

    let content_sha256 = sha256_hex(body.as_bytes());
    let rendered = format!(
        "---\nschema_version: {STATE_SCHEMA_VERSION}\nsession_id: \"{session_id}\"\nrevision: {revision}\ncurated_through_turn: {curated_through_turn}\ncontent_sha256: \"{content_sha256}\"\n---\n{body}"
    );
    let full_digest = sha256_hex(rendered.as_bytes());

    let tmp_path = parent.join(format!(
        ".STATE.md.tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let no_clobber = expected_prev.is_none();
    persist_atomic(&tmp_path, path, rendered.as_bytes(), no_clobber)?;

    Ok((
        ExplicitStateDoc {
            schema_version: STATE_SCHEMA_VERSION,
            session_id: session_id.to_string(),
            revision,
            curated_through_turn,
            content_sha256,
            body,
        },
        full_digest,
    ))
}

fn sync_ancestors(parent: &Path) -> Result<(), String> {
    let Some(grandparent) = parent.parent() else {
        return Ok(());
    };
    if let Some(root) = grandparent.parent().filter(|p| !p.as_os_str().is_empty()) {
        sync_dir(root, false)?;
    }
    sync_dir(grandparent, false)
}

fn sync_dir(dir: &Path, post_publish: bool) -> Result<(), String> {
    #[cfg(unix)]
    {
        let prefix = if post_publish {
            "published STATE.md but failed to"
        } else {
            "failed before publication to"
        };
        let handle = fs::File::open(dir)
            .map_err(|e| format!("{prefix} open directory {} for fsync: {e}", dir.display()))?;
        handle
            .sync_all()
            .map_err(|e| format!("{prefix} fsync directory {}: {e}", dir.display()))?;
    }
    #[cfg(not(unix))]
    let _ = (dir, post_publish);
    Ok(())
}

#[cfg(windows)]
fn rename_atomic(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 0u64;
    loop {
        match fs::rename(from, to) {
            Err(e) if e.kind() == ErrorKind::PermissionDenied && attempt < 9 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(25 * attempt));
            }
            result => return result,
        }
    }
}

#[cfg(not(windows))]
fn rename_atomic(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::rename(from, to)
}

fn persist_atomic(
    tmp_path: &Path,
    path: &Path,
    bytes: &[u8],
    no_clobber: bool,
) -> Result<(), String> {
    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(tmp_path);
        return Err(format!("cannot write temp STATE.md: {e}"));
    }
    let publish_res = if no_clobber {
        let link = fs::hard_link(tmp_path, path);
        let _ = fs::remove_file(tmp_path);
        link
    } else {
        rename_atomic(tmp_path, path)
    };
    if let Err(e) = publish_res {
        let _ = fs::remove_file(tmp_path);
        return Err(format!("cannot atomically persist STATE.md: {e}"));
    }
    sync_dir(path.parent().unwrap_or(Path::new(".")), true)
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn persist_atomic_reports_write_and_rename_errors_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let missing_tmp = dir.path().join("no-such-dir").join(".tmp");
        let target = dir.path().join("STATE.md");
        let err = persist_atomic(&missing_tmp, &target, b"hello", false).unwrap_err();
        assert!(err.contains("cannot write temp STATE.md"));

        let ok_tmp = dir.path().join(".ok-tmp");
        let existing_dir = dir.path().join("occupied-dir");
        fs::create_dir_all(&existing_dir).unwrap();
        fs::write(existing_dir.join("keep"), b"1").unwrap();
        let err = persist_atomic(&ok_tmp, &existing_dir, b"hello", false).unwrap_err();
        assert!(err.contains("cannot atomically persist STATE.md"));
        assert!(!ok_tmp.exists());

        persist_atomic(&ok_tmp, &target, b"hello", false).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"hello");
    }

    #[test]
    fn io_defensive_helpers_cover_identity_symlink_lock_and_sync_errors() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("a.txt");
        let f2 = dir.path().join("b.txt");
        fs::write(&f1, "a").unwrap();
        fs::write(&f2, "b").unwrap();
        let m1 = fs::metadata(&f1).unwrap();
        let m2 = fs::metadata(&f2).unwrap();
        let md = fs::metadata(dir.path()).unwrap();

        assert!(verify_opened_file_identity(&m1, &md)
            .unwrap_err()
            .contains("regular file"));
        #[cfg(unix)]
        assert!(verify_opened_file_identity(&m1, &m2)
            .unwrap_err()
            .contains("TOCTOU"));
        let _ = m2;

        // Directory at STATE.md path is refused as non-regular file.
        let dir_state = dir.path().join("as_dir");
        fs::create_dir_all(&dir_state).unwrap();
        assert!(read_verified_state(&dir_state, "s")
            .unwrap_err()
            .contains("regular file"));

        // Path with no parent and 1-level path fail/succeed cleanly without panicking.
        assert!(read_verified_state(Path::new("/"), "s").is_err());
        assert!(sync_ancestors(Path::new("/")).is_ok());
        assert!(sync_ancestors(Path::new("/nonexistent-top")).is_ok());

        // Late-appearing lockfile after unlocked read triggers a locked re-read.
        let late_dir = dir.path().join("late_lock");
        let late_state = late_dir.join("STATE.md");
        write_state_cas(&late_state, "sess-late", 1, 1, "body\n", None).unwrap();
        fs::remove_file(late_dir.join(".STATE.md.lock")).unwrap();
        let (doc, _) = read_verified_state_with_hook(&late_state, "sess-late", || {
            fs::write(late_dir.join(".STATE.md.lock"), b"").unwrap();
        })
        .unwrap();
        assert_eq!(doc.revision, 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // Non-directory ancestor triggers non-NotFound metadata error (ENOTDIR on Unix).
            let not_dir_state = f1.join("sub").join("STATE.md");
            assert!(reject_symlink_ancestors(&not_dir_state).is_err());
            assert!(StateLockGuard::acquire_shared_if_present(&f1).is_err());
            // Symlinked lockfile is refused by both reader and writer.
            let lock_dir = dir.path().join("sym_lock");
            fs::create_dir_all(&lock_dir).unwrap();
            symlink(&f1, lock_dir.join(".STATE.md.lock")).unwrap();
            assert!(StateLockGuard::acquire_exclusive(&lock_dir)
                .is_err_and(|err| err.contains("symlinked")));
            assert!(StateLockGuard::acquire_shared_if_present(&lock_dir)
                .is_err_and(|err| err.contains("symlinked")));
            // sync_ancestors propagates missing-root and missing-grandparent errors.
            assert!(sync_ancestors(&dir.path().join("no-root").join("no-gp").join("s")).is_err());
            assert!(sync_ancestors(&dir.path().join("no-gp").join("s")).is_err());

            // sync_dir distinguishes pre-publication vs post-publication errors.
            let missing = dir.path().join("missing-dir");
            assert!(sync_dir(&missing, false)
                .unwrap_err()
                .contains("failed before publication"));
            assert!(sync_dir(&missing, true)
                .unwrap_err()
                .contains("published STATE.md but failed"));
        }
        #[cfg(windows)]
        {
            let target = dir.path().join("junction_target");
            let junction = dir.path().join("junction_link");
            fs::create_dir_all(&target).unwrap();
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junction)
                .arg(&target)
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
            assert!(is_symlink_or_reparse(
                &fs::symlink_metadata(&junction).unwrap()
            ));
        }
    }
}
