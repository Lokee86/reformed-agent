//! Windows kernel handle-anchored (`NtCreateFile` + `NtSetInformationFile` + `GetFileInformationByHandleEx` + `FlushFileBuffers`) primitives.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FileLinkInformation, FileRenameInformation, NtCreateFile, NtSetInformationFile, FILE_CREATE,
    FILE_DIRECTORY_FILE, FILE_LINK_INFORMATION, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
    FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_NO_MORE_FILES, HANDLE, OBJ_CASE_INSENSITIVE, STATUS_ACCESS_DENIED,
    STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
    STATUS_SHARING_VIOLATION, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileDispositionInfo, FileFullDirectoryInfo, FileFullDirectoryRestartInfo,
    GetFileInformationByHandleEx, GetFinalPathNameByHandleW, SetFileInformationByHandle, DELETE,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_DATA, SYNCHRONIZE, VOLUME_NAME_DOS,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::{next_temp_name, SkillMutationLock, LOCKS_SUBDIR};
use crate::proposals::ProposalError;

const FILE_SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const DIR_ACCESS: u32 = FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
const DIR_INFO_HEADER_BYTES: usize = 68;

fn open_dir_sync_handle(path: &Path) -> Result<File, std::io::Error> {
    OpenOptions::new()
        .access_mode(DIR_ACCESS)
        .share_mode(FILE_SHARE_ALL)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

fn open_root_dir_handle(path: &Path) -> Result<File, ProposalError> {
    let file = open_dir_sync_handle(path)?;
    let meta = file.metadata()?;
    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !meta.file_type().is_dir() {
        return Err(ProposalError::UnsafeFile(format!(
            "root directory is a reparse point or non-directory: {}",
            path.display()
        )));
    }
    Ok(file)
}

fn last_io_err() -> ProposalError {
    ProposalError::Io(std::io::Error::last_os_error().to_string())
}

fn nt_status_err(op: &str, status: i32) -> ProposalError {
    ProposalError::Io(format!("{op} failed (NTSTATUS 0x{:08x})", status as u32))
}

fn flush_dir_handle(dir: &File) -> Result<(), ProposalError> {
    dir.sync_all().map_err(|e| ProposalError::Io(e.to_string()))
}

fn checked_final_path_len(written: u32, cap: usize) -> Result<usize, ProposalError> {
    if written == 0 || written as usize >= cap {
        return Err(last_io_err());
    }
    Ok(written as usize)
}

fn final_path_from_handle(handle: &File) -> Result<PathBuf, ProposalError> {
    // SAFETY: handle is an open file handle; passing null/0 queries required UTF-16 buffer length.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let needed = unsafe {
        GetFinalPathNameByHandleW(
            handle.as_raw_handle() as HANDLE,
            null_mut(),
            0,
            VOLUME_NAME_DOS,
        )
    };
    let needed = checked_final_path_len(needed, usize::MAX)?;
    let mut buf = vec![0u16; needed + 1];
    // SAFETY: handle is valid; buf has room for `buf.len()` UTF-16 code units.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let written = unsafe {
        GetFinalPathNameByHandleW(
            handle.as_raw_handle() as HANDLE,
            buf.as_mut_ptr(),
            buf.len() as u32,
            VOLUME_NAME_DOS,
        )
    };
    let written = checked_final_path_len(written, buf.len())?;
    Ok(PathBuf::from(std::ffi::OsString::from_wide(
        &buf[..written],
    )))
}

fn nt_create_relative(
    parent: &File,
    name: &str,
    desired_access: u32,
    disposition: u32,
    want_dir: bool,
) -> Result<Option<File>, ProposalError> {
    let utf16: Vec<u16> = std::ffi::OsStr::new(name).encode_wide().collect();
    let byte_len = u16::try_from(utf16.len().saturating_mul(2))
        .map_err(|_| ProposalError::UnsafeFile("entry name too long".into()))?;
    let mut ustr = UNICODE_STRING {
        Length: byte_len,
        MaximumLength: byte_len,
        Buffer: utf16.as_ptr() as *mut u16,
    };
    let oa = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle() as HANDLE,
        ObjectName: &mut ustr,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: null(),
        SecurityQualityOfService: null(),
    };
    // SAFETY: zeroed IO_STATUS_BLOCK is populated by NtCreateFile before reading.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let mut handle: HANDLE = null_mut();
    let kind_flag = if want_dir {
        FILE_DIRECTORY_FILE
    } else {
        FILE_NON_DIRECTORY_FILE
    };
    let options = FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT | kind_flag;
    // SAFETY: all pointers reference valid stack values for the duration of NtCreateFile.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            desired_access,
            &oa,
            &mut iosb,
            null(),
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_ALL,
            disposition,
            options,
            null(),
            0,
        )
    };
    if disposition == FILE_OPEN
        && (status == STATUS_OBJECT_NAME_NOT_FOUND || status == STATUS_OBJECT_PATH_NOT_FOUND)
    {
        return Ok(None);
    }
    if disposition == FILE_CREATE && status == STATUS_OBJECT_NAME_COLLISION {
        return Err(ProposalError::AlreadyExists(name.to_owned()));
    }
    if status < 0 || handle.is_null() {
        return Err(ProposalError::UnsafeFile(format!(
            "cannot open relative handle '{name}' (NTSTATUS 0x{:08x})",
            status as u32
        )));
    }
    // SAFETY: handle is a valid kernel handle newly opened by NtCreateFile.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let file = unsafe { File::from_raw_handle(handle as RawHandle) };
    let meta = file.metadata()?;
    let is_reparse = (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
    let type_ok = if want_dir {
        meta.file_type().is_dir()
    } else {
        meta.file_type().is_file()
    };
    if is_reparse || !type_ok {
        return Err(ProposalError::UnsafeFile(format!(
            "reparse point or unexpected type rejected: {name}"
        )));
    }
    Ok(Some(file))
}

fn mark_handle_for_delete(file: &File) {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: file is an open handle with DELETE access; info is a valid stack struct.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let _ = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as HANDLE,
            FileDispositionInfo,
            (&info as *const FILE_DISPOSITION_INFO).cast::<c_void>(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
}

fn nt_set_relative_target(
    tmp: &File,
    target_dir: &File,
    dest_name: &str,
    replace: bool,
) -> Result<(), i32> {
    let utf16: Vec<u16> = std::ffi::OsStr::new(dest_name).encode_wide().collect();
    let name_bytes = utf16.len().saturating_mul(2);
    let (info_class, header_offset) = if replace {
        (
            FileRenameInformation,
            offset_of!(FILE_RENAME_INFORMATION, FileName),
        )
    } else {
        (
            FileLinkInformation,
            offset_of!(FILE_LINK_INFORMATION, FileName),
        )
    };
    let total_size = header_offset + name_bytes + 2;
    let mut words = vec![0u64; total_size.div_ceil(8)];
    if replace {
        // SAFETY: words is 8-byte aligned and sized for FILE_RENAME_INFORMATION + trailing UTF-16 name.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let hdr = unsafe { &mut *(words.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>()) };
        hdr.Anonymous.ReplaceIfExists = true;
        hdr.RootDirectory = target_dir.as_raw_handle() as HANDLE;
        hdr.FileNameLength = name_bytes as u32;
    } else {
        // SAFETY: words is 8-byte aligned and sized for FILE_LINK_INFORMATION + trailing UTF-16 name.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let hdr = unsafe { &mut *(words.as_mut_ptr().cast::<FILE_LINK_INFORMATION>()) };
        hdr.Anonymous.ReplaceIfExists = false;
        hdr.RootDirectory = target_dir.as_raw_handle() as HANDLE;
        hdr.FileNameLength = name_bytes as u32;
    }
    let ptr = words.as_mut_ptr().cast::<u8>();
    // SAFETY: words has at least header_offset + name_bytes bytes allocated.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let bytes = unsafe { std::slice::from_raw_parts_mut(ptr, total_size) };
    for (i, unit) in utf16.iter().enumerate() {
        let pos = header_offset + i * 2;
        bytes[pos..pos + 2].copy_from_slice(&unit.to_le_bytes());
    }
    // SAFETY: zeroed IO_STATUS_BLOCK is populated by NtSetInformationFile.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: tmp and target_dir are open handles; words is valid for total_size bytes.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let status = unsafe {
        NtSetInformationFile(
            tmp.as_raw_handle() as HANDLE,
            &mut iosb,
            words.as_ptr().cast::<c_void>(),
            total_size as u32,
            info_class,
        )
    };
    if status >= 0 {
        Ok(())
    } else {
        Err(status)
    }
}

pub(super) fn open_or_create_subdir(root_dir: &File, sub: &str) -> Result<File, ProposalError> {
    let dir = nt_create_relative(root_dir, sub, DIR_ACCESS, FILE_OPEN_IF, true)?
        .ok_or_else(|| ProposalError::Io("failed to open target subdir".into()))?;
    flush_dir_handle(root_dir)?;
    Ok(dir)
}

fn open_opt_subdir(root_dir: &File, rel_dir: Option<&str>) -> Result<Option<File>, ProposalError> {
    rel_dir
        .map(|sub| open_or_create_subdir(root_dir, sub))
        .transpose()
}

fn write_and_sync_temp_handle(tmp: &mut File, bytes: &[u8]) -> Result<(), ProposalError> {
    if let Err(err) = tmp.write_all(bytes).and_then(|()| tmp.sync_all()) {
        mark_handle_for_delete(tmp);
        return Err(ProposalError::Io(err.to_string()));
    }
    Ok(())
}

fn create_and_sync_temp(target_dir: &File, bytes: &[u8]) -> Result<File, ProposalError> {
    let tmp_name = next_temp_name();
    let mut tmp = nt_create_relative(
        target_dir,
        &tmp_name,
        FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE | SYNCHRONIZE,
        FILE_CREATE,
        false,
    )?
    .ok_or_else(|| ProposalError::Io("failed to create temp file".into()))?;
    write_and_sync_temp_handle(&mut tmp, bytes)?;
    Ok(tmp)
}

pub(super) fn open_subdir_at(
    parent: &File,
    sub: &str,
    create: bool,
) -> Result<Option<File>, ProposalError> {
    let disp = if create { FILE_OPEN_IF } else { FILE_OPEN };
    let res = nt_create_relative(parent, sub, DIR_ACCESS, disp, true)?;
    if create && res.is_some() {
        flush_dir_handle(parent)?;
    }
    Ok(res)
}

pub(super) fn open_verified_dir_handle(dir: &Path) -> Result<(File, PathBuf), ProposalError> {
    let handle = open_root_dir_handle(dir)?;
    let canon = final_path_from_handle(&handle)?;
    Ok((handle, canon))
}

pub(super) fn acquire_skill_mutation_lock_at(
    skills_dir: &File,
    skills_root_display: &Path,
    skill_id: &str,
) -> Result<SkillMutationLock, ProposalError> {
    let locks_dir = open_or_create_subdir(skills_dir, LOCKS_SUBDIR)?;
    let lock_name = format!("{skill_id}.lock");
    let file = nt_create_relative(
        &locks_dir,
        &lock_name,
        FILE_GENERIC_READ | FILE_GENERIC_WRITE | SYNCHRONIZE,
        FILE_OPEN_IF,
        false,
    )?
    .ok_or_else(|| ProposalError::Io("failed to open lock file".into()))?;
    let lock_path = skills_root_display.join(LOCKS_SUBDIR).join(lock_name);
    file.try_lock()
        .map_err(|err| super::map_try_lock_error(err, lock_path))?;
    Ok(SkillMutationLock::from_locked_file(file, locks_dir))
}

fn read_dir_info_batch(
    scan_dir: &File,
    first: bool,
    words: &mut [u64],
) -> Result<bool, ProposalError> {
    let info_class = if first {
        FileFullDirectoryRestartInfo
    } else {
        FileFullDirectoryInfo
    };
    let buf_bytes = words.len() * 8;
    // SAFETY: scan_dir is an independent open directory handle; words is 8-byte aligned and buf_bytes long.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let ok = unsafe {
        GetFileInformationByHandleEx(
            scan_dir.as_raw_handle() as HANDLE,
            info_class,
            words.as_mut_ptr().cast::<c_void>(),
            buf_bytes as u32,
        )
    };
    if ok == 0 {
        // SAFETY: GetLastError has no safety preconditions.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let code = unsafe { GetLastError() };
        if code == ERROR_NO_MORE_FILES {
            return Ok(false);
        }
        return Err(ProposalError::Io(
            std::io::Error::from_raw_os_error(code as i32).to_string(),
        ));
    }
    Ok(true)
}

fn parse_dir_info_buffer(
    buf: &[u8],
    entries: &mut Vec<(String, bool)>,
) -> Result<(), ProposalError> {
    let mut offset = 0usize;
    loop {
        if offset + DIR_INFO_HEADER_BYTES > buf.len() {
            break;
        }
        let next = u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap()) as usize;
        let attrs = u32::from_le_bytes(buf[offset + 56..offset + 60].try_into().unwrap());
        let name_len =
            u32::from_le_bytes(buf[offset + 60..offset + 64].try_into().unwrap()) as usize;
        let start = offset + DIR_INFO_HEADER_BYTES;
        let end = start.saturating_add(name_len);
        if end > buf.len() || !name_len.is_multiple_of(2) {
            return Err(ProposalError::UnsafeFile(
                "malformed directory entry".into(),
            ));
        }
        let units: Vec<u16> = buf[start..end]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        if let Ok(name) = String::from_utf16(&units) {
            if name != "." && name != ".." {
                let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
                    && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0;
                entries.push((name, is_dir));
            }
        }
        if next == 0 {
            break;
        }
        offset = offset.saturating_add(next);
    }
    Ok(())
}

pub(super) fn list_dir_entries_at(dir: &File) -> Result<Vec<(String, bool)>, ProposalError> {
    let scan_dir = nt_create_relative(
        dir,
        "",
        FILE_READ_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        FILE_OPEN,
        true,
    )?
    .ok_or_else(|| ProposalError::Io("failed to reopen directory handle for scan".into()))?;
    let mut entries = Vec::new();
    let mut words = vec![0u64; 2048];
    let buf_bytes = words.len() * 8;
    let mut first = true;
    while read_dir_info_batch(&scan_dir, first, &mut words)? {
        first = false;
        let ptr = words.as_ptr().cast::<u8>();
        // SAFETY: words has buf_bytes readable bytes populated by GetFileInformationByHandleEx.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let buf = unsafe { std::slice::from_raw_parts(ptr, buf_bytes) };
        parse_dir_info_buffer(buf, &mut entries)?;
    }
    Ok(entries)
}

pub(super) fn open_regular_nofollow_contained_at(
    root_dir: &File,
    rel_components: &[&str],
) -> Result<Option<File>, ProposalError> {
    if rel_components.is_empty() {
        return Err(ProposalError::UnsafeFile("empty relative path".into()));
    }
    let access = FILE_READ_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    let mut owned_cur: Option<File> = None;
    for comp in &rel_components[..rel_components.len() - 1] {
        let parent = owned_cur.as_ref().unwrap_or(root_dir);
        let Some(next) = nt_create_relative(parent, comp, access, FILE_OPEN, true)? else {
            return Ok(None);
        };
        owned_cur = Some(next);
    }
    let parent = owned_cur.as_ref().unwrap_or(root_dir);
    nt_create_relative(
        parent,
        rel_components[rel_components.len() - 1],
        access,
        FILE_OPEN,
        false,
    )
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
    let tmp = create_and_sync_temp(target_dir, bytes)?;
    let res = nt_set_relative_target(&tmp, target_dir, file_name, false);
    let sync_res = if res.is_ok() {
        tmp.sync_all().map_err(|e| ProposalError::Io(e.to_string()))
    } else {
        Ok(())
    };
    mark_handle_for_delete(&tmp);
    match res {
        Ok(()) => {
            sync_res?;
            flush_dir_handle(target_dir)?;
            Ok(())
        }
        Err(STATUS_OBJECT_NAME_COLLISION) => {
            Err(ProposalError::AlreadyExists(already_exists_id.to_owned()))
        }
        Err(status) => Err(nt_status_err(
            "NtSetInformationFile(FileLinkInformation)",
            status,
        )),
    }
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
    drop(nt_create_relative(
        target_dir,
        file_name,
        FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        FILE_OPEN,
        false,
    )?);
    let tmp = create_and_sync_temp(target_dir, bytes)?;
    for attempt in 0..8 {
        match nt_set_relative_target(&tmp, target_dir, file_name, true) {
            Ok(()) => break,
            Err(status)
                if matches!(status, STATUS_ACCESS_DENIED | STATUS_SHARING_VIOLATION)
                    && attempt < 7 =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(status) => {
                mark_handle_for_delete(&tmp);
                return Err(nt_status_err(
                    "NtSetInformationFile(FileRenameInformation)",
                    status,
                ));
            }
        }
    }
    tmp.sync_all()?;
    flush_dir_handle(target_dir)?;
    Ok(rel_dir
        .map_or_else(|| root_display.to_path_buf(), |s| root_display.join(s))
        .join(file_name))
}

pub(super) fn create_dir_private(path: &Path) -> Result<(), std::io::Error> {
    std::fs::create_dir(path)
}

/// The Windows profile already exists independently of the store. Its parent
/// is normally system-owned. Flush the profile and each changed level beneath
/// it, leaving the ordinary volume walk in place for unrelated paths.
pub(super) fn sync_profile_ancestors(dir: &Path) -> std::io::Result<bool> {
    let profile =
        directories::BaseDirs::new().and_then(|dirs| std::fs::canonicalize(dirs.home_dir()).ok());
    sync_from_profile(dir, profile, sync_dir_exact)
}

fn sync_from_profile(
    dir: &Path,
    profile: Option<PathBuf>,
    mut flush: impl FnMut(&Path) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    let Some(mut profile) = profile else {
        return Ok(false);
    };
    let Ok(relative) = dir.strip_prefix(&profile) else {
        return Ok(false);
    };
    if profile.parent().is_none() {
        return Ok(false);
    }
    for component in relative.components() {
        flush(&profile)?;
        profile.push(component);
    }
    Ok(true)
}

pub(super) fn same_sync_boundary(_anchor: &Path, candidate: &Path) -> Result<bool, std::io::Error> {
    // Stop explicitly before the NTFS volume root (e.g. `C:\`), which requires raw-volume admin
    // privileges to flush via FlushFileBuffers.
    Ok(candidate.parent().is_some())
}

pub(super) fn sync_dir_exact(dir: &Path) -> Result<(), std::io::Error> {
    open_dir_sync_handle(dir)?.sync_all()
}

#[cfg(test)]
#[path = "proposals_fs_win_tests.rs"]
mod win_error_path_tests;
