//! The Windows walk for [`super::resolve`]: every component after the volume root is opened
//! inside the handle of the folder before it.

use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
use std::path::{Component, Path, PathBuf};

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    NtCreateFile, FILE_OPEN, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows_sys::Win32::Foundation::{OBJ_CASE_INSENSITIVE, UNICODE_STRING};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::super::{Refused, SensitivePolicy};
use super::{check_safe_path, has_dir_suffix, MAX_SYMLINK_DEPTH};

fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn open_dir_pinned(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    // Omit `FILE_SHARE_DELETE` so NTFS blocks rename/replacement whilst ancestor handles stay open.
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Opens `name`, one path component, inside the directory `dir` refers to, as `openat` does on
/// Unix: the name is looked up in that directory object, whatever its path now leads to, and a
/// link at `name` is opened itself (`FILE_OPEN_REPARSE_POINT`), not followed. It is not shared
/// for delete, so whilst held it cannot be renamed away, and the folder holding it is not empty
/// and so cannot become a reparse point.
fn open_windows_child(dir: &std::fs::File, name: &std::ffi::OsStr) -> Option<std::fs::File> {
    let mut wide: Vec<u16> = name.encode_wide().collect();
    let bytes = u16::try_from(wide.len() * 2).ok()?;
    let object_name = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: wide.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: u32::try_from(std::mem::size_of::<OBJECT_ATTRIBUTES>()).ok()?,
        RootDirectory: dir.as_raw_handle(),
        ObjectName: &object_name,
        Attributes: OBJ_CASE_INSENSITIVE,
        ..OBJECT_ATTRIBUTES::default()
    };
    let (mut handle, mut status) = (std::ptr::null_mut(), IO_STATUS_BLOCK::default());
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
    let opts = FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT;
    // SAFETY: every pointer refers to a local that outlives the call, and `dir` stays open.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let result = unsafe {
        NtCreateFile(
            &mut handle,
            FILE_GENERIC_READ,
            &attributes,
            &mut status,
            std::ptr::null(),
            0,
            share,
            FILE_OPEN,
            opts,
            std::ptr::null(),
            0,
        )
    };
    // SAFETY: a non-negative status means `handle` is a new open handle that nothing else owns.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    (result >= 0).then(|| unsafe { std::fs::File::from_raw_handle(handle) })
}

/// The target of the symbolic link or junction `link`, read from that handle with
/// `FSCTL_GET_REPARSE_POINT`, so no path is resolved again (a drive letter can be redefined
/// after the walk opened the link). Any other reparse point, or none, gives `None`.
fn reparse_target(link: &std::fs::File) -> Option<PathBuf> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::MAXIMUM_REPARSE_DATA_BUFFER_SIZE;
    use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    // The largest reparse data a file can hold, so one call reads it whole.
    let mut data = vec![0u8; MAXIMUM_REPARSE_DATA_BUFFER_SIZE as usize];
    let mut written = 0u32;
    // SAFETY: the output pointer and length describe `data`, `written` outlives the call, and no
    // input buffer is passed. Every handle the walk opens is synchronous, so no OVERLAPPED.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let done = unsafe {
        DeviceIoControl(
            link.as_raw_handle(),
            FSCTL_GET_REPARSE_POINT,
            std::ptr::null(),
            0,
            data.as_mut_ptr().cast(),
            MAXIMUM_REPARSE_DATA_BUFFER_SIZE,
            &mut written,
            std::ptr::null_mut(),
        )
    };
    if done == 0 {
        return None;
    }
    parse_reparse(data.get(..usize::try_from(written).ok()?)?)
}

fn le_u16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn le_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn reparse_substitute_span(data: &[u8]) -> Option<(&[u8], bool)> {
    use windows_sys::Wdk::Storage::FileSystem::SYMLINK_FLAG_RELATIVE;
    use windows_sys::Win32::System::SystemServices::{
        IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK,
    };

    let (names, relative) = match le_u32(data, 0)? {
        IO_REPARSE_TAG_MOUNT_POINT => (16, false),
        IO_REPARSE_TAG_SYMLINK => (20, le_u32(data, 16)? & SYMLINK_FLAG_RELATIVE != 0),
        _ => return None,
    };
    let start = names + usize::from(le_u16(data, 8)?);
    let bytes = data.get(start..start + usize::from(le_u16(data, 10)?))?;
    Some((bytes, relative))
}

/// The substitute name in `REPARSE_DATA_BUFFER` bytes: the tag (`u32`) at 0, the substitute
/// name's offset and length in bytes (`u16` each) at 8 and 10, then the path buffer, which holds
/// the names and starts at 16 for a junction or at 20 for a symbolic link (after its `u32` flags
/// at 16). Each field is read with `get`, so a short or malformed buffer gives `None`.
fn parse_reparse(data: &[u8]) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt as _;

    let (bytes, relative) = reparse_substitute_span(data)?;
    // A name of odd length is not UTF-16.
    let (units, []) = bytes.as_chunks::<2>() else {
        return None;
    };
    let wide: Vec<u16> = units.iter().map(|&unit| u16::from_le_bytes(unit)).collect();
    let drive = drive_path(&wide).filter(|_| !relative);
    Some(PathBuf::from(std::ffi::OsString::from_wide(
        drive.unwrap_or(&wide),
    )))
}

/// The drive path an absolute NT name `\??\X:\...` gives, when Win32 reads it as the same file:
/// no `/` and no `.` or `..` component. Any other NT name keeps its `\??\` prefix, which
/// [`check_safe_path`] refuses (`\??\UNC\...`, `\??\Volume{...}`). It works on UTF-16 units, so
/// a name Windows allows that is not valid Unicode (an unpaired surrogate) is kept as it is.
fn drive_path(name: &[u16]) -> Option<&[u16]> {
    let [backslash, colon, dot, question, slash] = (*b"\\:.?/").map(u16::from);
    let path = name.strip_prefix(&[backslash, question, question, backslash])?;
    let drive = |unit: &u16| u8::try_from(*unit).is_ok_and(|byte| byte.is_ascii_alphabetic());
    let plain = matches!(path, [letter, c, b, ..] if drive(letter) && *c == colon && *b == backslash)
        && !path.contains(&slash)
        && path
            .split(|unit| *unit == backslash)
            .all(|part| part != [dot] && part != [dot, dot]);
    plain.then_some(path)
}

fn long_path_name(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt as _;
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;

    const CAP: u32 = 32_768;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut buf = vec![0u16; CAP as usize];
    // SAFETY: `wide` is NUL-terminated and `buf` is valid for `CAP` UTF-16 writes.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let n = unsafe { GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), CAP) } as usize;
    (n > 0 && n < buf.len()).then(|| PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])))
}

fn fold_disk_path(path: &Path) -> Option<PathBuf> {
    use std::path::Prefix;

    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return None;
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
        return None;
    }
    let mut folded = PathBuf::from(prefix.as_os_str());
    let mut depth = 0usize;
    for part in parts {
        match part {
            Component::RootDir => folded.push(part.as_os_str()),
            Component::ParentDir if depth > 0 => {
                folded.pop();
                depth -= 1;
            }
            Component::Normal(name) => {
                folded.push(name);
                depth += 1;
            }
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {}
        }
    }
    Some(folded)
}

/// Expands Windows 8.3 short component names along a local drive path without following symlinks
/// or junctions, resolving the deepest existing ancestor when the leaf does not yet exist.
pub(in super::super) fn expand_short_names(path: &Path) -> Option<PathBuf> {
    let folded = fold_disk_path(path)?;
    let mut probe = folded.as_path();
    let mut tail = Vec::new();
    loop {
        if let Some(mut expanded) = long_path_name(probe) {
            for part in tail.into_iter().rev() {
                expanded.push(part);
            }
            return Some(expanded);
        }
        tail.push(probe.file_name()?.to_os_string());
        probe = probe.parent()?;
    }
}

/// Verifies the normalized final path of an already-opened handle (expanding 8.3 short names
/// and `subst` drive mappings without re-opening by path), failing closed if unavailable.
fn check_handle_path(handle: &std::fs::File, policy: &SensitivePolicy) -> Result<(), Refused> {
    use std::os::windows::{ffi::OsStringExt as _, io::AsRawHandle as _};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED,
    };

    const CAP: u32 = 32_768;
    let mut buf = vec![0u16; CAP as usize];
    // SAFETY: `buf` is valid for `CAP` UTF-16 writes and `handle` stays open for the call.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let n = unsafe {
        GetFinalPathNameByHandleW(
            handle.as_raw_handle(),
            buf.as_mut_ptr(),
            CAP,
            FILE_NAME_NORMALIZED,
        )
    } as usize;
    if n == 0 || n >= buf.len() {
        return Err(Refused::UnknownHome);
    }
    policy.check_path(&PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])))
}

fn expand_windows_link(
    link: &std::fs::File,
    cur: &mut PathBuf,
    raw: &str,
    remaining_hops: &mut usize,
    tail: &Path,
    policy: &SensitivePolicy,
) -> Result<Option<PathBuf>, Refused> {
    let Some(target) = reparse_target(link) else {
        return Ok(None);
    };
    if tail.as_os_str().is_empty() && has_dir_suffix(&target) {
        return Ok(None);
    }
    let Some(next_hops) = remaining_hops.checked_sub(1) else {
        return Ok(None);
    };
    *remaining_hops = next_hops;
    check_safe_path(&target, raw)?;
    cur.pop();
    let mut next = cur.join(target);
    if !tail.as_os_str().is_empty() {
        next.push(tail);
    }
    policy.check_path(&next)?;
    Ok(Some(next))
}

fn pin_root(
    cur: &Path,
    root: &mut Option<(PathBuf, std::fs::File)>,
    policy: &SensitivePolicy,
) -> Result<Option<std::fs::File>, Refused> {
    let Ok(held) = root
        .take()
        .filter(|(at, _)| at == cur)
        .map_or_else(|| open_dir_pinned(cur), |(_, dir)| Ok(dir))
    else {
        return Ok(None);
    };
    check_handle_path(&held, policy)?;
    Ok(Some(held))
}

enum StepOutcome {
    Continue,
    Redirect(PathBuf),
    Done(Option<std::fs::File>),
}

struct WalkContext<'a> {
    cur: PathBuf,
    at: PathBuf,
    pinned: Vec<std::fs::File>,
    root: &'a mut Option<(PathBuf, std::fs::File)>,
    remaining_hops: &'a mut usize,
    raw: &'a str,
    policy: &'a SensitivePolicy,
}

impl WalkContext<'_> {
    fn step_parent(&mut self) {
        self.cur.pop();
        if self.pinned.len() > 1 {
            self.pinned.pop();
        }
    }

    fn step_reparse(&mut self, handle: std::fs::File, tail: &Path) -> Result<StepOutcome, Refused> {
        let next = expand_windows_link(
            &handle,
            &mut self.cur,
            self.raw,
            self.remaining_hops,
            tail,
            self.policy,
        );
        *self.root = Some((std::mem::take(&mut self.at), self.pinned.swap_remove(0)));
        drop((handle, std::mem::take(&mut self.pinned)));
        Ok(next?.map_or(StepOutcome::Done(None), StepOutcome::Redirect))
    }

    fn ensure_root_pinned(&mut self) -> Result<bool, Refused> {
        if !self.pinned.is_empty() {
            return Ok(true);
        }
        let Some(held) = pin_root(&self.cur, self.root, self.policy)? else {
            return Ok(false);
        };
        self.pinned.push(held);
        self.at.clone_from(&self.cur);
        Ok(true)
    }

    fn step_normal(
        &mut self,
        name: &std::ffi::OsStr,
        parts: &mut std::iter::Peekable<std::path::Components<'_>>,
    ) -> Result<StepOutcome, Refused> {
        if !self.ensure_root_pinned()? {
            return Ok(StepOutcome::Done(None));
        }
        self.cur.push(name);
        let is_leaf = parts.peek().is_none();
        let parent = self.pinned.last().expect("the root is pinned");
        let Some((handle, meta)) =
            open_windows_child(parent, name).and_then(|h| h.metadata().ok().map(|m| (h, m)))
        else {
            return Ok(StepOutcome::Done(None));
        };
        if is_reparse_point(&meta) {
            let tail: PathBuf = parts.collect();
            return self.step_reparse(handle, &tail);
        }
        if is_leaf {
            let file = meta
                .is_file()
                .then(|| check_handle_path(&handle, self.policy).map(|()| handle))
                .transpose()?;
            return Ok(StepOutcome::Done(file));
        }
        if !meta.is_dir() {
            return Ok(StepOutcome::Done(None));
        }
        self.pinned.push(handle);
        Ok(StepOutcome::Continue)
    }
}

fn walk_once(
    work: &Path,
    root: &mut Option<(PathBuf, std::fs::File)>,
    remaining_hops: &mut usize,
    raw: &str,
    policy: &SensitivePolicy,
) -> Result<std::ops::ControlFlow<Option<std::fs::File>, PathBuf>, Refused> {
    use std::ops::ControlFlow;
    if has_dir_suffix(work) {
        return Ok(ControlFlow::Break(None));
    }
    let mut ctx = WalkContext {
        cur: PathBuf::new(),
        at: PathBuf::new(),
        pinned: Vec::new(),
        root,
        remaining_hops,
        raw,
        policy,
    };
    let mut parts = work.components().peekable();
    while let Some(part) = parts.next() {
        match part {
            Component::ParentDir => ctx.step_parent(),
            Component::Normal(name) => match ctx.step_normal(name, &mut parts)? {
                StepOutcome::Continue => {}
                StepOutcome::Redirect(next) => return Ok(ControlFlow::Continue(next)),
                StepOutcome::Done(file) => return Ok(ControlFlow::Break(file)),
            },
            other => ctx.cur.push(other.as_os_str()),
        }
    }
    Ok(ControlFlow::Break(None))
}

/// Walks `path` component by component on Windows. Only the volume root is opened by its path;
/// every other component is opened inside the handle of the directory before it
/// ([`open_windows_child`]), so turning a checked directory into a junction or symlink, or
/// replacing it, cannot redirect the walk: the next lookup still happens in the directory object
/// already checked (a directory must be empty to become a junction, so the lookup then finds
/// nothing). A link the walk meets is read from the handle that opened it ([`reparse_target`]),
/// not by its path, so redefining the drive letter cannot change the target read. Every target
/// is checked ([`check_safe_path`] and [`SensitivePolicy::check_path`]) and walked afresh from
/// the volume root, using the root handle already held when the target is on the same root.
///
/// The one call that takes a path is [`open_dir_pinned`] on a volume root (`X:\`): the path's own
/// and that of a target naming another root, as nothing holds a handle above a root. A drive
/// letter names whatever volume it maps to when opened (the accepted mounted-volume policy);
/// every component below is opened inside that handle, so a later redefinition reaches nothing
/// the walk has opened.
pub(super) fn open_target(
    path: &Path,
    raw: &str,
    policy: &SensitivePolicy,
) -> Result<Option<std::fs::File>, Refused> {
    use std::ops::ControlFlow;
    let (mut work, mut remaining_hops, mut root) = (path.to_path_buf(), MAX_SYMLINK_DEPTH, None);
    loop {
        match walk_once(&work, &mut root, &mut remaining_hops, raw, policy)? {
            ControlFlow::Continue(next) => work = next,
            ControlFlow::Break(file) => return Ok(file),
        }
    }
}

#[cfg(test)]
static SUBST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
#[path = "image_path_windows_tests.rs"]
mod tests;
