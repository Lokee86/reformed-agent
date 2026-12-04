use std::ffi::OsStr;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

#[cfg(any(target_os = "linux", test))]
use super::fs::open_dir_walk;
#[cfg(target_os = "linux")]
use super::roots::{stat_id, DevIno};

#[cfg(target_os = "linux")]
use rustix::fs::{AtFlags, Dir, OFlags};
#[cfg(target_os = "linux")]
use std::ffi::OsString;

pub(crate) fn eq_os_icase(a: &OsStr, b: &OsStr) -> bool {
    match (a.to_str(), b.to_str()) {
        (Some(a), Some(b)) if a.is_ascii() && b.is_ascii() => a.eq_ignore_ascii_case(b),
        (Some(a), Some(b)) => a.to_lowercase() == b.to_lowercase(),
        _ => a.as_bytes().eq_ignore_ascii_case(b.as_bytes()),
    }
}

pub(crate) fn same_root_prefix(path: &Path, prefix: &Path, case_insensitive: bool) -> bool {
    if !case_insensitive {
        return path.starts_with(prefix);
    }
    let mut path_comps = path.components();
    for pref_comp in prefix.components() {
        let Some(path_comp) = path_comps.next() else {
            return false;
        };
        let same = match (path_comp, pref_comp) {
            (Component::Normal(a), Component::Normal(b)) => eq_os_icase(a, b),
            (a, b) => a == b,
        };
        if !same {
            return false;
        }
    }
    true
}

pub(crate) fn relative_under(path: &Path, root: &Path, case_insensitive: bool) -> Option<PathBuf> {
    if !case_insensitive {
        return path.strip_prefix(root).ok().map(Path::to_path_buf);
    }
    if !same_root_prefix(path, root, true) {
        return None;
    }
    Some(path.components().skip(root.components().count()).collect())
}

pub(crate) fn relative_under_pinned(
    path: &Path,
    root_path: &Path,
    root_fd: impl AsFd,
) -> Option<PathBuf> {
    let root_st = rustix::fs::fstat(&root_fd).ok()?;
    let root_id = super::roots::stat_id(&root_st);
    let root_real = super::fs::fd_real_path(&root_fd)?;
    if root_real != root_path {
        return None;
    }
    for anc in path.ancestors() {
        let Ok(st) =
            rustix::fs::statat(rustix::fs::CWD, anc, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
        else {
            continue;
        };
        if super::roots::stat_id(&st) == root_id && anc == root_real {
            return path.strip_prefix(anc).ok().map(Path::to_path_buf);
        }
    }
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn toggle_ascii_case(name: &OsStr) -> Option<OsString> {
    let mut changed = false;
    let toggled: Vec<u8> = name
        .as_bytes()
        .iter()
        .map(|&b| {
            if b.is_ascii_lowercase() {
                changed = true;
                b.to_ascii_uppercase()
            } else if b.is_ascii_uppercase() {
                changed = true;
                b.to_ascii_lowercase()
            } else {
                b
            }
        })
        .collect();
    changed.then(|| OsStr::from_bytes(&toggled).to_os_string())
}

#[cfg(target_os = "linux")]
fn stat_matches_id(
    dir_fd: std::os::fd::BorrowedFd<'_>,
    name: &OsStr,
    expected_id: DevIno,
) -> Option<bool> {
    match rustix::fs::statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => Some(stat_id(&st) == expected_id),
        Err(rustix::io::Errno::NOENT) => Some(false),
        Err(_) => None,
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn probe_parent_case(path: &Path, self_id: DevIno) -> Option<bool> {
    let parent = path.parent()?;
    let alt = toggle_ascii_case(path.file_name()?)?;
    let parent_fd = open_dir_walk(parent).ok()?;
    let parent_st = rustix::fs::fstat(&parent_fd).ok()?;
    if i128::from(parent_st.st_dev) != self_id.0 {
        return None;
    }
    stat_matches_id(std::os::fd::AsFd::as_fd(&parent_fd), &alt, self_id)
}

#[cfg(target_os = "linux")]
pub(crate) fn probe_child_case(fd: std::os::fd::BorrowedFd<'_>, self_id: DevIno) -> Option<bool> {
    let iter_fd =
        super::fs::openat(fd, OsStr::new("."), OFlags::RDONLY | OFlags::DIRECTORY).ok()?;
    let mut dir = Dir::new(iter_fd).ok()?;
    for entry in (&mut dir).take(256) {
        let Ok(entry) = entry else { return None };
        let bytes = entry.file_name().to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let orig = OsStr::from_bytes(bytes);
        let Some(alt) = toggle_ascii_case(orig) else {
            continue;
        };
        let orig_st = rustix::fs::statat(fd, orig, AtFlags::SYMLINK_NOFOLLOW).ok()?;
        if i128::from(orig_st.st_dev) != self_id.0 {
            continue;
        }
        return stat_matches_id(fd, &alt, stat_id(&orig_st));
    }
    None
}

/// Detects whether `fd`'s mount is case-insensitive (`Some(true)`), case-sensitive (`Some(false)`),
/// or indeterminate (`None`, where callers choose the fail-closed conservative side).
pub(crate) fn detect_case_sensitivity(fd: impl AsFd, path: &Path) -> Option<bool> {
    #[cfg(target_vendor = "apple")]
    {
        use std::os::fd::AsRawFd;
        let _ = path;
        // SAFETY: `fd` is an open file descriptor and `_PC_CASE_SENSITIVE` is a valid query.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        match unsafe { libc::fpathconf(fd.as_fd().as_raw_fd(), libc::_PC_CASE_SENSITIVE) } {
            0 => Some(true),
            1 => Some(false),
            _ => None,
        }
    }
    #[cfg(target_os = "linux")]
    {
        let st = rustix::fs::fstat(fd.as_fd()).ok()?;
        let self_id = stat_id(&st);
        probe_child_case(fd.as_fd(), self_id).or_else(|| probe_parent_case(path, self_id))
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        let _ = (fd, path);
        None
    }
}

#[cfg(test)]
pub(crate) fn detect_refused_case_sensitivity(path: &Path) -> bool {
    let Ok(fd) = open_dir_walk(path) else {
        return true;
    };
    detect_case_sensitivity(&fd, path).unwrap_or(true)
}
