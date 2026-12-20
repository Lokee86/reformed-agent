//! Windows handle-relative (`NtCreateFile`) managed policy trust verification.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr::null_mut;

use windows_sys::core::{GUID, PWSTR};
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    NtCreateFile, FILE_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
    FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows_sys::Win32::Foundation::{
    HANDLE, MAX_PATH, OBJ_CASE_INSENSITIVE, STATUS_NOT_A_DIRECTORY, STATUS_OBJECT_NAME_NOT_FOUND,
    STATUS_OBJECT_PATH_NOT_FOUND, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileIdInfo, GetDriveTypeW, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
    GetVolumeInformationByHandleW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ID_INFO,
    FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_TRAVERSE, READ_CONTROL, SYNCHRONIZE, VOLUME_NAME_GUID,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows_sys::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramData, SHGetKnownFolderPath};

use super::schema::ManagedPolicyError;
use super::windows_acl::{
    verify_owner_and_dacl, DIR_WRITE_MASK, FILE_WRITE_MASK, PROGRAM_DATA_MASK, ROOT_SHARED_MASK,
};

/// Resolves the machine `ProgramData` directory via the Windows Known Folder API
/// (`SHGetKnownFolderPath`). That API expands `%SystemDrive%` from the process
/// environment, so the result must be the `ProgramData` folder on the drive of the
/// kernel's Windows directory, which the environment cannot change.
pub(super) fn resolve_program_data_dir() -> Result<PathBuf, ManagedPolicyError> {
    let path = known_folder(&FOLDERID_ProgramData)?;
    let mut wide = [0u16; MAX_PATH as usize];
    // SAFETY: `wide` holds `MAX_PATH` UTF-16 elements.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let written = unsafe { GetSystemWindowsDirectoryW(wide.as_mut_ptr(), MAX_PATH) };
    let windows = wide
        .get(..written as usize)
        .filter(|_| written < MAX_PATH)
        .unwrap_or_default();
    checked_program_data(path, Path::new(&OsString::from_wide(windows)))
}

fn checked_program_data(path: PathBuf, windows_dir: &Path) -> Result<PathBuf, ManagedPolicyError> {
    let Some(Component::Prefix(drive)) = windows_dir.components().next() else {
        return Err(ManagedPolicyError::UntrustedLocation(
            "unable to resolve the system drive".into(),
        ));
    };
    let mut expected = drive.as_os_str().to_owned();
    expected.push(r"\ProgramData");
    if !matches!(drive.kind(), Prefix::Disk(_)) || !path.as_os_str().eq_ignore_ascii_case(&expected)
    {
        return Err(ManagedPolicyError::UntrustedLocation(format!(
            "ProgramData resolved to {} rather than {}; check SystemDrive",
            path.display(),
            Path::new(&expected).display()
        )));
    }
    Ok(path)
}

pub(super) fn known_folder(id: &GUID) -> Result<PathBuf, ManagedPolicyError> {
    let mut wide: PWSTR = null_mut();
    // SAFETY: Both pointers are valid for the call. We free the returned allocation below.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let hr = unsafe { SHGetKnownFolderPath(id, 0, null_mut(), &mut wide) };
    let path = if hr >= 0 && !wide.is_null() {
        let mut len = 0usize;
        // SAFETY: A successful call returns a NUL-terminated UTF-16 string.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        unsafe {
            while *wide.add(len) != 0 {
                len += 1;
            }
            Some(PathBuf::from(OsString::from_wide(
                std::slice::from_raw_parts(wide, len),
            )))
        }
    } else {
        None
    };
    // SAFETY: The caller owns the returned allocation even on failure. Null is a no-op.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe { CoTaskMemFree(wide.cast()) };
    checked_known_folder(hr, path)
}

fn checked_known_folder(hr: i32, path: Option<PathBuf>) -> Result<PathBuf, ManagedPolicyError> {
    match path {
        Some(path) if hr >= 0 && path.is_absolute() => Ok(path),
        Some(_) if hr >= 0 => Err(ManagedPolicyError::UntrustedLocation(
            "resolved known folder is not an absolute path".into(),
        )),
        _ => Err(ManagedPolicyError::UntrustedLocation(format!(
            "SHGetKnownFolderPath failed (HRESULT=0x{:08x})",
            hr as u32
        ))),
    }
}

pub(super) fn require_trusted(cond: bool, msg: &str) -> Result<(), ManagedPolicyError> {
    if !cond {
        return Err(ManagedPolicyError::UntrustedLocation(msg.to_owned()));
    }
    Ok(())
}

pub(super) fn check_regular_non_reparse(
    attrs: u32,
    is_file: bool,
) -> Result<(), ManagedPolicyError> {
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !is_file {
        return Err(ManagedPolicyError::UnsafeFileType(
            "managed policy must be a regular non-reparse file".into(),
        ));
    }
    Ok(())
}

pub(super) fn check_dir_non_reparse(attrs: u32, is_dir: bool) -> Result<(), ManagedPolicyError> {
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !is_dir {
        return Err(ManagedPolicyError::UnsafeFileType(
            "managed policy ancestor must be a non-reparse directory".into(),
        ));
    }
    Ok(())
}

/// Traverses every ancestor directory of `path` using handle-relative `NtCreateFile`
/// (`RootDirectory = parent_handle`, `FILE_OPEN_REPARSE_POINT`), verifying each opened
/// handle for non-reparse directory status, persistent ACLs, trusted owner and
/// non-writable DACL before stepping to the next component. Opens the leaf relative
/// to its verified parent handle and reads bounded to `max_bytes`.
pub(super) fn verify_and_read_windows(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, ManagedPolicyError> {
    let (root_path, global_root, parent_segs, leaf) = split_windows_segments(path)?;
    let program_data_id = resolve_program_data_dir()
        .ok()
        .and_then(|p| open_dir_for_identity(&p));

    let mut cur_dir = nt_open_relative(None, &global_root, true)?.ok_or_else(|| {
        ManagedPolicyError::Unreadable(format!(
            "{} is not a machine-wide drive",
            root_path.display()
        ))
    })?;
    verify_local_volume_root_handle(&cur_dir)?;
    verify_dir_handle_security(&cur_dir, ROOT_SHARED_MASK)?;

    for seg in &parent_segs {
        let Some(next_dir) = nt_open_relative(Some(&cur_dir), seg, true)? else {
            return Ok(None);
        };
        let is_program_data =
            program_data_id.is_some_and(|pd_id| handle_file_identity(&next_dir) == Some(pd_id));
        let mask = if is_program_data {
            PROGRAM_DATA_MASK
        } else {
            DIR_WRITE_MASK
        };
        verify_dir_handle_security(&next_dir, mask)?;
        cur_dir = next_dir;
    }

    let Some(file) = nt_open_relative(Some(&cur_dir), &leaf, false)? else {
        return Ok(None);
    };
    let meta = file
        .metadata()
        .map_err(|e| ManagedPolicyError::Unreadable(e.to_string()))?;
    check_regular_non_reparse(meta.file_attributes(), meta.file_type().is_file())?;
    let handle = file.as_raw_handle() as HANDLE;
    verify_volume_acls(handle)?;
    verify_owner_and_dacl(handle, FILE_WRITE_MASK)?;

    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| ManagedPolicyError::Unreadable(e.to_string()))?;
    if buf.len() as u64 > max_bytes {
        return Err(ManagedPolicyError::TooLarge {
            bytes: buf.len() as u64,
            limit: max_bytes,
        });
    }
    Ok(Some(buf))
}

fn split_windows_segments(
    path: &Path,
) -> Result<(PathBuf, OsString, Vec<OsString>, OsString), ManagedPolicyError> {
    require_trusted(path.is_absolute(), "managed policy path must be absolute")?;
    let mut root = PathBuf::new();
    let mut global_root = OsString::new();
    let mut normals: Vec<OsString> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => {
                let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = p.kind() else {
                    return Err(ManagedPolicyError::UntrustedLocation(
                        "managed policy path must reside on a local disk volume".into(),
                    ));
                };
                global_root = OsString::from(format!(r"\GLOBAL??\{}:\", char::from(drive)));
                root.push(p.as_os_str());
            }
            Component::RootDir => {
                root.push(comp.as_os_str());
            }
            Component::Normal(seg) => normals.push(seg.to_os_string()),
            Component::CurDir | Component::ParentDir => {
                return Err(ManagedPolicyError::UntrustedLocation(
                    "managed policy path contains traversal components".into(),
                ));
            }
        }
    }
    let Some((leaf, parents)) = normals.split_last() else {
        return Err(ManagedPolicyError::UntrustedLocation(
            "managed policy path has no filename".into(),
        ));
    };
    Ok((root, global_root, parents.to_vec(), leaf.clone()))
}

/// Rewrites `C:\...` as `\GLOBAL??\C:\...` so `NtCreateFile` resolves the drive letter in the
/// machine namespace. A standard user can create `C:` in their own logon session's DOS device
/// directory (`\Sessions\0\DosDevices\<LUID>`), which Win32 paths and `\??` consult first.
fn global_nt_path(path: &Path) -> Option<OsString> {
    let mut comps = path.components();
    let (Some(Component::Prefix(prefix)), Some(Component::RootDir)) = (comps.next(), comps.next())
    else {
        return None;
    };
    let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
        return None;
    };
    let mut nt = OsString::from(format!(r"\GLOBAL??\{}:\", char::from(drive)));
    nt.push(comps.as_path());
    Some(nt)
}

/// Opens `segment` relative to `parent`, or as an absolute NT object path without one.
pub(super) fn nt_open_relative(
    parent: Option<&File>,
    segment: &OsStr,
    is_dir: bool,
) -> Result<Option<File>, ManagedPolicyError> {
    let mut wide: Vec<u16> = segment.encode_wide().collect();
    if wide.is_empty() || wide.contains(&0) {
        return Err(ManagedPolicyError::Unreadable(
            "invalid path segment for handle-relative open".into(),
        ));
    }
    let byte_len = u16::try_from(wide.len().saturating_mul(2)).map_err(|_| {
        ManagedPolicyError::Unreadable("path segment exceeds UNICODE_STRING".into())
    })?;
    let uname = UNICODE_STRING {
        Length: byte_len,
        MaximumLength: byte_len,
        Buffer: wide.as_mut_ptr(),
    };
    let oa = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.map_or(null_mut(), |p| p.as_raw_handle()),
        ObjectName: &uname,
        Attributes: OBJ_CASE_INSENSITIVE,
        ..Default::default()
    };
    let mut iosb = IO_STATUS_BLOCK::default();
    let desired_access = if is_dir {
        FILE_READ_ATTRIBUTES | FILE_TRAVERSE | READ_CONTROL | SYNCHRONIZE
    } else {
        FILE_READ_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE
    };
    let options = if is_dir {
        FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT
    } else {
        FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT
    };
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    let mut out_handle: HANDLE = null_mut();
    // SAFETY: `oa` points to valid `uname` backed by `wide` and a null or open `parent` handle.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let status = unsafe {
        NtCreateFile(
            &mut out_handle,
            desired_access,
            &oa,
            &mut iosb,
            null_mut(),
            0,
            share,
            FILE_OPEN,
            options,
            null_mut(),
            0,
        )
    };
    if status == STATUS_OBJECT_NAME_NOT_FOUND || status == STATUS_OBJECT_PATH_NOT_FOUND {
        return Ok(None);
    }
    if status == STATUS_NOT_A_DIRECTORY {
        return Err(ManagedPolicyError::UnsafeFileType(
            "managed policy ancestor is not a directory".into(),
        ));
    }
    if status < 0 || out_handle.is_null() {
        return Err(ManagedPolicyError::Unreadable(format!(
            "NtCreateFile failed (NTSTATUS=0x{:08x})",
            status as u32
        )));
    }
    // SAFETY: `NtCreateFile` returned success (`status >= 0`) with a valid owned handle.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let owned = unsafe { OwnedHandle::from_raw_handle(out_handle.cast()) };
    Ok(Some(File::from(owned)))
}

fn handle_file_identity(file: &File) -> Option<(u64, [u8; 16])> {
    let mut info = std::mem::MaybeUninit::<FILE_ID_INFO>::uninit();
    // SAFETY: `file` is an open handle and `info` is writable `FILE_ID_INFO` storage.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileIdInfo,
            info.as_mut_ptr().cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return None;
    }
    // SAFETY: `GetFileInformationByHandleEx(FileIdInfo)` succeeded and initialized `info`.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let info = unsafe { info.assume_init() };
    Some((info.VolumeSerialNumber, info.FileId.Identifier))
}

pub(super) fn open_dir_for_identity(path: &Path) -> Option<(u64, [u8; 16])> {
    let f = nt_open_relative(None, &global_nt_path(path)?, true).ok()??;
    let meta = f.metadata().ok()?;
    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !meta.file_type().is_dir() {
        return None;
    }
    handle_file_identity(&f)
}

fn verify_volume_acls(handle: HANDLE) -> Result<(), ManagedPolicyError> {
    let mut flags: u32 = 0;
    // SAFETY: `handle` is an open file/directory handle; null pointers request only volume flags.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let vol_ok = unsafe {
        GetVolumeInformationByHandleW(
            handle,
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            null_mut(),
            0,
        )
    };
    let has_acls = vol_ok != 0 && (flags & FILE_PERSISTENT_ACLS) != 0;
    require_trusted(has_acls, "volume lacks persistent ACLs")
}

/// Returns true iff `guid_path` is an exact Windows volume GUID root (`\\?\Volume{...}\`)
/// with no trailing subdirectory path (excluding SUBST drives and UNC shares).
pub(super) fn is_volume_guid_root(guid_path: &str) -> bool {
    guid_path
        .strip_prefix(r"\\?\Volume{")
        .and_then(|rest| rest.split_once(r"}\"))
        .is_some_and(|(guid, tail)| !guid.is_empty() && tail.is_empty())
}

/// Proves that `dir` is an actual local fixed-disk volume root (`DRIVE_FIXED` + exact
/// `\\?\Volume{...}\` canonical path), rejecting SUBST drives and mapped network drives.
pub(super) fn verify_local_volume_root_handle(dir: &File) -> Result<(), ManagedPolicyError> {
    const DRIVE_FIXED: u32 = 3;
    let handle = dir.as_raw_handle() as HANDLE;
    let flags = FILE_NAME_NORMALIZED | VOLUME_NAME_GUID;
    // SAFETY: `handle` is open; zero-length call queries required UTF-16 buffer length.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let needed = unsafe { GetFinalPathNameByHandleW(handle, null_mut(), 0, flags) };
    require_trusted(needed != 0, "root handle is not a local volume root")?;
    let mut wide = vec![0u16; needed as usize];
    // SAFETY: `wide` has `needed` UTF-16 elements.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let written = unsafe { GetFinalPathNameByHandleW(handle, wide.as_mut_ptr(), needed, flags) };
    let written = checked_volume_length(written, wide.len())?;
    let guid_str = String::from_utf16_lossy(&wide[..written]);
    require_trusted(
        is_volume_guid_root(&guid_str),
        "root handle is not an actual volume root (SUBST or subpath rejected)",
    )?;
    wide[written] = 0;
    // SAFETY: `wide` is NUL-terminated UTF-16 volume GUID root path.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let drive_type = unsafe { GetDriveTypeW(wide.as_ptr()) };
    require_trusted(
        drive_type == DRIVE_FIXED,
        "managed policy volume must be a local fixed disk",
    )
}

pub(super) fn verify_dir_handle_security(
    dir: &File,
    write_mask: u32,
) -> Result<(), ManagedPolicyError> {
    let meta = dir
        .metadata()
        .map_err(|e| ManagedPolicyError::Unreadable(e.to_string()))?;
    check_dir_non_reparse(meta.file_attributes(), meta.file_type().is_dir())?;
    let handle = dir.as_raw_handle() as HANDLE;
    verify_volume_acls(handle)?;
    verify_owner_and_dacl(handle, write_mask)
}

fn checked_volume_length(written: u32, capacity: usize) -> Result<usize, ManagedPolicyError> {
    let written = written as usize;
    if written == 0 || written >= capacity {
        return Err(ManagedPolicyError::UntrustedLocation(
            "unable to resolve local volume GUID root".into(),
        ));
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::super::default_managed_policy_path;
    use super::*;
    use windows_sys::Wdk::Storage::FileSystem::NtCreateDirectoryObject;
    use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    #[test]
    fn known_folder_ignores_the_program_data_environment() {
        const EXPECTED: &str = "HERMES_TEST_EXPECTED_POLICY_PATH";
        if let Some(expected) = std::env::var_os(EXPECTED) {
            let path = default_managed_policy_path().expect("known folder path");
            assert_eq!(path, Path::new(&expected));
            assert!(!path.starts_with(std::env::var_os("ProgramData").unwrap()));
            return;
        }
        // Change only the child environment. Other tests can read it concurrently.
        let tmp = tempfile::tempdir().unwrap();
        let test = "known_folder_ignores_the_program_data_environment";
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(test)
            .env(EXPECTED, default_managed_policy_path().unwrap())
            .env("ProgramData", tmp.path())
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
    }

    #[test]
    fn system_drive_cannot_move_the_machine_policy() {
        const REDIRECTED: &str = "HERMES_TEST_REDIRECTED_SYSTEM_DRIVE";
        if let Some(drive) = std::env::var_os(REDIRECTED) {
            let moved = Path::new(&drive).join("ProgramData");
            assert_eq!(known_folder(&FOLDERID_ProgramData).unwrap(), moved);
            assert!(matches!(
                default_managed_policy_path(),
                Err(ManagedPolicyError::UntrustedLocation(_))
            ));
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("ProgramData")).unwrap();
        let test = "system_drive_cannot_move_the_machine_policy";
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(test)
            .env(REDIRECTED, tmp.path())
            .env("SystemDrive", tmp.path())
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
    }

    #[test]
    fn program_data_must_sit_at_the_system_drive_root() {
        for (path, windows) in [
            (r"C:\ProgramData", r"C:\WINDOWS"),
            (r"c:\programdata", r"C:\Windows"),
        ] {
            assert_eq!(
                checked_program_data(PathBuf::from(path), Path::new(windows)),
                Ok(PathBuf::from(path))
            );
        }
        for (path, windows) in [
            (r"E:\ProgramData", r"C:\Windows"),
            (r"C:\Users\heron\ProgramData", r"C:\Windows"),
            (r"C:\ProgramData", ""),
            (r"\\willow\bridge\ProgramData", r"\\willow\bridge\Windows"),
        ] {
            assert!(matches!(
                checked_program_data(PathBuf::from(path), Path::new(windows)),
                Err(ManagedPolicyError::UntrustedLocation(_))
            ));
        }
    }

    #[test]
    fn known_folder_failures_and_short_volume_buffers_are_untrusted() {
        assert!(matches!(
            known_folder(&GUID::from_u128(0)),
            Err(ManagedPolicyError::UntrustedLocation(_))
        ));
        for (hr, path) in [
            (-1, Some(PathBuf::from(r"C:\stale"))),
            (0, None),
            (0, Some(PathBuf::from("relative"))),
        ] {
            assert!(matches!(
                checked_known_folder(hr, path),
                Err(ManagedPolicyError::UntrustedLocation(_))
            ));
        }
        for written in [0, 8, 9] {
            assert!(matches!(
                checked_volume_length(written, 8),
                Err(ManagedPolicyError::UntrustedLocation(_))
            ));
        }
    }

    #[test]
    fn a_pipe_has_no_volume_file_identity() {
        let (reader, _writer) = std::io::pipe().unwrap();
        let file = File::from(OwnedHandle::from(reader));
        assert!(handle_file_identity(&file).is_none());
    }

    #[test]
    fn drive_paths_resolve_in_the_global_namespace() {
        for (path, nt) in [
            (r"C:\", r"\GLOBAL??\C:\"),
            (r"d:\ProgramData\Heron", r"\GLOBAL??\D:\ProgramData\Heron"),
            (r"\\?\C:\ProgramData", r"\GLOBAL??\C:\ProgramData"),
        ] {
            assert_eq!(global_nt_path(Path::new(path)), Some(OsString::from(nt)));
        }
        for path in [r"C:ProgramData", r"\ProgramData", r"\\willow\bridge\policy"] {
            assert_eq!(global_nt_path(Path::new(path)), None);
        }
    }

    #[link(name = "ntdll", kind = "raw-dylib")]
    extern "system" {
        fn NtCreateSymbolicLinkObject(
            link: *mut HANDLE,
            access: u32,
            attributes: *const OBJECT_ATTRIBUTES,
            target: *const UNICODE_STRING,
        ) -> i32;
        fn NtSetInformationProcess(
            process: HANDLE,
            class: u32,
            info: *const std::ffi::c_void,
            length: u32,
        ) -> i32;
    }

    /// Maps `letter:` to `\GLOBAL??\<target>` in a DOS device map private to this process.
    fn map_process_drive(letter: u8, target: &OsStr) {
        const DIRECTORY_ALL_ACCESS: u32 = 0xF000F;
        const SYMBOLIC_LINK_ALL_ACCESS: u32 = 0xF0001;
        const PROCESS_DEVICE_MAP: u32 = 23;
        let mut name: Vec<u16> = format!("{}:", char::from(letter)).encode_utf16().collect();
        let mut dest: Vec<u16> = OsStr::new(r"\GLOBAL??\").encode_wide().collect();
        dest.extend(target.encode_wide());
        let unicode = |wide: &mut Vec<u16>| UNICODE_STRING {
            Length: (wide.len() * 2) as u16,
            MaximumLength: (wide.len() * 2) as u16,
            Buffer: wide.as_mut_ptr(),
        };
        let (name, dest) = (unicode(&mut name), unicode(&mut dest));
        let anonymous = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            ..Default::default()
        };
        let (mut dir, mut link): (HANDLE, HANDLE) = (null_mut(), null_mut());
        // SAFETY: Every pointer refers to a live local. The directory and link handles stay open
        // for the rest of this (child) process, which keeps the mapping alive.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        unsafe {
            assert_eq!(
                NtCreateDirectoryObject(&mut dir, DIRECTORY_ALL_ACCESS, &anonymous),
                0
            );
            let named = OBJECT_ATTRIBUTES {
                RootDirectory: dir,
                ObjectName: &name,
                ..anonymous
            };
            assert_eq!(
                NtCreateSymbolicLinkObject(&mut link, SYMBOLIC_LINK_ALL_ACCESS, &named, &dest),
                0
            );
            let map = (&dir as *const HANDLE).cast();
            let len = size_of::<HANDLE>() as u32;
            assert_eq!(
                NtSetInformationProcess(GetCurrentProcess(), PROCESS_DEVICE_MAP, map, len),
                0
            );
        }
    }

    #[test]
    fn a_drive_letter_outside_the_global_namespace_cannot_hold_the_machine_policy() {
        const CHILD: &str = "HERMES_TEST_PRIVATE_DRIVE_MAP";
        if std::env::var_os(CHILD).is_none() {
            let test = "a_drive_letter_outside_the_global_namespace_cannot_hold_the_machine_policy";
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .arg(test)
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{output:?}"
            );
            return;
        }
        // A spare letter for the system volume, defined outside `\GLOBAL??`, stands in for a
        // `C:` that a standard user redefines in their own logon session.
        let system = default_managed_policy_path().unwrap();
        let drive = system.components().next().unwrap().as_os_str();
        // SAFETY: `GetLogicalDrives` takes no arguments.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let used = unsafe { GetLogicalDrives() };
        let spare = (b'D'..=b'Z')
            .rev()
            .find(|letter| used & (1 << (letter - b'A')) == 0)
            .unwrap();
        map_process_drive(spare, drive);
        let policy = |drive: &str| PathBuf::from(format!(r"{drive}\ProgramData\Heron\policy.json"));
        let spare = format!("{}:", char::from(spare));
        assert!(Path::new(&format!(r"{spare}\Windows")).is_dir());
        let system = drive.to_str().unwrap();
        assert_eq!(verify_and_read_windows(&policy(system), 1024), Ok(None));
        assert!(verify_and_read_windows(&policy(&spare), 1024).is_err());
    }
}
