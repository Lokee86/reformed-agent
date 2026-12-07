use std::ffi::{CStr, CString, OsStr};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat, CWD};
use serde_json::{json, Value};

pub(crate) use super::fs_mime::{etag, mime_type, stamp};
use super::git_validate::{load_mount_snapshot, MountSnapshot};
use super::refused_alias::opened_alias_refused;
use super::roots::{
    blocked_entry, has_refused_ancestor_id, io_refusal, is_refused_dev_ino, relative_under,
    relative_under_pinned, DevIno, Refusal, RefusedEntry, Resolved,
};

pub(crate) fn stat_id(st: &Stat) -> DevIno {
    super::roots::stat_id(st)
}

/// The largest file `read-data-url` returns (upstream's `WEBAPP_ATTACHMENT_MAX_BYTES`).
pub(crate) const DATA_URL_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// The most entries one listing returns; past it the answer says `truncated`.
pub(crate) const LIST_MAX_ENTRIES: usize = 10_000;
/// The most raw entries one listing inspects before truncating, preventing CPU exhaustion on huge
/// directories filled with hidden or blocked names.
pub(crate) const LIST_MAX_INSPECTED: usize = 50_000;

/// Folder names a listing leaves out (upstream's `_FS_READDIR_HIDDEN`).
const LIST_HIDDEN: [&str; 13] = [
    ".git",
    ".hg",
    ".svn",
    ".cache",
    ".next",
    ".turbo",
    ".venv",
    "__pycache__",
    "build",
    "dist",
    "node_modules",
    "target",
    "venv",
];

/// What a walk opened.
pub(crate) enum Opened {
    Dir(OwnedFd),
    File(std::fs::File, Stat),
}

pub(crate) fn openat(dir: impl AsFd, name: &OsStr, flags: OFlags) -> std::io::Result<OwnedFd> {
    Ok(rustix::fs::openat(
        dir,
        name,
        flags | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?)
}

fn openat_refusal(dir: impl AsFd, name: &OsStr, flags: OFlags) -> Result<OwnedFd, Refusal> {
    openat(dir, name, flags).map_err(|e| io_refusal(&e))
}

/// Real canonical path of an already-open descriptor (`/proc/self/fd/<fd>` on Linux,
/// `fcntl(F_GETPATH)` on Apple), failing closed elsewhere.
pub(crate) fn fd_real_path(fd: impl AsFd) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let link = format!("/proc/self/fd/{}", fd.as_fd().as_raw_fd());
        let raw = rustix::fs::readlink(&link, Vec::new()).ok()?;
        Some(PathBuf::from(OsStr::from_bytes(raw.as_bytes())))
    }
    #[cfg(target_vendor = "apple")]
    {
        let raw = rustix::fs::getpath(fd).ok()?;
        Some(PathBuf::from(OsStr::from_bytes(raw.as_bytes())))
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        let _ = fd;
        None
    }
}

/// Opens an absolute canonical folder by walking every component from `/` without following any
/// link, so a swapped ancestor above a working root cannot redirect the open.
pub(crate) fn open_dir_walk(path: &Path) -> Result<OwnedFd, Refusal> {
    let mut parts = path.components();
    if !matches!(parts.next(), Some(Component::RootDir)) {
        return Err(Refusal::Outside);
    }
    let mut dir = openat_refusal(CWD, OsStr::new("/"), OFlags::RDONLY | OFlags::DIRECTORY)?;
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(Refusal::Outside);
        };
        dir = openat_refusal(&dir, name, OFlags::RDONLY | OFlags::DIRECTORY).map_err(|r| {
            if r == Refusal::NotADirectory {
                Refusal::Outside
            } else {
                r
            }
        })?;
    }
    Ok(dir)
}

/// Opens a canonical folder `target` under an already-pinned root descriptor without following
/// links, verifying every intermediate directory against `refused` `(st_dev, st_ino)` identities.
#[cfg(test)]
pub(crate) fn open_dir_walk_under_with(
    root_fd: impl AsFd,
    root_path: &Path,
    case_insensitive: bool,
    target: &Path,
    refused: &[RefusedEntry],
    after_walk: impl FnOnce(),
) -> Option<OwnedFd> {
    open_dir_walk_under_inner(
        root_fd,
        root_path,
        case_insensitive,
        target,
        refused,
        after_walk,
    )
}

pub(crate) fn open_dir_walk_under(
    root_fd: impl AsFd,
    root_path: &Path,
    case_insensitive: bool,
    target: &Path,
    refused: &[RefusedEntry],
) -> Option<OwnedFd> {
    open_dir_walk_under_inner(root_fd, root_path, case_insensitive, target, refused, || {})
}

fn walked_dir_valid(
    fd: &OwnedFd,
    root_fd: impl AsFd,
    root_path: &Path,
    target: &Path,
    case_insensitive: bool,
    refused: &[RefusedEntry],
) -> Option<()> {
    let real = fd_real_path(fd)?;
    let fd_st = rustix::fs::fstat(fd).ok()?;
    let target_st = rustix::fs::statat(CWD, target, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    let refused_ids: Vec<DevIno> = refused.iter().filter_map(|r| r.dev_ino).collect();
    (relative_under_pinned(&real, root_path, &root_fd).is_some()
        && stat_id(&target_st) == stat_id(&fd_st)
        && FileType::from_raw_mode(target_st.st_mode) == FileType::Directory
        && std::fs::canonicalize(target).ok().as_ref() == Some(&real)
        && !blocked_entry(&real, refused, case_insensitive.then_some(true))
        && !has_refused_ancestor_id(&real, Some(root_path), &refused_ids))
    .then_some(())
}

fn open_dir_walk_under_inner(
    root_fd: impl AsFd,
    root_path: &Path,
    case_insensitive: bool,
    target: &Path,
    refused: &[RefusedEntry],
    after_walk: impl FnOnce(),
) -> Option<OwnedFd> {
    let rel = relative_under(target, root_path, case_insensitive)?;
    let refused_ids: Vec<DevIno> = refused.iter().filter_map(|r| r.dev_ino).collect();
    let mut owned: Option<OwnedFd> = None;
    for part in rel.components() {
        let Component::Normal(name) = part else {
            return None;
        };
        let base = owned.as_ref().map_or(root_fd.as_fd(), AsFd::as_fd);
        let next = openat(base, name, OFlags::RDONLY | OFlags::DIRECTORY).ok()?;
        let st = rustix::fs::fstat(&next).ok()?;
        if is_refused_dev_ino(stat_id(&st), &refused_ids) {
            return None;
        }
        owned = Some(next);
    }
    let fd = match owned {
        Some(fd) => fd,
        None => openat(
            &root_fd,
            OsStr::new("."),
            OFlags::RDONLY | OFlags::DIRECTORY,
        )
        .ok()?,
    };
    after_walk();
    walked_dir_valid(&fd, &root_fd, root_path, target, case_insensitive, refused)?;
    Some(fd)
}

pub(crate) fn open_validated_leaf_with(
    dir: impl AsFd,
    last: &OsStr,
    refused_ids: &[DevIno],
    after_statat: impl FnOnce(),
) -> Result<Opened, Refusal> {
    let pre = rustix::fs::statat(&dir, last, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| io_refusal(&e.into()))?;
    let pre_type = FileType::from_raw_mode(pre.st_mode);
    if pre_type == FileType::Symlink {
        return Err(Refusal::Outside);
    }
    let pre_id = stat_id(&pre);
    if is_refused_dev_ino(pre_id, refused_ids) {
        return Err(Refusal::Sensitive);
    }
    let flags = match pre_type {
        FileType::Directory => OFlags::RDONLY | OFlags::DIRECTORY,
        FileType::RegularFile => OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
        _ => return Err(Refusal::NotAFile),
    };
    after_statat();
    let fd = openat_refusal(&dir, last, flags)?;
    let st = rustix::fs::fstat(&fd).map_err(|e| io_refusal(&e.into()))?;
    if stat_id(&st) != pre_id || FileType::from_raw_mode(st.st_mode) != pre_type {
        return Err(Refusal::Outside);
    }
    if pre_type == FileType::Directory {
        Ok(Opened::Dir(fd))
    } else {
        Ok(Opened::File(std::fs::File::from(fd), st))
    }
}

fn open_validated_leaf(
    dir: impl AsFd,
    last: &OsStr,
    refused_ids: &[DevIno],
) -> Result<Opened, Refusal> {
    open_validated_leaf_with(dir, last, refused_ids, || {})
}

pub(crate) fn verify_dir_containment(
    dir: impl AsFd,
    resolved: &Resolved,
    live_refused: &[RefusedEntry],
) -> Result<(), Refusal> {
    let real = fd_real_path(&dir).ok_or(Refusal::Outside)?;
    if relative_under_pinned(&real, &resolved.root, &*resolved.root_fd).is_none() {
        return Err(Refusal::Outside);
    }
    let st = rustix::fs::fstat(&dir).map_err(|e| io_refusal(&e.into()))?;
    let id = stat_id(&st);
    let live_ids: Vec<DevIno> = live_refused.iter().filter_map(|r| r.dev_ino).collect();
    let icase = resolved.case_insensitive.then_some(true);
    if blocked_entry(&real, live_refused, icase)
        || blocked_entry(&real, &resolved.refused, icase)
        || is_refused_dev_ino(id, &live_ids)
        || is_refused_dev_ino(id, &resolved.refused_ids)
        || has_refused_ancestor_id(&real, None, &live_ids)
        || has_refused_ancestor_id(&real, Some(&resolved.root), &resolved.refused_ids)
    {
        return Err(Refusal::Sensitive);
    }
    Ok(())
}

pub(crate) fn verify_opened_containment(
    opened: &Opened,
    resolved: &Resolved,
) -> Result<(), Refusal> {
    let mounts = load_mount_snapshot(&resolved.refused);
    verify_opened_containment_with(opened, resolved, &mounts)
}

/// [`verify_opened_containment`] against the mount table `mounts`: a refused tree's mount or hard
/// link alias is refused as well.
pub(crate) fn verify_opened_containment_with(
    opened: &Opened,
    resolved: &Resolved,
    mounts: &MountSnapshot,
) -> Result<(), Refusal> {
    // A file's identity comes from the open descriptor now, never from a link count or an earlier
    // `Stat`: either can understate the links to it.
    let (fd, file) = match opened {
        Opened::Dir(fd) => (fd.as_fd(), None),
        Opened::File(file, _) => {
            let st = rustix::fs::fstat(file).map_err(|e| io_refusal(&e.into()))?;
            (file.as_fd(), Some(stat_id(&st)))
        }
    };
    verify_dir_containment(fd, resolved, &[])?;
    if opened_alias_refused(fd, file, &resolved.refused, mounts) {
        return Err(Refusal::Sensitive);
    }
    Ok(())
}

/// Opens `resolved` by walking `resolved.rel` directly from its already-pinned `root_fd` without
/// following links, after confirming the pinned root still sits at `resolved.root` and rechecking
/// opened descriptor containment afterwards. Only a folder or regular file opens; non-regular
/// entries are refused before opening.
#[cfg(test)]
pub(crate) fn open_resolved_with(
    resolved: &Resolved,
    after_walk: impl FnOnce(),
) -> Result<Opened, Refusal> {
    open_resolved_inner(resolved, after_walk)
}

pub(crate) fn open_resolved(resolved: &Resolved) -> Result<Opened, Refusal> {
    open_resolved_inner(resolved, || {})
}

fn open_resolved_inner(resolved: &Resolved, after_walk: impl FnOnce()) -> Result<Opened, Refusal> {
    if fd_real_path(&resolved.root_fd).as_deref() != Some(&resolved.root) {
        return Err(Refusal::Outside);
    }
    let root_st = rustix::fs::fstat(&*resolved.root_fd).map_err(|e| io_refusal(&e.into()))?;
    if is_refused_dev_ino(stat_id(&root_st), &resolved.refused_ids) {
        return Err(Refusal::Sensitive);
    }
    let parts: Vec<&OsStr> = resolved
        .rel
        .components()
        .map(|c| match c {
            Component::Normal(n) => Ok(n),
            _ => Err(Refusal::Outside),
        })
        .collect::<Result<_, _>>()?;
    let Some((last, folders)) = parts.split_last() else {
        let opened =
            open_validated_leaf(&*resolved.root_fd, OsStr::new("."), &resolved.refused_ids)?;
        verify_opened_containment(&opened, resolved)?;
        return Ok(opened);
    };
    let mut owned: Option<OwnedFd> = None;
    for part in folders {
        let base = owned.as_ref().map_or(resolved.root_fd.as_fd(), AsFd::as_fd);
        let next = openat_refusal(base, part, OFlags::RDONLY | OFlags::DIRECTORY)?;
        let st = rustix::fs::fstat(&next).map_err(|e| io_refusal(&e.into()))?;
        if is_refused_dev_ino(stat_id(&st), &resolved.refused_ids) {
            return Err(Refusal::Sensitive);
        }
        owned = Some(next);
    }
    after_walk();
    let parent = owned.as_ref().map_or(resolved.root_fd.as_fd(), AsFd::as_fd);
    let opened = open_validated_leaf(parent, last, &resolved.refused_ids)?;
    verify_opened_containment(&opened, resolved)?;
    Ok(opened)
}

fn stat_entry(dir: impl AsFd, name: &CStr) -> std::io::Result<Stat> {
    Ok(rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?)
}

fn entry_is_dir(
    dir: impl AsFd,
    name: &CStr,
    kind: FileType,
    refused_ids: &[DevIno],
) -> std::io::Result<Option<bool>> {
    if kind == FileType::Unknown {
        let st = stat_entry(dir, name)?;
        if is_refused_dev_ino(stat_id(&st), refused_ids) {
            return Ok(None);
        }
        return Ok(Some(
            FileType::from_raw_mode(st.st_mode) == FileType::Directory,
        ));
    }
    if matches!(kind, FileType::Directory | FileType::RegularFile) && !refused_ids.is_empty() {
        let Ok(st) = stat_entry(dir, name) else {
            return Ok(None);
        };
        if is_refused_dev_ino(stat_id(&st), refused_ids) {
            return Ok(None);
        }
    }
    Ok(Some(kind == FileType::Directory))
}

fn format_sorted_entries(mut kept: Vec<(bool, String, String)>, shown: &Path) -> Vec<Value> {
    kept.sort_by(|a, b| (!a.0, &a.1, &a.2).cmp(&(!b.0, &b.1, &b.2)));
    kept.into_iter()
        .filter_map(|(is_dir, _, name)| {
            let full = shown.join(&name);
            let path = full.to_str()?;
            Some(json!({"name": name, "path": path, "isDirectory": is_dir}))
        })
        .collect()
}

/// Collects, filters and sorts entries for `dir`, propagating every iteration or classification
/// error so a mid-read failure never yields a partial listing. Skips non-UTF-8 entries cleanly and
/// caps both inspected and returned entry counts.
pub(crate) fn collect_entries<I>(
    dir: impl AsFd,
    entries: I,
    shown: &Path,
    case_insensitive: bool,
    refused: &[RefusedEntry],
) -> std::io::Result<(Vec<Value>, bool)>
where
    I: IntoIterator<Item = std::io::Result<(CString, FileType)>>,
{
    let refused_ids: Vec<DevIno> = refused.iter().filter_map(|r| r.dev_ino).collect();
    let mut kept: Vec<(bool, String, String)> = Vec::new();
    let mut truncated = false;
    let mut inspected = 0usize;
    let case_override = case_insensitive.then_some(true);
    for entry in entries {
        let (name, kind) = entry?;
        let bytes = name.as_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        if inspected == LIST_MAX_INSPECTED {
            truncated = true;
            break;
        }
        inspected += 1;
        let os = OsStr::from_bytes(bytes);
        if LIST_HIDDEN.iter().any(|h| h.as_bytes() == bytes)
            || blocked_entry(&shown.join(os), refused, case_override)
        {
            continue;
        }
        let Some(text) = os.to_str() else {
            continue;
        };
        let Some(is_dir) = entry_is_dir(&dir, &name, kind, &refused_ids)? else {
            continue;
        };
        if kept.len() == LIST_MAX_ENTRIES {
            truncated = true;
            break;
        }
        kept.push((is_dir, text.to_lowercase(), text.to_owned()));
    }
    Ok((format_sorted_entries(kept, shown), truncated))
}

/// The entries of an opened folder, as upstream lists them: folders first, then by name;
/// build folders, sensitive entries and refused trees left out; links listed by their own type.
#[cfg(test)]
pub(crate) fn list_entries_with(
    dir: OwnedFd,
    shown: &Path,
    case_insensitive: bool,
    refused: &[RefusedEntry],
    after_read: impl FnOnce(),
) -> std::io::Result<(Vec<Value>, bool)> {
    list_entries_inner(dir, shown, case_insensitive, refused, after_read)
}

pub(crate) fn list_entries(
    dir: OwnedFd,
    shown: &Path,
    case_insensitive: bool,
    refused: &[RefusedEntry],
) -> std::io::Result<(Vec<Value>, bool)> {
    list_entries_inner(dir, shown, case_insensitive, refused, || {})
}

fn list_entries_inner(
    dir: OwnedFd,
    shown: &Path,
    case_insensitive: bool,
    refused: &[RefusedEntry],
    after_read: impl FnOnce(),
) -> std::io::Result<(Vec<Value>, bool)> {
    let stat_fd = dir.try_clone()?;
    let stream = Dir::new(dir)?;
    let items = stream.map(|res| -> std::io::Result<_> {
        let entry = res?;
        Ok((entry.file_name().to_owned(), entry.file_type()))
    });
    let res = collect_entries(&stat_fd, items, shown, case_insensitive, refused)?;
    after_read();
    if fd_real_path(&stat_fd).as_deref() != Some(shown) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "directory relocated",
        ));
    }
    Ok(res)
}

/// A regular file's bytes, read through its descriptor and capped by what is read.
pub(crate) fn read_capped(file: impl std::io::Read, max: u64) -> Result<Vec<u8>, Refusal> {
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| io_refusal(&e))?;
    if bytes.len() as u64 > max {
        return Err(Refusal::TooLarge);
    }
    Ok(bytes)
}
