//! Low-level Unix descriptor, stat, owner-only trust-boundary and orphaned temp-alias helpers.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;

use super::list_dir_entries_at;
use crate::proposals::ProposalError;

pub(super) struct DirGuard(pub(super) *mut libc::DIR);

impl Drop for DirGuard {
    fn drop(&mut self) {
        // SAFETY: self.0 is an open DIR* owned exclusively by this guard.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        unsafe { libc::closedir(self.0) };
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn reset_errno() {
    // SAFETY: __errno_location returns the thread-local errno pointer.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe { *libc::__errno_location() = 0 };
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(super) fn reset_errno() {
    // SAFETY: __error returns the thread-local errno pointer.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe { *libc::__error() = 0 };
}

pub(super) fn last_io_err() -> ProposalError {
    ProposalError::Io(std::io::Error::last_os_error().to_string())
}

pub(super) fn unlinkat_quiet(dir: &File, c_name: &CStr) {
    // SAFETY: dir is an open directory fd; c_name is NUL-terminated.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe { libc::unlinkat(dir.as_raw_fd(), c_name.as_ptr(), 0) };
}

pub(super) fn fstatat_nofollow(dir: &File, c_name: &CStr) -> Option<libc::stat> {
    // SAFETY: zeroed stat populated by fstatat before inspection.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: dir is an open directory fd; c_name is NUL-terminated.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            c_name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    (rc == 0).then_some(st)
}

pub(super) fn to_cstring(s: &str) -> Result<CString, ProposalError> {
    CString::new(s.as_bytes())
        .map_err(|_| ProposalError::UnsafeFile("NUL byte in path component".into()))
}

pub(super) fn verify_owner_only(
    uid: u32,
    mode: u32,
    nlink: Option<u64>,
    label: &str,
) -> Result<(), ProposalError> {
    // SAFETY: geteuid has no safety preconditions.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let euid = unsafe { libc::geteuid() };
    if uid != euid || (mode & 0o022) != 0 {
        return Err(ProposalError::UnsafeFile(format!(
            "path '{label}' is not owner-only (uid={uid}, mode={:o})",
            mode & 0o7777
        )));
    }
    if let Some(n) = nlink.filter(|&n| n > 1) {
        return Err(ProposalError::UnsafeFile(format!(
            "regular file '{label}' has multiple hard links (nlink={n})"
        )));
    }
    Ok(())
}

pub(super) fn verify_owner_only_regular_file(
    file: &File,
    label: &str,
) -> Result<(), ProposalError> {
    let meta = file.metadata()?;
    verify_owner_only(meta.uid(), meta.mode(), Some(meta.nlink()), label)
}

/// Returns true iff `name` matches our exact `.prop-<32 hex>.tmp` staging temp naming format.
pub(super) fn is_owned_temp_name(name: &str) -> bool {
    name.len() == 42
        && name.starts_with(".prop-")
        && name.ends_with(".tmp")
        && name[6..38].bytes().all(|b| b.is_ascii_hexdigit())
}

/// Verifies owner-only regular-file invariants, safely unlinking any orphaned `.prop-<hex>.tmp`
/// alias left behind if a prior `linkat`-based publish crashed before `unlinkat`.
/// Any non-temp hard-link alias still causes fail-closed `ProposalError::UnsafeFile`.
#[allow(clippy::unnecessary_cast)]
pub(super) fn verify_or_reconcile_regular_file(
    dir: &File,
    leaf: &str,
    file: &File,
) -> Result<(), ProposalError> {
    let meta = file.metadata()?;
    verify_owner_only(meta.uid(), meta.mode(), None, leaf)?;
    if meta.nlink() > 1 {
        let mut to_unlink = Vec::new();
        for (entry_name, is_dir) in list_dir_entries_at(dir)? {
            if is_dir || entry_name == leaf || !is_owned_temp_name(&entry_name) {
                continue;
            }
            let c_entry = CString::new(entry_name.as_bytes())
                .expect("directory entry name cannot contain interior NUL");
            if fstatat_nofollow(dir, c_entry.as_c_str()).is_some_and(|st| {
                (st.st_mode & libc::S_IFMT) == libc::S_IFREG
                    && st.st_dev as u64 == meta.dev()
                    && st.st_ino as u64 == meta.ino()
            }) {
                to_unlink.push(c_entry);
            }
        }
        if !to_unlink.is_empty() {
            // Sync dir BEFORE unlinking orphaned temp aliases so the target entry is durable
            // before nlink drops to 1 (retry-safe if sync_all fails).
            dir.sync_all()?;
            for c_entry in &to_unlink {
                unlinkat_quiet(dir, c_entry.as_c_str());
            }
            dir.sync_all()?;
        }
    }
    verify_owner_only_regular_file(file, leaf)
}
