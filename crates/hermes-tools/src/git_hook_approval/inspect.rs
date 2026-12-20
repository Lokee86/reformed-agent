use std::fs::OpenOptions;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Instant;

use sha2::{Digest, Sha256};

use crate::git_checkpoint::limits::{run_git_bounded, CheckpointLimits, MAX_META_STDOUT_BYTES};

use super::{DetectedHook, GitContext, MAX_HOOK_BYTES};

const SANITIZED_GIT_ENV_KEYS: &[&str] = &[
    "GIT_CONFIG",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
];

pub(super) fn canonical(path: &Path) -> Result<PathBuf, String> {
    let path = path
        .canonicalize()
        .map_err(|err| format!("cannot resolve {}: {err}", path.display()))?;
    if path.to_str().is_none_or(|p| p.contains(['\r', '\n'])) {
        return Err("cannot represent Git path unambiguously".into());
    }
    Ok(path)
}

pub(super) fn resolve_hooks_dir(
    ctx: GitContext<'_>,
    base_dir: &Path,
    common_dir: &Path,
) -> Result<PathBuf, String> {
    let output = inspect_git(
        ctx,
        &[
            "config",
            "--includes",
            "--null",
            "--get",
            "--path",
            "core.hooksPath",
        ],
    )?;
    if !output.stderr.is_empty() {
        return Err("cannot resolve core.hooksPath without diagnostics".into());
    }
    if output.status.success() {
        let raw = std::str::from_utf8(&output.stdout).map_err(|_| "non-UTF-8 hooks path")?;
        let path = raw
            .strip_suffix('\0')
            .filter(|p| !p.is_empty() && !p.contains(['\0', '\r', '\n']))
            .ok_or("empty or malformed core.hooksPath")?;
        let dir = base_dir.join(path);
        #[cfg(windows)]
        if !matches!(dir.components().next(), Some(std::path::Component::Prefix(prefix))
            if matches!(prefix.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
            || !dir.is_absolute()
        {
            return Err("unsupported Windows hooks directory".into());
        }
        return Ok(dir);
    }
    if output.status.code() == Some(1) && output.stdout.is_empty() {
        return Ok(common_dir.join("hooks"));
    }
    Err("git config core.hooksPath failed".into())
}

// Refuse redirected ancestors before opening a hook. This check can race,
// so it is only a diagnostic inside the caller's trusted inspection boundary.
pub(super) fn check_hooks_dir(dir: &Path) -> Result<(), String> {
    let mut path = PathBuf::new();
    for component in dir.components() {
        if component == std::path::Component::ParentDir {
            return Err("parent traversal in hooks directory".into());
        }
        path.push(component);
        if !matches!(component, std::path::Component::Normal(_)) {
            continue;
        }
        let meta = match path.symlink_metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.to_string()),
        };
        if !meta.is_dir() || is_windows_reparse_point(&meta) {
            return Err("hooks directory contains a link or non-directory".into());
        }
    }
    Ok(())
}

fn is_windows_reparse_point(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

pub(super) fn inspect_hook_file(path: &Path, name: &str) -> Result<Option<DetectedHook>, String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot open hook {}: {e}", path.display())),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || is_windows_reparse_point(&meta) {
        return Err(format!("hook {} is not a regular file", path.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return Ok(None);
        }
    }
    let mut reader = file.take(MAX_HOOK_BYTES.saturating_add(1));
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    let mut total: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("failed reading hook {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > MAX_HOOK_BYTES {
            return Err(format!(
                "hook {} exceeds {} byte hashing limit",
                path.display(),
                MAX_HOOK_BYTES
            ));
        }
        hasher.update(&buf[..n]);
    }

    Ok(Some(DetectedHook {
        name: name.to_string(),
        path: path.to_path_buf(),
        sha256: hex::encode(hasher.finalize()),
        size_bytes: total,
    }))
}

pub(super) fn git_command(ctx: GitContext<'_>) -> Command {
    let mut cmd = Command::new(ctx.git);
    cmd.current_dir(ctx.repo);
    for key in SANITIZED_GIT_ENV_KEYS {
        cmd.env_remove(key);
    }
    #[cfg(test)]
    super::tests::isolate_git(&mut cmd);
    cmd.args(["-c", "protocol.allow=never", "-c", "core.fsmonitor=false"]);
    cmd
}

pub(super) fn inspect_git(ctx: GitContext<'_>, args: &[&str]) -> Result<Output, String> {
    let mut cmd = git_command(ctx);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let deadline = Instant::now() + CheckpointLimits::default().command_timeout;
    run_git_bounded(cmd, None, deadline, MAX_META_STDOUT_BYTES).map_err(|e| e.to_string())
}

pub(super) fn run_git(ctx: GitContext<'_>, args: &[&str]) -> Result<String, String> {
    let output = inspect_git(ctx, args)?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err("unable to establish repository identity".into());
    }
    String::from_utf8(output.stdout).map_err(|_| "non-UTF-8 repository path".into())
}

pub(super) fn single_path(raw: &str) -> Result<&Path, String> {
    if raw.contains('\r') {
        return Err("ambiguous carriage return in Git path".into());
    }
    let mut lines = raw.lines();
    match (lines.next(), lines.next()) {
        (Some(path), None) if Path::new(path).is_absolute() => Ok(Path::new(path)),
        _ => Err("expected one absolute Git path".into()),
    }
}

pub(super) fn parse_rev_parse_dirs(rev: &str) -> Result<(PathBuf, PathBuf, bool), String> {
    let mut lines = rev.split_terminator('\n');
    let common = single_path(lines.next().unwrap_or_default())?;
    let git_dir = single_path(lines.next().unwrap_or_default())?;
    let bare = match (lines.next(), lines.next()) {
        (Some("true"), None) => true,
        (Some("false"), None) => false,
        _ => return Err("unexpected git rev-parse output while resolving hooks".into()),
    };
    Ok((canonical(common)?, canonical(git_dir)?, bare))
}
