//! Unix handle-anchored (`openat` / `fdopendir`) skill bundle traversal with live entry budgets
//! and explicit `errno` checking on `readdir`.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use super::{read_bounded_limit, WalkBudget};
use crate::admission::AdmissionError;
use crate::guard::MAX_SKILL_FILE_COUNT;

struct DirGuard(*mut libc::DIR);

impl Drop for DirGuard {
    fn drop(&mut self) {
        // SAFETY: self.0 is an open DIR* owned exclusively by this guard.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        unsafe { libc::closedir(self.0) };
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn reset_errno() {
    // SAFETY: __errno_location returns the thread-local errno pointer.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe { *libc::__errno_location() = 0 };
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
fn reset_errno() {
    // SAFETY: __error returns the thread-local errno pointer.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe { *libc::__error() = 0 };
}

fn open_dir_nofollow(path: &Path) -> Result<libc::c_int, AdmissionError> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| AdmissionError::UnsafeFile("NUL byte in skill root path".into()))?;
    // SAFETY: c_path is NUL-terminated; O_DIRECTORY | O_NOFOLLOW rejects symlinks and non-dirs.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
            Err(AdmissionError::UnsafeFile(
                "skill root is not a real directory".into(),
            ))
        } else {
            Err(AdmissionError::Io(err.to_string()))
        };
    }
    Ok(fd)
}

fn openat_dir_nofollow(parent_fd: libc::c_int, name: &str) -> Result<libc::c_int, AdmissionError> {
    let c_name = CString::new(name.as_bytes())
        .map_err(|_| AdmissionError::UnsafeFile("invalid directory segment".into()))?;
    // SAFETY: parent_fd is an open directory descriptor; c_name is NUL-terminated.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let child_fd = unsafe {
        libc::openat(
            parent_fd,
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if child_fd < 0 {
        let err = std::io::Error::last_os_error();
        return if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
            Err(AdmissionError::UnsafeFile(format!(
                "unsafe subdir '{name}'"
            )))
        } else {
            Err(AdmissionError::Io(err.to_string()))
        };
    }
    Ok(child_fd)
}

fn open_anchored_dir_fd(root: &Path, rel_segments: &[&str]) -> Result<libc::c_int, AdmissionError> {
    let mut cur_fd = open_dir_nofollow(root)?;
    for seg in rel_segments {
        let next_fd = match openat_dir_nofollow(cur_fd, seg) {
            Ok(fd) => fd,
            Err(err) => {
                // SAFETY: cur_fd is an open descriptor owned by this function.
                // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
                unsafe { libc::close(cur_fd) };
                return Err(err);
            }
        };
        // SAFETY: cur_fd is no longer needed once next_fd is opened.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        unsafe { libc::close(cur_fd) };
        cur_fd = next_fd;
    }
    Ok(cur_fd)
}

pub(super) fn walk_root_anchored(
    skills_root: &Path,
    rel_segments: &[&str],
    budget: &mut WalkBudget,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), AdmissionError> {
    let cur_fd = open_anchored_dir_fd(skills_root, rel_segments)?;
    walk_dir_fd(cur_fd, "", 0, budget, out)
}

pub(super) fn read_anchored_regular_file(
    root: &Path,
    dir_segments: &[&str],
    file_name: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, AdmissionError> {
    let dir_fd = open_anchored_dir_fd(root, dir_segments)?;
    let c_name = CString::new(file_name.as_bytes())
        .map_err(|_| AdmissionError::UnsafeFile("invalid file segment".into()))?;
    let res = read_child_regular_file_limit(dir_fd, &c_name, file_name, max_bytes);
    // SAFETY: dir_fd is an open descriptor owned by this function.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe { libc::close(dir_fd) };
    res
}

fn open_dir_stream(fd: libc::c_int) -> Result<DirGuard, AdmissionError> {
    // SAFETY: fd is an open directory fd; fdopendir takes ownership on success.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let dirp = unsafe { libc::fdopendir(fd) };
    if dirp.is_null() {
        let err = std::io::Error::last_os_error();
        // SAFETY: fdopendir failed so fd is still owned here.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        unsafe { libc::close(fd) };
        return Err(AdmissionError::Io(err.to_string()));
    }
    Ok(DirGuard(dirp))
}

pub(super) struct AnchoredDirHandle(OwnedFd);

pub(super) enum PlatformGitEntry {
    Absent,
    Directory(AnchoredDirHandle),
    RegularFile(Vec<u8>),
    Unsafe,
}

pub(super) fn open_verified_chain(
    abs_path: &Path,
) -> Result<Vec<AnchoredDirHandle>, AdmissionError> {
    let root_fd = open_dir_nofollow(Path::new("/"))?;
    // SAFETY: root_fd is a newly opened valid directory descriptor.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let mut chain = vec![AnchoredDirHandle(unsafe { OwnedFd::from_raw_fd(root_fd) })];
    for comp in abs_path.components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(os) => {
                let seg = os
                    .to_str()
                    .ok_or_else(|| AdmissionError::UnsafeFile("non-UTF-8 path component".into()))?;
                let next_fd = openat_dir_nofollow(chain.last().unwrap().0.as_raw_fd(), seg)?;
                // SAFETY: next_fd is a newly opened valid directory descriptor.
                // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
                chain.push(AnchoredDirHandle(unsafe { OwnedFd::from_raw_fd(next_fd) }));
            }
            Component::ParentDir | Component::Prefix(_) => {
                return Err(AdmissionError::UnsafeFile(
                    "parent or unsupported path component rejected".into(),
                ));
            }
        }
    }
    Ok(chain)
}

impl AnchoredDirHandle {
    pub(super) fn open_subdir(&self, name: &str) -> Result<Self, AdmissionError> {
        let fd = openat_dir_nofollow(self.0.as_raw_fd(), name)?;
        // SAFETY: fd is a newly opened valid directory descriptor.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    pub(super) fn read_regular_file(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, AdmissionError> {
        let c_name = CString::new(name.as_bytes())
            .map_err(|_| AdmissionError::UnsafeFile("invalid file segment".into()))?;
        read_child_regular_file_limit(self.0.as_raw_fd(), &c_name, name, max_bytes)
    }

    pub(super) fn list_regular_entries(
        &self,
        max_entries: usize,
    ) -> Result<Vec<String>, AdmissionError> {
        // Open a fresh file description anchored at this directory inode so repeated listings
        // start at offset 0 instead of sharing the descriptor offset via dup/try_clone.
        // SAFETY: self.0 is an open directory descriptor; c"." is NUL-terminated.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let fd = unsafe {
            libc::openat(
                self.0.as_raw_fd(),
                c".".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(AdmissionError::Io(
                std::io::Error::last_os_error().to_string(),
            ));
        }
        list_regular_entries_consuming(fd, max_entries)
    }

    pub(super) fn inspect_git_entry(&self) -> PlatformGitEntry {
        let dir_fd = self.0.as_raw_fd();
        // SAFETY: zeroed libc::stat is populated by fstatat before reading.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: dir_fd is an open directory descriptor; c".git" is NUL-terminated.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        if unsafe { libc::fstatat(dir_fd, c".git".as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) }
            != 0
        {
            return classify_git_stat_errno(std::io::Error::last_os_error().raw_os_error());
        }
        match st.st_mode & libc::S_IFMT {
            libc::S_IFDIR => openat_dir_nofollow(dir_fd, ".git")
                // SAFETY: fd is newly opened by openat_dir_nofollow.
                // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
                .map(|fd| PlatformGitEntry::Directory(Self(unsafe { OwnedFd::from_raw_fd(fd) })))
                .unwrap_or(PlatformGitEntry::Unsafe),
            libc::S_IFREG => read_child_regular_file_limit(dir_fd, c".git", ".git", 4096)
                .map(PlatformGitEntry::RegularFile)
                .unwrap_or(PlatformGitEntry::Unsafe),
            _ => PlatformGitEntry::Unsafe,
        }
    }
}

fn classify_git_stat_errno(errno: Option<i32>) -> PlatformGitEntry {
    if errno == Some(libc::ENOENT) {
        PlatformGitEntry::Absent
    } else {
        PlatformGitEntry::Unsafe
    }
}

fn list_regular_entries_consuming(
    dir_fd: libc::c_int,
    max_entries: usize,
) -> Result<Vec<String>, AdmissionError> {
    let guard = open_dir_stream(dir_fd)?;
    // SAFETY: guard.0 is a valid open DIR* for the duration of this function.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let fd = unsafe { libc::dirfd(guard.0) };
    let mut budget = WalkBudget::default();
    let names = read_dir_names_bounded(guard.0, &mut budget)?;
    let mut regular = Vec::new();
    for name in names {
        if regular.len() >= max_entries {
            break;
        }
        if CString::new(name.as_bytes())
            .ok()
            .and_then(|c_name| fstatat_nofollow(fd, &c_name).ok())
            .is_some_and(|st| (st.st_mode & libc::S_IFMT) == libc::S_IFREG)
        {
            regular.push(name);
        }
    }
    Ok(regular)
}

pub(super) fn list_anchored_dir_entries(
    root: &Path,
    dir_segments: &[&str],
    max_entries: usize,
) -> Result<Vec<String>, AdmissionError> {
    let dir_fd = open_anchored_dir_fd(root, dir_segments)?;
    list_regular_entries_consuming(dir_fd, max_entries)
}

fn check_readdir_errno(err: std::io::Error) -> Result<(), AdmissionError> {
    if err.raw_os_error().unwrap_or(0) != 0 {
        return Err(AdmissionError::Io(format!("readdir failed: {err}")));
    }
    Ok(())
}

fn read_dir_names_bounded(
    dirp: *mut libc::DIR,
    budget: &mut WalkBudget,
) -> Result<Vec<String>, AdmissionError> {
    let mut names = Vec::new();
    loop {
        reset_errno();
        // SAFETY: dirp is an open DIR* owned by caller's DirGuard.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let entry = unsafe { libc::readdir(dirp) };
        if entry.is_null() {
            check_readdir_errno(std::io::Error::last_os_error())?;
            break;
        }
        // SAFETY: entry is non-null and d_name is NUL-terminated.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let cname = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let Ok(name) = cname.to_str() else {
            return Err(AdmissionError::UnsafeFile(
                "non-UTF-8 entry in skill dir".into(),
            ));
        };
        if name == "." || name == ".." {
            continue;
        }
        if name.eq_ignore_ascii_case(".git") {
            return Err(AdmissionError::UnsafeFile(
                "skill dir must not contain .git".into(),
            ));
        }
        budget.record_entry()?;
        names.push(name.to_owned());
    }
    names.sort();
    Ok(names)
}

fn read_child_regular_file(
    dir_fd: libc::c_int,
    c_name: &CString,
    name: &str,
) -> Result<Vec<u8>, AdmissionError> {
    read_child_regular_file_limit(
        dir_fd,
        c_name,
        name,
        crate::guard::MAX_SINGLE_SKILL_FILE_BYTES,
    )
}

fn read_child_regular_file_limit(
    dir_fd: libc::c_int,
    c_name: &CStr,
    name: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, AdmissionError> {
    // SAFETY: dir_fd is an open directory fd; O_NOFOLLOW | O_NONBLOCK prevents symlink/FIFO blocks.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let file_fd = unsafe {
        libc::openat(
            dir_fd,
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if file_fd < 0 {
        return Err(AdmissionError::UnsafeFile(format!("unsafe file '{name}'")));
    }
    // SAFETY: file_fd is a freshly opened valid descriptor.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let file = unsafe { std::fs::File::from_raw_fd(file_fd) };
    if !file.metadata()?.file_type().is_file() {
        return Err(AdmissionError::UnsafeFile(format!(
            "non-regular file '{name}'"
        )));
    }
    read_bounded_limit(file, max_bytes)
}

fn fstatat_nofollow(dir_fd: libc::c_int, c_name: &CString) -> Result<libc::stat, AdmissionError> {
    // SAFETY: zeroed libc::stat is populated by fstatat before reading.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: dir_fd is an open directory fd; c_name is NUL-terminated.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    if unsafe { libc::fstatat(dir_fd, c_name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(AdmissionError::Io(
            std::io::Error::last_os_error().to_string(),
        ));
    }
    Ok(st)
}

fn walk_dir_fd(
    fd: libc::c_int,
    prefix: &str,
    depth: usize,
    budget: &mut WalkBudget,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), AdmissionError> {
    let guard = open_dir_stream(fd)?;
    let dirp = guard.0;
    // SAFETY: dirp is valid for the duration of guard.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let dir_fd = unsafe { libc::dirfd(dirp) };
    let names = read_dir_names_bounded(dirp, budget)?;

    for name in names {
        let c_name = CString::new(name.as_bytes())
            .map_err(|_| AdmissionError::UnsafeFile("invalid entry name".into()))?;
        let st = fstatat_nofollow(dir_fd, &c_name)?;
        let mode = st.st_mode & libc::S_IFMT;
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if mode == libc::S_IFDIR {
            budget.record_dir(depth + 1)?;
            let child_fd = openat_dir_nofollow(dir_fd, &name)?;
            walk_dir_fd(child_fd, &rel, depth + 1, budget, out)?;
        } else if mode == libc::S_IFREG {
            if out.len() >= MAX_SKILL_FILE_COUNT {
                return Err(AdmissionError::BudgetExceeded(
                    "too many files in skill dir".into(),
                ));
            }
            out.insert(rel, read_child_regular_file(dir_fd, &c_name, &name)?);
        } else {
            return Err(AdmissionError::UnsafeFile(format!(
                "non-regular entry rejected: {name}"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "admission_fs_unix_tests.rs"]
mod unix_error_path_tests;

#[cfg(test)]
mod git_stat_errno_tests {
    use super::*;

    #[test]
    fn classify_git_stat_errno_distinguishes_enoent_from_other_errors() {
        assert!(matches!(
            classify_git_stat_errno(Some(libc::ENOENT)),
            PlatformGitEntry::Absent
        ));
        assert!(matches!(
            classify_git_stat_errno(Some(libc::EACCES)),
            PlatformGitEntry::Unsafe
        ));
    }

    #[test]
    fn list_regular_entries_returns_io_error_on_non_directory_handle() {
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("plain.txt");
        std::fs::write(&file_path, "x").unwrap();
        let file = std::fs::File::open(&file_path).unwrap();
        let err = AnchoredDirHandle(file.into())
            .list_regular_entries(8)
            .unwrap_err();
        assert!(matches!(err, AdmissionError::Io(_)));
    }
}
