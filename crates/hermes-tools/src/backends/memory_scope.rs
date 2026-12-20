//! Trusted workspace binding, strict project-memory path containment and profile-local
//! keyed HMAC-SHA-256 provenance hashing (zero extra dependencies, MIT-licensed).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use hermes_core::ToolError;
use sha2::{Digest, Sha256};

/// Version tag for keyed HMAC-SHA-256 excerpt digests in [`super::memory_store::MemoryProvenance`].
pub const PROVENANCE_HMAC_VERSION: u8 = 1;

const PROJECT_HERMES_DIR: &str = ".hermes";
const PROJECT_MEMORY_SUBDIR: &str = "project-memory";
const PROVENANCE_KEY_FILE: &str = ".provenance.key";

/// Immutable trusted workspace authority established once for a session.
///
/// Project-scoped memory must never fall back to `std::env::current_dir()` or accept an
/// arbitrary root path supplied by the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceBinding {
    workspace_id: String,
    canonical_root: PathBuf,
}

fn io_err(action: &str, path: &Path, e: impl std::fmt::Display) -> ToolError {
    ToolError::ExecutionFailed(format!("{action} '{}': {e}", path.display()))
}

impl WorkspaceBinding {
    /// Validates `root` as an existing, non-symlink directory and binds its canonical path.
    pub fn bind(root: &Path) -> Result<Self, ToolError> {
        let meta = std::fs::symlink_metadata(root)
            .map_err(|e| io_err("Workspace root inaccessible", root, e))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(ToolError::ExecutionFailed(format!(
                "Workspace root '{}' must be a real directory (symlinks are refused)",
                root.display()
            )));
        }
        let canonical_root =
            std::fs::canonicalize(root).map_err(|e| io_err("Failed to canonicalize", root, e))?;
        let digest = Sha256::digest(canonical_root.to_string_lossy().as_bytes());
        let workspace_id = hex_encode(&digest[..8]);
        Ok(Self {
            workspace_id,
            canonical_root,
        })
    }

    #[must_use]
    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    #[must_use]
    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    /// Verifies that every existing component from `canonical_root` down to `rel` is free of
    /// traversal (`..`), absolute prefixes and symbolic links.
    pub fn resolve_strict_relative(&self, rel: &Path) -> Result<PathBuf, ToolError> {
        let mut cur = self.canonical_root.clone();
        for comp in rel.components() {
            match comp {
                Component::Normal(seg) => {
                    cur.push(seg);
                    if std::fs::symlink_metadata(&cur)
                        .is_ok_and(|meta| meta.file_type().is_symlink())
                    {
                        return Err(io_err(
                            "Refusing symlink inside project memory",
                            &cur,
                            "symlink",
                        ));
                    }
                }
                _ => {
                    return Err(ToolError::InvalidParams(format!(
                        "Path '{}' escapes workspace containment",
                        rel.display()
                    )));
                }
            }
        }
        Ok(cur)
    }
}

/// Ensures `<workspace>/.hermes/project-memory` exists with restrictive permissions and a
/// `.gitignore` (`*`) so project memory stays private/untracked by default.
pub fn ensure_private_project_memory_dir(binding: &WorkspaceBinding) -> Result<PathBuf, ToolError> {
    let hermes_dir = binding.resolve_strict_relative(Path::new(PROJECT_HERMES_DIR))?;
    create_private_dir_checked(&hermes_dir)?;
    let mem_dir = binding
        .resolve_strict_relative(&Path::new(PROJECT_HERMES_DIR).join(PROJECT_MEMORY_SUBDIR))?;
    create_private_dir_checked(&mem_dir)?;
    let gitignore_rel = Path::new(PROJECT_HERMES_DIR)
        .join(PROJECT_MEMORY_SUBDIR)
        .join(".gitignore");
    let gitignore = binding.resolve_strict_relative(&gitignore_rel)?;
    let needs_gitignore = match read_regular_file_nofollow(&gitignore)? {
        Some(existing) => !existing.lines().any(|line| line.trim() == "*"),
        None => true,
    };
    if needs_gitignore {
        write_private_atomic(&gitignore, b"*\n")?;
    }
    Ok(mem_dir)
}

fn validate_opened_regular(file: &File, path: &Path) -> Result<(), ToolError> {
    let meta = file
        .metadata()
        .map_err(|e| io_err("Failed to stat opened memory file", path, e))?;
    if !meta.is_file() {
        return Err(io_err(
            "Opened memory path is not a regular file",
            path,
            "invalid type",
        ));
    }
    Ok(())
}

fn map_open_error(path: &Path, err: std::io::Error) -> Result<Option<String>, ToolError> {
    if err.kind() == std::io::ErrorKind::NotFound {
        Ok(None)
    } else {
        Err(io_err("Failed to open memory file", path, err))
    }
}

/// Reads `path` as UTF-8 only if it is a regular non-symlink file, refusing symlinks, FIFOs and
/// device nodes before open (plus `O_NOFOLLOW | O_NONBLOCK` on Unix and post-open `is_file()`
/// validation to close TOCTOU swaps). Returns `Ok(None)` if absent.
pub fn read_regular_file_nofollow(path: &Path) -> Result<Option<String>, ToolError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(io_err("Refusing symlinked memory file", path, "symlink"));
        }
        Ok(meta) if !meta.is_file() => {
            return Err(io_err(
                "Memory path is not a regular file",
                path,
                "invalid type",
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err("Failed to inspect memory file", path, e)),
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = match opts.open(path) {
        Ok(f) => f,
        Err(e) => return map_open_error(path, e),
    };
    validate_opened_regular(&file, path)?;
    let mut raw = String::new();
    std::io::Read::read_to_string(&mut file, &mut raw)
        .map_err(|e| io_err("Failed to read memory file", path, e))?;
    Ok(Some(raw))
}

/// Returns the strict project memory file path `<workspace>/.hermes/project-memory/MEMORY.md`
/// without creating directories, rejecting any symlink along the path.
pub fn existing_project_memory_file(
    binding: &WorkspaceBinding,
) -> Result<Option<PathBuf>, ToolError> {
    let rel = Path::new(PROJECT_HERMES_DIR)
        .join(PROJECT_MEMORY_SUBDIR)
        .join("MEMORY.md");
    let path = binding.resolve_strict_relative(&rel)?;
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => Ok(Some(path)),
        Ok(_) => Err(io_err(
            "Project memory path is not a regular file",
            &path,
            "invalid type",
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err("Failed to inspect project memory file", &path, e)),
    }
}

fn create_private_dir_checked(dir: &Path) -> Result<(), ToolError> {
    let existed = match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(io_err(
                "Refusing symlink in project memory directory",
                dir,
                "symlink",
            ));
        }
        Ok(meta) if meta.is_dir() => true,
        Ok(_) => return Err(io_err("Non-directory obstruction", dir, "not a directory")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(io_err("Failed to inspect directory", dir, e)),
    };
    if !existed {
        std::fs::create_dir(dir).map_err(|e| io_err("Failed to create directory", dir, e))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| io_err("Failed to set private directory permissions", dir, e))?;
    }
    Ok(())
}

fn tag_io(op: &'static str) -> impl FnOnce(std::io::Error) -> (&'static str, std::io::Error) {
    move |e| (op, e)
}

/// Atomically writes `bytes` to `target` with owner-only permissions on Unix, refusing any
/// existing symlink at `target`.
pub fn write_private_atomic(target: &Path, bytes: &[u8]) -> Result<(), ToolError> {
    if std::fs::symlink_metadata(target).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(io_err("Refusing to overwrite symlink", target, "symlink"));
    }
    let parent = target
        .parent()
        .ok_or_else(|| io_err("Path has no parent directory", target, "missing parent"))?;
    let tmp_name = format!(
        ".{}.{}.tmp",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("memory"),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = parent.join(tmp_name);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp_path)
        .map_err(|e| io_err("Failed to create temp file", &tmp_path, e))?;
    let publish = (|| -> Result<(), (&'static str, std::io::Error)> {
        file.write_all(bytes)
            .map_err(tag_io("Failed to write temp file"))?;
        file.sync_all()
            .map_err(tag_io("Failed to sync temp file"))?;
        drop(file);
        std::fs::rename(&tmp_path, target).map_err(tag_io("Failed to publish"))
    })();
    if let Err((op, e)) = publish {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(io_err(op, target, e));
    }
    Ok(())
}

/// Acquires an exclusive cross-process OS lock file inside `dir`.
pub fn acquire_store_lock(dir: &Path) -> Result<File, ToolError> {
    std::fs::create_dir_all(dir).map_err(|e| io_err("Failed to create", dir, e))?;
    let lock_path = dir.join("memory.lock");
    if std::fs::symlink_metadata(&lock_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(io_err(
            "Refusing symlinked lock file",
            &lock_path,
            "symlink",
        ));
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&lock_path)
        .map_err(|e| io_err("Failed to open lock", &lock_path, e))?;
    file.lock()
        .map_err(|e| io_err("Failed to lock", &lock_path, e))?;
    Ok(file)
}

/// Profile-local 32-byte secret used to compute dictionary-resistant keyed HMAC-SHA-256
/// excerpt digests for memory provenance traces.
#[derive(Clone)]
pub struct ProvenanceKey {
    bytes: [u8; 32],
    key_id: String,
}

impl ProvenanceKey {
    /// Loads or creates the owner-only provenance key inside `dir`.
    pub fn load_or_create(dir: &Path) -> Result<Self, ToolError> {
        std::fs::create_dir_all(dir).map_err(|e| io_err("Failed to create", dir, e))?;
        let key_path = dir.join(PROVENANCE_KEY_FILE);
        let bytes = match std::fs::read(&key_path) {
            Ok(raw) if raw.len() == 32 => {
                let mut arr = [0u8; 32];
                arr.copy_from_slice(&raw);
                arr
            }
            _ => {
                let mut arr = [0u8; 32];
                arr[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
                arr[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
                write_private_atomic(&key_path, &arr)?;
                arr
            }
        };
        let key_id = hex_encode(&Sha256::digest(bytes)[..4]);
        Ok(Self { bytes, key_id })
    }

    #[must_use]
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    /// Computes RFC 2104 HMAC-SHA-256 hex digest over `data` using this profile's secret key.
    #[must_use]
    pub fn hmac_sha256_hex(&self, data: &[u8]) -> String {
        let mut ipad = [0x36u8; 64];
        let mut opad = [0x5cu8; 64];
        for (i, &b) in self.bytes.iter().enumerate() {
            ipad[i] ^= b;
            opad[i] ^= b;
        }
        let mut inner = Sha256::new();
        inner.update(ipad);
        inner.update(data);
        let inner_hash = inner.finalize();

        let mut outer = Sha256::new();
        outer.update(opad);
        outer.update(inner_hash);
        hex_encode(&outer.finalize())
    }
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(all(test, unix))]
mod unix_error_tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn create_private_dir_and_nofollow_read_cover_symlink_dir_and_eacces_branches() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path().join("real");
        std::fs::create_dir(&target_dir).unwrap();
        let link_dir = tmp.path().join("link_dir");
        symlink(&target_dir, &link_dir).unwrap();
        assert!(create_private_dir_checked(&link_dir).is_err());

        // Non-regular path (directory) rejected before open and by post-open validator.
        assert!(read_regular_file_nofollow(&target_dir).is_err());
        let dir_handle = File::open(&target_dir).unwrap();
        assert!(validate_opened_regular(&dir_handle, &target_dir).is_err());
        assert_eq!(
            map_open_error(
                &target_dir,
                std::io::Error::from(std::io::ErrorKind::NotFound)
            )
            .unwrap(),
            None
        );

        // Non-searchable parent directory triggers symlink_metadata EACCES in both helpers.
        let locked = tmp.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(create_private_dir_checked(&locked.join("child")).is_err());
        assert!(read_regular_file_nofollow(&locked.join("child")).is_err());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

        // Unreadable file triggers open EACCES in read_regular_file_nofollow.
        let unreadable = tmp.path().join("unreadable.md");
        std::fs::write(&unreadable, "secret").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(read_regular_file_nofollow(&unreadable).is_err());
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}
