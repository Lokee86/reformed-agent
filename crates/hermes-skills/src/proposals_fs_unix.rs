//! Unix directory-fd-relative (`openat`/`mkdirat`/`linkat`/`renameat`/`unlinkat`/`fdopendir`) primitives.

use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};

use super::{next_temp_name, SkillMutationLock, LOCKS_SUBDIR};
use crate::proposals::ProposalError;

#[path = "proposals_fs_unix_sys.rs"]
mod sys;

use sys::{
    fstatat_nofollow, last_io_err, reset_errno, to_cstring, unlinkat_quiet,
    verify_or_reconcile_regular_file, verify_owner_only, verify_owner_only_regular_file, DirGuard,
};

pub(super) fn open_or_create_subdir(root_dir: &File, sub: &str) -> Result<File, ProposalError> {
    open_subdir_at(root_dir, sub, true)?
        .ok_or_else(|| ProposalError::Io("failed to open target subdir".into()))
}

fn open_opt_subdir(root_dir: &File, rel_dir: Option<&str>) -> Result<Option<File>, ProposalError> {
    rel_dir
        .map(|sub| open_or_create_subdir(root_dir, sub))
        .transpose()
}

fn open_dir_nofollow(path: &Path) -> Result<File, ProposalError> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| ProposalError::UnsafeFile("NUL byte in root path".into()))?;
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
            Err(ProposalError::UnsafeFile(format!(
                "root directory is a symlink or non-directory: {}",
                path.display()
            )))
        } else {
            Err(ProposalError::Io(err.to_string()))
        };
    }
    // SAFETY: fd is a freshly opened valid directory descriptor.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(super) fn open_subdir_at(
    parent: &File,
    comp: &str,
    create: bool,
) -> Result<Option<File>, ProposalError> {
    let c_comp = to_cstring(comp)?;
    if create {
        // SAFETY: parent is an open directory fd; c_comp is NUL-terminated.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let mk = unsafe { libc::mkdirat(parent.as_raw_fd(), c_comp.as_ptr(), 0o700) };
        if mk == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EEXIST) {
            parent.sync_all()?;
        } else {
            return Err(last_io_err());
        }
    }
    // SAFETY: parent is an open directory fd; O_DIRECTORY | O_NOFOLLOW rejects symlinks.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            c_comp.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::ENOENT) if !create => Ok(None),
            Some(libc::ELOOP | libc::ENOTDIR) => Err(ProposalError::UnsafeFile(format!(
                "symlink or non-directory component '{comp}'"
            ))),
            _ => Err(ProposalError::Io(err.to_string())),
        };
    }
    // SAFETY: fd is a freshly opened valid directory descriptor.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    verify_owner_only(meta.uid(), meta.mode(), None, comp)?;
    Ok(Some(file))
}

fn canonical_path_from_handle(handle: &File, fallback: &Path) -> Result<PathBuf, ProposalError> {
    #[cfg(target_os = "linux")]
    {
        let _ = fallback;
        fs::read_link(format!("/proc/self/fd/{}", handle.as_raw_fd()))
            .map_err(|e| ProposalError::Io(e.to_string()))
    }
    #[cfg(target_os = "macos")]
    {
        let _ = fallback;
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        // SAFETY: handle is an open fd; buf has PATH_MAX writable bytes for F_GETPATH.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        if unsafe { libc::fcntl(handle.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) } != 0 {
            return Err(last_io_err());
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let path_str = String::from_utf8(buf[..end].to_vec())
            .map_err(|_| ProposalError::UnsafeFile("non-UTF-8 canonical directory path".into()))?;
        Ok(PathBuf::from(path_str))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = handle;
        fs::canonicalize(fallback).map_err(|e| ProposalError::Io(e.to_string()))
    }
}

pub(super) fn open_verified_dir_handle(dir: &Path) -> Result<(File, PathBuf), ProposalError> {
    let handle = open_dir_nofollow(dir)?;
    let meta = handle.metadata()?;
    verify_owner_only(meta.uid(), meta.mode(), None, &dir.display().to_string())?;
    let canon = canonical_path_from_handle(&handle, dir)?;
    Ok((handle, canon))
}

pub(super) fn acquire_skill_mutation_lock_at(
    skills_dir: &File,
    skills_root_display: &Path,
    skill_id: &str,
) -> Result<SkillMutationLock, ProposalError> {
    let locks_dir = open_subdir_at(skills_dir, LOCKS_SUBDIR, true)?
        .ok_or_else(|| ProposalError::Io("failed to open locks directory".into()))?;
    let lock_name = format!("{skill_id}.lock");
    let c_lock = to_cstring(&lock_name)?;
    // SAFETY: locks_dir is an open directory fd; O_NOFOLLOW | O_NONBLOCK rejects symlinks/FIFOs.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let fd = unsafe {
        libc::openat(
            locks_dir.as_raw_fd(),
            c_lock.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return if err.raw_os_error() == Some(libc::ELOOP) {
            Err(ProposalError::UnsafeFile(format!(
                "lock symlink rejected: {lock_name}"
            )))
        } else {
            Err(ProposalError::Io(err.to_string()))
        };
    }
    // SAFETY: fd is a freshly opened valid file descriptor.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let file = unsafe { File::from_raw_fd(fd) };
    if !file.metadata()?.file_type().is_file() {
        return Err(ProposalError::UnsafeFile(format!(
            "lock path is not a regular file: {lock_name}"
        )));
    }
    verify_owner_only_regular_file(&file, &lock_name)?;
    let lock_path = skills_root_display.join(LOCKS_SUBDIR).join(lock_name);
    file.try_lock()
        .map_err(|err| super::map_try_lock_error(err, lock_path))?;
    Ok(SkillMutationLock::from_locked_file(file, locks_dir))
}

fn check_readdir_end(err: std::io::Error) -> Result<(), ProposalError> {
    if err.raw_os_error().unwrap_or(0) != 0 {
        return Err(ProposalError::Io(err.to_string()));
    }
    Ok(())
}

fn read_dir_entries_from_fd(
    scan_fd: i32,
    dir: &File,
) -> Result<Vec<(String, bool)>, ProposalError> {
    // SAFETY: scan_fd is valid; fdopendir takes ownership on success.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let dirp = unsafe { libc::fdopendir(scan_fd) };
    if dirp.is_null() {
        let err = std::io::Error::last_os_error();
        // SAFETY: fdopendir failed so scan_fd is still owned here.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        unsafe { libc::close(scan_fd) };
        return Err(ProposalError::Io(err.to_string()));
    }
    let _guard = DirGuard(dirp);
    let mut entries = Vec::new();
    loop {
        reset_errno();
        // SAFETY: dirp is valid for the lifetime of _guard.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let entry = unsafe { libc::readdir(dirp) };
        if entry.is_null() {
            check_readdir_end(std::io::Error::last_os_error())?;
            break;
        }
        // SAFETY: entry is non-null and d_name is NUL-terminated.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let cname = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let Ok(name) = cname.to_str() else {
            continue;
        };
        if name == "." || name == ".." {
            continue;
        }
        let is_dir = fstatat_nofollow(dir, cname)
            .is_some_and(|st| (st.st_mode & libc::S_IFMT) == libc::S_IFDIR);
        entries.push((name.to_owned(), is_dir));
    }
    Ok(entries)
}

pub(super) fn list_dir_entries_at(dir: &File) -> Result<Vec<(String, bool)>, ProposalError> {
    let c_dot = CString::new(".").expect("literal dot");
    // SAFETY: dir is a valid open directory fd; openat(".") creates an independent file description & cursor.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let scan_fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c_dot.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if scan_fd < 0 {
        return Err(last_io_err());
    }
    read_dir_entries_from_fd(scan_fd, dir)
}

pub(super) fn open_regular_nofollow_contained_at(
    root_dir: &File,
    rel_components: &[&str],
) -> Result<Option<File>, ProposalError> {
    if rel_components.is_empty() {
        return Err(ProposalError::UnsafeFile("empty relative path".into()));
    }
    let mut owned_cur: Option<File> = None;
    for comp in &rel_components[..rel_components.len() - 1] {
        let parent = owned_cur.as_ref().unwrap_or(root_dir);
        let Some(next) = open_subdir_at(parent, comp, false)? else {
            return Ok(None);
        };
        owned_cur = Some(next);
    }
    let cur_dir = owned_cur.as_ref().unwrap_or(root_dir);
    let leaf = rel_components[rel_components.len() - 1];
    let c_leaf = to_cstring(leaf)?;
    // SAFETY: cur_dir is an open directory fd; O_NOFOLLOW | O_NONBLOCK prevents symlink/FIFO blocks.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let fd = unsafe {
        libc::openat(
            cur_dir.as_raw_fd(),
            c_leaf.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::ENOENT) => Ok(None),
            Some(libc::ELOOP) => Err(ProposalError::UnsafeFile(format!(
                "symlink rejected: {leaf}"
            ))),
            _ => Err(ProposalError::Io(err.to_string())),
        };
    }
    // SAFETY: fd is a freshly opened valid file descriptor.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let file = unsafe { File::from_raw_fd(fd) };
    if !file.metadata()?.file_type().is_file() {
        return Err(ProposalError::UnsafeFile(format!(
            "'{leaf}' is not a regular file"
        )));
    }
    verify_or_reconcile_regular_file(cur_dir, leaf, &file)?;
    Ok(Some(file))
}

fn write_and_sync_temp_fd(
    dir: &File,
    c_tmp: &CString,
    mut file: File,
    bytes: &[u8],
) -> Result<File, ProposalError> {
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        unlinkat_quiet(dir, c_tmp.as_c_str());
        return Err(ProposalError::Io(err.to_string()));
    }
    Ok(file)
}

fn write_temp_in_dir(dir: &File, bytes: &[u8]) -> Result<(CString, File), ProposalError> {
    let tmp_name = next_temp_name();
    let c_tmp = to_cstring(&tmp_name)?;
    // SAFETY: dir is an open directory fd; O_CREAT | O_EXCL | O_NOFOLLOW creates a fresh file.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c_tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(last_io_err());
    }
    // SAFETY: fd is a freshly opened valid descriptor.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let file = unsafe { File::from_raw_fd(fd) };
    let file = write_and_sync_temp_fd(dir, &c_tmp, file, bytes)?;
    Ok((c_tmp, file))
}

#[allow(clippy::unnecessary_cast)]
fn verify_temp_identity(dir: &File, c_tmp: &CString, tmp_file: &File) -> Result<(), ProposalError> {
    let meta = tmp_file.metadata()?;
    let ok = fstatat_nofollow(dir, c_tmp.as_c_str()).is_some_and(|st| {
        (st.st_mode & libc::S_IFMT) == libc::S_IFREG
            && st.st_dev as u64 == meta.dev()
            && st.st_ino as u64 == meta.ino()
    });
    if !ok {
        return Err(ProposalError::UnsafeFile(
            "staged temporary file was substituted before publish".into(),
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn classify_tmpfile_linkat_err(
    err: std::io::Error,
    already_exists_id: &str,
) -> Option<Result<(), ProposalError>> {
    match err.raw_os_error() {
        Some(libc::EEXIST) => Some(Err(ProposalError::AlreadyExists(
            already_exists_id.to_owned(),
        ))),
        Some(libc::ENOENT | libc::EACCES | libc::EPERM | libc::EXDEV) => None,
        _ => Some(Err(ProposalError::Io(err.to_string()))),
    }
}

#[cfg(target_os = "linux")]
fn write_and_sync_anon(file: &mut File, bytes: &[u8]) -> Result<(), ProposalError> {
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|err| ProposalError::Io(err.to_string()))
}

#[cfg(target_os = "linux")]
fn link_anonymous_tmpfile_inner(
    target_dir: &File,
    c_dest: &CString,
    already_exists_id: &str,
    bytes: &[u8],
) -> Result<Option<()>, ProposalError> {
    let c_dot = CString::new(".").expect("literal dot");
    // SAFETY: target_dir is an open directory fd; O_TMPFILE creates an unlinked anonymous inode.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let fd = unsafe {
        libc::openat(
            target_dir.as_raw_fd(),
            c_dot.as_ptr(),
            libc::O_RDWR | libc::O_TMPFILE | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Ok(None);
    }
    // SAFETY: fd is a freshly opened anonymous file descriptor.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let mut file = unsafe { File::from_raw_fd(fd) };
    write_and_sync_anon(&mut file, bytes)?;
    let proc_path = CString::new(format!("/proc/self/fd/{}", file.as_raw_fd()))
        .expect("decimal fd contains no NUL");
    // SAFETY: proc_path refers to our open unlinked fd; linkat atomically links without a staging name.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let rc = unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            proc_path.as_ptr(),
            target_dir.as_raw_fd(),
            c_dest.as_ptr(),
            libc::AT_SYMLINK_FOLLOW,
        )
    };
    if rc == 0 {
        target_dir
            .sync_all()
            .map_err(|e| ProposalError::Io(e.to_string()))?;
        return Ok(Some(()));
    }
    classify_tmpfile_linkat_err(std::io::Error::last_os_error(), already_exists_id).transpose()
}

#[cfg(target_os = "linux")]
fn try_link_anonymous_tmpfile(
    target_dir: &File,
    c_dest: &CString,
    already_exists_id: &str,
    bytes: &[u8],
) -> Option<Result<(), ProposalError>> {
    link_anonymous_tmpfile_inner(target_dir, c_dest, already_exists_id, bytes).transpose()
}

pub(super) fn write_atomic_no_replace_at(
    root_dir: &File,
    rel_dir: Option<&str>,
    file_name: &str,
    already_exists_id: &str,
    bytes: &[u8],
) -> Result<(), ProposalError> {
    let owned_sub = open_opt_subdir(root_dir, rel_dir)?;
    let target_dir = owned_sub.as_ref().unwrap_or(root_dir);
    let c_dest = to_cstring(file_name)?;
    #[cfg(target_os = "linux")]
    if let Some(res) = try_link_anonymous_tmpfile(target_dir, &c_dest, already_exists_id, bytes) {
        return res;
    }
    write_atomic_no_replace_linkat(target_dir, &c_dest, already_exists_id, bytes)
}

pub(super) fn write_atomic_no_replace_linkat(
    target_dir: &File,
    c_dest: &CString,
    already_exists_id: &str,
    bytes: &[u8],
) -> Result<(), ProposalError> {
    let (c_tmp, tmp_file) = write_temp_in_dir(target_dir, bytes)?;
    verify_temp_identity(target_dir, &c_tmp, &tmp_file)?;
    // SAFETY: target_dir is an open directory fd; linkat atomically fails with EEXIST if dest exists.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let rc = unsafe {
        libc::linkat(
            target_dir.as_raw_fd(),
            c_tmp.as_ptr(),
            target_dir.as_raw_fd(),
            c_dest.as_ptr(),
            0,
        )
    };
    let link_err = if rc != 0 {
        Some(std::io::Error::last_os_error())
    } else {
        None
    };
    if let Some(err) = link_err {
        unlinkat_quiet(target_dir, c_tmp.as_c_str());
        drop(tmp_file);
        return if err.raw_os_error() == Some(libc::EEXIST) {
            Err(ProposalError::AlreadyExists(already_exists_id.to_owned()))
        } else {
            Err(ProposalError::Io(err.to_string()))
        };
    }
    // Verify published link identity and sync directory BEFORE unlinking c_tmp so a failed sync
    // leaves nlink == 2 and recovery/readers will re-establish directory durability before relying on it.
    verify_temp_identity(target_dir, c_dest, &tmp_file)?;
    target_dir.sync_all()?;
    unlinkat_quiet(target_dir, c_tmp.as_c_str());
    drop(tmp_file);
    target_dir.sync_all()?;
    Ok(())
}

pub(super) fn write_atomic_replace_contained_at(
    root_dir: &File,
    root_display: &Path,
    rel_dir: Option<&str>,
    file_name: &str,
    bytes: &[u8],
) -> Result<PathBuf, ProposalError> {
    let owned_sub = open_opt_subdir(root_dir, rel_dir)?;
    let target_dir = owned_sub.as_ref().unwrap_or(root_dir);
    let c_dest = to_cstring(file_name)?;
    if let Some(st) = fstatat_nofollow(target_dir, c_dest.as_c_str()) {
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(ProposalError::UnsafeFile(format!(
                "destination is not a regular file: {file_name}"
            )));
        }
        #[allow(clippy::useless_conversion)]
        verify_owner_only(
            st.st_uid,
            u32::from(st.st_mode),
            Some(u64::from(st.st_nlink)),
            file_name,
        )?;
    }
    let (c_tmp, tmp_file) = write_temp_in_dir(target_dir, bytes)?;
    verify_temp_identity(target_dir, &c_tmp, &tmp_file)?;
    // SAFETY: target_dir is an open directory fd; renameat atomically replaces dest within dir.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let rc = unsafe {
        libc::renameat(
            target_dir.as_raw_fd(),
            c_tmp.as_ptr(),
            target_dir.as_raw_fd(),
            c_dest.as_ptr(),
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        unlinkat_quiet(target_dir, c_tmp.as_c_str());
        drop(tmp_file);
        return Err(ProposalError::Io(err.to_string()));
    }
    verify_temp_identity(target_dir, &c_dest, &tmp_file)?;
    drop(tmp_file);
    target_dir.sync_all()?;
    Ok(rel_dir
        .map_or_else(|| root_display.to_path_buf(), |s| root_display.join(s))
        .join(file_name))
}

pub(super) fn create_dir_private(path: &Path) -> Result<(), std::io::Error> {
    fs::DirBuilder::new().mode(0o700).create(path)
}

pub(super) fn same_sync_boundary(anchor: &Path, candidate: &Path) -> Result<bool, std::io::Error> {
    Ok(fs::metadata(anchor)?.dev() == fs::metadata(candidate)?.dev())
}

pub(super) fn sync_dir_exact(dir: &Path) -> Result<(), std::io::Error> {
    File::open(dir)?.sync_all()
}

#[cfg(test)]
#[path = "proposals_fs_unix_tests.rs"]
mod unix_error_path_tests;
