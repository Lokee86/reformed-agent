//! Windows kernel handle-anchored (`NtCreateFile` + `GetFileInformationByHandleEx`)
//! skill bundle traversal with live entry budgets and reparse-point rejection.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::path::{Component, Path, PathBuf, Prefix};

use super::{read_bounded_limit, WalkBudget};
use crate::admission::AdmissionError;
use crate::guard::{MAX_SINGLE_SKILL_FILE_BYTES, MAX_SKILL_FILE_COUNT};

const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;

const FILE_READ_DATA: u32 = 0x0000_0001;
const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
const SYNCHRONIZE: u32 = 0x0010_0000;
const FILE_SHARE_ALL: u32 = 0x0000_0007;
const FILE_OPEN: u32 = 1;
const OBJ_CASE_INSENSITIVE: u32 = 0x0000_0040;
const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
const FILE_OPEN_REPARSE_POINT_NT: u32 = 0x0020_0000;

const FILE_FULL_DIRECTORY_INFO: i32 = 14;
const FILE_FULL_DIRECTORY_RESTART_INFO: i32 = 15;
const ERROR_NO_MORE_FILES: i32 = 18;
const DIR_INFO_HEADER_BYTES: usize = 68;
const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xC000_0034;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: *mut c_void,
    object_name: *const UnicodeString,
    attributes: u32,
    security_descriptor: *mut c_void,
    security_quality_of_service: *mut c_void,
}

#[repr(C)]
struct IoStatusBlock {
    status: i32,
    information: usize,
}

#[repr(C)]
struct FileFullDirInfo {
    next_entry_offset: u32,
    file_index: u32,
    creation_time: i64,
    last_access_time: i64,
    last_write_time: i64,
    change_time: i64,
    end_of_file: i64,
    allocation_size: i64,
    file_attributes: u32,
    file_name_length: u32,
    ea_size: u32,
    file_name: [u16; 1],
}

#[link(name = "ntdll")]
extern "system" {
    fn NtCreateFile(
        file_handle: *mut *mut c_void,
        desired_access: u32,
        object_attributes: *const ObjectAttributes,
        io_status_block: *mut IoStatusBlock,
        allocation_size: *const i64,
        file_attributes: u32,
        share_access: u32,
        create_disposition: u32,
        create_options: u32,
        ea_buffer: *mut c_void,
        ea_length: u32,
    ) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetFileInformationByHandleEx(
        file: *mut c_void,
        file_information_class: i32,
        file_information: *mut c_void,
        buffer_size: u32,
    ) -> i32;
}

fn open_root_dir_handle(path: &Path) -> Result<File, AdmissionError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let meta = file.metadata()?;
    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !meta.file_type().is_dir() {
        return Err(AdmissionError::UnsafeFile(
            "skill root is not a real directory".into(),
        ));
    }
    Ok(file)
}

fn open_relative_raw(parent: &File, name: &str, kind_flag: u32) -> Result<File, i32> {
    let utf16: Vec<u16> = std::ffi::OsStr::new(name).encode_wide().collect();
    let Ok(byte_len) = u16::try_from(utf16.len().saturating_mul(2)) else {
        return Err(-1);
    };
    let ustr = UnicodeString {
        length: byte_len,
        maximum_length: byte_len,
        buffer: utf16.as_ptr(),
    };
    let oa = ObjectAttributes {
        length: std::mem::size_of::<ObjectAttributes>() as u32,
        root_directory: parent.as_raw_handle(),
        object_name: &ustr,
        attributes: OBJ_CASE_INSENSITIVE,
        security_descriptor: std::ptr::null_mut(),
        security_quality_of_service: std::ptr::null_mut(),
    };
    let mut iosb = IoStatusBlock {
        status: 0,
        information: 0,
    };
    let mut handle: *mut c_void = std::ptr::null_mut();
    let options = FILE_OPEN_REPARSE_POINT_NT | FILE_SYNCHRONOUS_IO_NONALERT | kind_flag;
    // SAFETY: all pointers reference valid stack values for the duration of NtCreateFile.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            FILE_READ_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &oa,
            &mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_ALL,
            FILE_OPEN,
            options,
            std::ptr::null_mut(),
            0,
        )
    };
    if status < 0 || handle.is_null() {
        return Err(status);
    }
    // SAFETY: handle is a valid kernel handle newly opened by NtCreateFile.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    Ok(unsafe { File::from_raw_handle(handle as RawHandle) })
}

fn open_relative_handle(parent: &File, name: &str, want_dir: bool) -> Result<File, AdmissionError> {
    let kind_flag = if want_dir {
        FILE_DIRECTORY_FILE
    } else {
        FILE_NON_DIRECTORY_FILE
    };
    let file = open_relative_raw(parent, name, kind_flag).map_err(|status| {
        AdmissionError::UnsafeFile(format!(
            "cannot open relative handle '{name}' (NTSTATUS 0x{:08x})",
            status as u32
        ))
    })?;
    let meta = file.metadata()?;
    let is_reparse = (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
    let type_ok = if want_dir {
        meta.file_type().is_dir()
    } else {
        meta.file_type().is_file()
    };
    if is_reparse || !type_ok {
        return Err(AdmissionError::UnsafeFile(format!(
            "reparse point or unexpected type rejected: {name}"
        )));
    }
    Ok(file)
}

fn enumerate_handle_entries_bounded(
    dir: &File,
    budget: &mut WalkBudget,
) -> Result<Vec<(String, u32)>, AdmissionError> {
    let mut buf = vec![0u64; 2048];
    let mut out = Vec::new();
    let mut first = true;
    loop {
        let info_class = if first {
            first = false;
            FILE_FULL_DIRECTORY_RESTART_INFO
        } else {
            FILE_FULL_DIRECTORY_INFO
        };
        let byte_cap = (buf.len() * std::mem::size_of::<u64>()) as u32;
        // SAFETY: dir is a valid open directory handle; buf is 8-byte aligned and writable.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let ok = unsafe {
            GetFileInformationByHandleEx(
                dir.as_raw_handle(),
                info_class,
                buf.as_mut_ptr().cast::<c_void>(),
                byte_cap,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_NO_MORE_FILES) {
                break;
            }
            return Err(AdmissionError::Io(format!(
                "directory enumeration failed: {err}"
            )));
        }
        let ptr = buf.as_ptr().cast::<u8>();
        let len = byte_cap as usize;
        // SAFETY: buf is valid memory of len bytes.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let raw_bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
        parse_dir_info_buffer(raw_bytes, budget, &mut out)?;
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn parse_dir_info_buffer(
    buf: &[u8],
    budget: &mut WalkBudget,
    out: &mut Vec<(String, u32)>,
) -> Result<(), AdmissionError> {
    let mut offset = 0usize;
    loop {
        if !offset.is_multiple_of(std::mem::align_of::<FileFullDirInfo>())
            || offset.saturating_add(DIR_INFO_HEADER_BYTES) > buf.len()
        {
            return Err(AdmissionError::Io("invalid directory info offset".into()));
        }
        // SAFETY: offset is verified aligned and within bounds for FileFullDirInfo header.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let info = unsafe { &*(buf.as_ptr().add(offset).cast::<FileFullDirInfo>()) };
        let name_bytes = info.file_name_length as usize;
        if name_bytes == 0
            || !name_bytes.is_multiple_of(2)
            || offset
                .saturating_add(DIR_INFO_HEADER_BYTES)
                .saturating_add(name_bytes)
                > buf.len()
        {
            return Err(AdmissionError::Io(
                "invalid directory entry name length".into(),
            ));
        }
        let name_ptr = std::ptr::addr_of!(info.file_name).cast::<u16>();
        // SAFETY: name_bytes is even and verified within buf bounds.
        // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
        let slice = unsafe { std::slice::from_raw_parts(name_ptr, name_bytes / 2) };
        let is_dot = slice == [b'.' as u16] || slice == [b'.' as u16, b'.' as u16];
        if !is_dot {
            budget.record_entry()?;
            let name = String::from_utf16(slice)
                .map_err(|_| AdmissionError::UnsafeFile("non-UTF-16 entry in skill dir".into()))?;
            if name.eq_ignore_ascii_case(".git") {
                return Err(AdmissionError::UnsafeFile(
                    "skill dir must not contain .git".into(),
                ));
            }
            out.push((name, info.file_attributes));
        }
        if info.next_entry_offset == 0 {
            break;
        }
        let step = info.next_entry_offset as usize;
        if step < DIR_INFO_HEADER_BYTES || offset.checked_add(step).is_none_or(|n| n >= buf.len()) {
            return Err(AdmissionError::Io("invalid next_entry_offset".into()));
        }
        offset += step;
    }
    Ok(())
}

fn open_anchored_dir_handle(root: &Path, rel_segments: &[&str]) -> Result<File, AdmissionError> {
    let mut cur = open_root_dir_handle(root)?;
    for seg in rel_segments {
        cur = open_relative_handle(&cur, seg, true)?;
    }
    Ok(cur)
}

pub(super) fn walk_root_anchored(
    skills_root: &Path,
    rel_segments: &[&str],
    budget: &mut WalkBudget,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), AdmissionError> {
    let cur = open_anchored_dir_handle(skills_root, rel_segments)?;
    walk_win_handle(&cur, "", 0, budget, out)
}

pub(super) fn read_anchored_regular_file(
    root: &Path,
    dir_segments: &[&str],
    file_name: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, AdmissionError> {
    let dir = open_anchored_dir_handle(root, dir_segments)?;
    let file = open_relative_handle(&dir, file_name, false)?;
    read_bounded_limit(file, max_bytes)
}

pub(super) struct AnchoredDirHandle(File);

pub(super) enum PlatformGitEntry {
    Absent,
    Directory(AnchoredDirHandle),
    RegularFile(Vec<u8>),
    Unsafe,
}

fn split_windows_root_and_segments(
    abs_path: &Path,
) -> Result<(PathBuf, Vec<String>), AdmissionError> {
    let mut root: Option<PathBuf> = None;
    let mut segs = Vec::new();
    for comp in abs_path.components() {
        match comp {
            Component::Prefix(p) => match p.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                    root = Some(PathBuf::from(format!("{}:\\", drive as char)));
                }
                _ => {
                    return Err(AdmissionError::UnsafeFile(
                        "unsupported Windows path prefix".into(),
                    ));
                }
            },
            Component::RootDir | Component::CurDir => {}
            Component::Normal(os) => {
                let s = os
                    .to_str()
                    .ok_or_else(|| AdmissionError::UnsafeFile("non-UTF-8 path component".into()))?;
                segs.push(s.to_owned());
            }
            Component::ParentDir => {
                return Err(AdmissionError::UnsafeFile(
                    "parent path traversal component rejected".into(),
                ));
            }
        }
    }
    let root =
        root.ok_or_else(|| AdmissionError::UnsafeFile("missing Windows drive root".into()))?;
    Ok((root, segs))
}

pub(super) fn open_verified_chain(
    abs_path: &Path,
) -> Result<Vec<AnchoredDirHandle>, AdmissionError> {
    let (root, segs) = split_windows_root_and_segments(abs_path)?;
    let mut chain = vec![AnchoredDirHandle(open_root_dir_handle(&root)?)];
    for seg in segs {
        let next = open_relative_handle(&chain.last().unwrap().0, &seg, true)?;
        chain.push(AnchoredDirHandle(next));
    }
    Ok(chain)
}

impl AnchoredDirHandle {
    pub(super) fn open_subdir(&self, name: &str) -> Result<Self, AdmissionError> {
        open_relative_handle(&self.0, name, true).map(Self)
    }

    pub(super) fn read_regular_file(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, AdmissionError> {
        let file = open_relative_handle(&self.0, name, false)?;
        read_bounded_limit(file, max_bytes)
    }

    pub(super) fn list_regular_entries(
        &self,
        max_entries: usize,
    ) -> Result<Vec<String>, AdmissionError> {
        list_regular_entries_from_handle(&self.0, max_entries)
    }

    pub(super) fn inspect_git_entry(&self) -> PlatformGitEntry {
        let file = match open_relative_raw(&self.0, ".git", 0) {
            Ok(f) => f,
            Err(status) if (status as u32) == STATUS_OBJECT_NAME_NOT_FOUND => {
                return PlatformGitEntry::Absent;
            }
            Err(_) => return PlatformGitEntry::Unsafe,
        };
        let Some((attrs, is_file)) = file
            .metadata()
            .ok()
            .filter(|m| (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) == 0)
            .map(|m| (m.file_attributes(), m.file_type().is_file()))
        else {
            return PlatformGitEntry::Unsafe;
        };
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            PlatformGitEntry::Directory(Self(file))
        } else {
            is_file
                .then(|| read_bounded_limit(file, 4096).ok())
                .flatten()
                .map_or(PlatformGitEntry::Unsafe, PlatformGitEntry::RegularFile)
        }
    }
}

fn list_regular_entries_from_handle(
    dir: &File,
    max_entries: usize,
) -> Result<Vec<String>, AdmissionError> {
    let mut budget = WalkBudget::default();
    let entries = enumerate_handle_entries_bounded(dir, &mut budget)?;
    let mut names: Vec<String> = entries
        .into_iter()
        .filter(|(_, attrs)| {
            (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0 && (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0
        })
        .map(|(name, _)| name)
        .collect();
    names.sort();
    names.truncate(max_entries);
    Ok(names)
}

pub(super) fn list_anchored_dir_entries(
    root: &Path,
    dir_segments: &[&str],
    max_entries: usize,
) -> Result<Vec<String>, AdmissionError> {
    let dir = open_anchored_dir_handle(root, dir_segments)?;
    list_regular_entries_from_handle(&dir, max_entries)
}

fn walk_win_handle(
    dir: &File,
    prefix: &str,
    depth: usize,
    budget: &mut WalkBudget,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), AdmissionError> {
    let entries = enumerate_handle_entries_bounded(dir, budget)?;
    for (name, attrs) in entries {
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(AdmissionError::UnsafeFile(format!(
                "reparse point rejected: {name}"
            )));
        }
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            budget.record_dir(depth + 1)?;
            let child = open_relative_handle(dir, &name, true)?;
            walk_win_handle(&child, &rel, depth + 1, budget, out)?;
        } else {
            if out.len() >= MAX_SKILL_FILE_COUNT {
                return Err(AdmissionError::BudgetExceeded(
                    "too many files in skill dir".into(),
                ));
            }
            let file = open_relative_handle(dir, &name, false)?;
            out.insert(rel, read_bounded_limit(file, MAX_SINGLE_SKILL_FILE_BYTES)?);
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "admission_fs_win_tests.rs"]
mod win_edge_tests;

#[cfg(test)]
mod win_coverage_tests {
    use super::*;

    #[repr(align(8))]
    struct AlignedBuf([u8; 160]);

    #[test]
    fn open_root_dir_handle_rejects_regular_file() {
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("regular.txt");
        std::fs::write(&file_path, "x").unwrap();
        assert!(matches!(
            open_root_dir_handle(&file_path),
            Err(AdmissionError::UnsafeFile(_))
        ));
    }

    #[test]
    fn enumerate_handle_entries_fails_on_non_directory_handle() {
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("not_dir.txt");
        std::fs::write(&file_path, "x").unwrap();
        let file = File::open(&file_path).unwrap();
        let mut budget = WalkBudget::default();
        assert!(matches!(
            enumerate_handle_entries_bounded(&file, &mut budget),
            Err(AdmissionError::Io(_))
        ));
    }

    #[test]
    fn parse_dir_info_buffer_rejects_malformed_headers_names_and_offsets() {
        let mut budget = WalkBudget::default();
        let mut out = Vec::new();

        assert!(matches!(
            parse_dir_info_buffer(&[0u8; 8], &mut budget, &mut out),
            Err(AdmissionError::Io(_))
        ));

        let zero_name = AlignedBuf([0u8; 160]);
        assert!(matches!(
            parse_dir_info_buffer(&zero_name.0, &mut budget, &mut out),
            Err(AdmissionError::Io(_))
        ));

        let mut bad_next = AlignedBuf([0u8; 160]);
        bad_next.0[0..4].copy_from_slice(&8u32.to_le_bytes());
        bad_next.0[60..64].copy_from_slice(&2u32.to_le_bytes());
        bad_next.0[68..70].copy_from_slice(&(b'a' as u16).to_le_bytes());
        assert!(matches!(
            parse_dir_info_buffer(&bad_next.0, &mut budget, &mut out),
            Err(AdmissionError::Io(_))
        ));
    }

    #[test]
    fn walk_win_handle_rejects_reparse_point_and_file_count_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let skill = tmp.path().join("skill");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&skill).unwrap();
        let link = skill.join("junc");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .status()
            .unwrap();
        assert!(status.success());

        let skill_dir = open_root_dir_handle(&skill).unwrap();
        let mut budget = WalkBudget::default();
        let mut out = BTreeMap::new();
        assert!(matches!(
            walk_win_handle(&skill_dir, "", 0, &mut budget, &mut out),
            Err(AdmissionError::UnsafeFile(_))
        ));

        let budget_dir_path = tmp.path().join("budget_skill");
        std::fs::create_dir_all(&budget_dir_path).unwrap();
        std::fs::write(budget_dir_path.join("overflow.txt"), "x").unwrap();
        let budget_dir = open_root_dir_handle(&budget_dir_path).unwrap();
        let mut full_out: BTreeMap<String, Vec<u8>> = (0..MAX_SKILL_FILE_COUNT)
            .map(|i| (format!("f{i}"), Vec::new()))
            .collect();
        let mut budget = WalkBudget::default();
        assert!(matches!(
            walk_win_handle(&budget_dir, "", 0, &mut budget, &mut full_out),
            Err(AdmissionError::BudgetExceeded(_))
        ));
    }
}
