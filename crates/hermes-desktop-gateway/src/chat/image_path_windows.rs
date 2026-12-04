//! The Windows walk for [`super::resolve`]: every component after the volume root is opened
//! inside the handle of the folder before it.

use std::path::{Component, Path, PathBuf};

use super::{check_safe_path, has_dir_suffix, Refused, MAX_SYMLINK_DEPTH};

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
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        NtCreateFile, FILE_OPEN, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
    };
    use windows_sys::Win32::Foundation::{OBJ_CASE_INSENSITIVE, UNICODE_STRING};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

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
    let mut handle = std::ptr::null_mut();
    let mut status = IO_STATUS_BLOCK::default();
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
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    if result < 0 {
        return None;
    }
    // SAFETY: a success status means `handle` is a new open handle that nothing else owns.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    Some(unsafe { std::fs::File::from_raw_handle(handle) })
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

/// The substitute name in `REPARSE_DATA_BUFFER` bytes: the tag (`u32`) at 0, the substitute
/// name's offset and length in bytes (`u16` each) at 8 and 10, then the path buffer, which holds
/// the names and starts at 16 for a junction or at 20 for a symbolic link (after its `u32` flags
/// at 16). Each field is read with `get`, so a short or malformed buffer gives `None`.
fn parse_reparse(data: &[u8]) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt as _;
    use windows_sys::Wdk::Storage::FileSystem::SYMLINK_FLAG_RELATIVE;
    use windows_sys::Win32::System::SystemServices::{
        IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK,
    };

    let u16_at = |at: usize| Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?));
    let (names, relative) = match u32_at(0)? {
        IO_REPARSE_TAG_MOUNT_POINT => (16, false),
        IO_REPARSE_TAG_SYMLINK => (20, u32_at(16)? & SYMLINK_FLAG_RELATIVE != 0),
        _ => return None,
    };
    let start = names + usize::from(u16_at(8)?);
    let bytes = data.get(start..start + usize::from(u16_at(10)?))?;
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

fn expand_windows_link(
    link: &std::fs::File,
    cur: &mut PathBuf,
    raw: &str,
    hops: &mut usize,
    tail: &Path,
) -> Result<Option<PathBuf>, Refused> {
    let Some(target) = reparse_target(link) else {
        return Ok(None);
    };
    if tail.as_os_str().is_empty() && has_dir_suffix(&target) {
        return Ok(None);
    }
    *hops += 1;
    if *hops > MAX_SYMLINK_DEPTH {
        return Ok(None);
    }
    check_safe_path(&target, raw)?;
    cur.pop();
    let next = cur.join(target);
    Ok(Some(if tail.as_os_str().is_empty() {
        next
    } else {
        next.join(tail)
    }))
}

/// Walks `path` component by component on Windows. Only the volume root is opened by its path;
/// every other component is opened inside the handle of the directory before it
/// ([`open_windows_child`]), so turning a checked directory into a junction or symlink, or
/// replacing it, cannot redirect the walk: the next lookup still happens in the directory object
/// already checked (a directory must be empty to become a junction, so the lookup then finds
/// nothing). A link the walk meets is read from the handle that opened it ([`reparse_target`]),
/// not by its path, so redefining the drive letter cannot change the target read. Every target
/// is checked ([`check_safe_path`]) and walked afresh from the volume root, using the root
/// handle already held when the target is on the same root.
///
/// The one call that takes a path is [`open_dir_pinned`] on a volume root (`X:\`): the path's own
/// and that of a target naming another root, as nothing holds a handle above a root. A drive
/// letter names whatever volume it maps to when opened (the accepted mounted-volume policy);
/// every component below is opened inside that handle, so a later redefinition reaches nothing
/// the walk has opened.
pub(super) fn open_target(path: &Path, raw: &str) -> Result<Option<std::fs::File>, Refused> {
    let mut work = path.to_path_buf();
    let mut hops = 0usize;
    // The root handle the last pass walked from, and the path that opened it.
    let mut root: Option<(PathBuf, std::fs::File)> = None;
    'walk: loop {
        if has_dir_suffix(&work) {
            return Ok(None);
        }
        let mut cur = PathBuf::new();
        let mut at = PathBuf::new();
        let mut pinned: Vec<std::fs::File> = Vec::new();
        let mut parts = work.components().peekable();
        while let Some(part) = parts.next() {
            match part {
                Component::ParentDir => {
                    cur.pop();
                    if pinned.len() > 1 {
                        pinned.pop();
                    }
                }
                Component::Normal(name) => {
                    if pinned.is_empty() {
                        let held = match root.take() {
                            Some((held_at, dir)) if held_at == cur => Ok(dir),
                            // The one open by path: a volume root has no handle above it.
                            _ => open_dir_pinned(&cur),
                        };
                        let Ok(held) = held else {
                            return Ok(None);
                        };
                        pinned.push(held);
                        at.clone_from(&cur);
                    }
                    cur.push(name);
                    let is_leaf = parts.peek().is_none();
                    let parent = pinned.last().expect("the root is pinned");
                    let Some(handle) = open_windows_child(parent, name) else {
                        return Ok(None);
                    };
                    let Ok(meta) = handle.metadata() else {
                        return Ok(None);
                    };
                    if is_reparse_point(&meta) {
                        let tail: PathBuf = parts.collect();
                        let next = expand_windows_link(&handle, &mut cur, raw, &mut hops, &tail);
                        root = Some((at, pinned.swap_remove(0)));
                        drop((handle, pinned));
                        let Some(next) = next? else {
                            return Ok(None);
                        };
                        work = next;
                        continue 'walk;
                    }
                    if is_leaf {
                        return Ok(meta.is_file().then_some(handle));
                    }
                    if !meta.is_dir() {
                        return Ok(None);
                    }
                    pinned.push(handle);
                }
                other => cur.push(other.as_os_str()),
            }
        }
        return Ok(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder the walk holds, then moved away with a junction to another folder put in its place,
    /// does not redirect the walk: the next component is looked up in the folder already opened,
    /// not where its path now leads. Turning a held, emptied folder into a junction in place is the
    /// same case: the lookup stays in the original folder, which is then empty.
    #[test]
    fn a_junction_swapped_in_for_a_walked_folder_does_not_redirect_the_walk() {
        use std::ffi::OsStr;
        use std::io::Read as _;
        use std::os::windows::fs::OpenOptionsExt as _;
        let folder = tempfile::tempdir().unwrap();
        let checked = folder.path().join("checked");
        let other = folder.path().join("other");
        std::fs::create_dir(&checked).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(checked.join("shot.png"), b"checked").unwrap();
        std::fs::write(other.join("shot.png"), b"other").unwrap();
        // Held as the walk holds a folder, but shared for delete so the test can move it.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS)
            .open(&checked)
            .unwrap();
        std::fs::rename(&checked, folder.path().join("moved")).unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&checked)
            .arg(&other)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        assert_eq!(std::fs::read(checked.join("shot.png")).unwrap(), b"other");

        let mut leaf = open_windows_child(&held, OsStr::new("shot.png")).unwrap();
        let mut bytes = Vec::new();
        leaf.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"checked");
        assert!(open_windows_child(&held, OsStr::new("absent.png")).is_none());
    }

    /// A held entry, file or folder, cannot be renamed away, so the folder holding it stays
    /// non-empty and cannot be turned into a junction whilst a link is read by its path.
    #[test]
    fn a_held_entry_cannot_be_renamed_away() {
        use std::ffi::OsStr;
        use std::os::windows::fs::OpenOptionsExt as _;
        let folder = tempfile::tempdir().unwrap();
        let parent = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS)
            .open(folder.path())
            .unwrap();
        std::fs::create_dir(folder.path().join("inner")).unwrap();
        std::fs::write(folder.path().join("shot.png"), b"shot").unwrap();
        let away = tempfile::tempdir().unwrap();
        for name in ["shot.png", "inner"] {
            let held = open_windows_child(&parent, OsStr::new(name)).unwrap();
            assert!(
                std::fs::rename(folder.path().join(name), away.path().join(name)).is_err(),
                "{name}"
            );
            drop(held);
            std::fs::rename(folder.path().join(name), away.path().join(name)).unwrap();
        }
    }

    fn subst(drive: &str, target: &Path) -> bool {
        std::process::Command::new("subst")
            .arg(drive)
            .arg(target)
            .status()
            .is_ok_and(|status| status.success())
    }

    /// Removes the drive letter a test defined, even when the test fails.
    struct Mapping(String);

    impl Drop for Mapping {
        fn drop(&mut self) {
            let _ = std::process::Command::new("subst")
                .args([self.0.as_str(), "/D"])
                .status();
        }
    }

    /// A link the walk holds keeps the target it had when opened after its drive letter is
    /// redefined to another local tree, whose link at the same path holds another target.
    #[test]
    fn redefining_the_drive_letter_does_not_change_a_held_link_target() {
        use std::ffi::OsStr;
        let trees = tempfile::tempdir().unwrap();
        let (a, b) = (trees.path().join("a"), trees.path().join("b"));
        for (tree, target) in [(&a, "from-a.png"), (&b, "from-b.png")] {
            std::fs::create_dir_all(tree.join("d")).unwrap();
            std::os::windows::fs::symlink_file(target, tree.join("d").join("link.png"))
                .expect("a symlink on Windows needs Developer Mode or an elevated shell");
        }
        let drive = ('M'..='Z')
            .rev()
            .map(|letter| format!("{letter}:"))
            .find(|drive| subst(drive, &a))
            .expect("no free drive letter to define");
        let _mapping = Mapping(drive.clone());
        let root = open_dir_pinned(Path::new(&format!(r"{drive}\"))).unwrap();
        let d = open_windows_child(&root, OsStr::new("d")).unwrap();
        let link = open_windows_child(&d, OsStr::new("link.png")).unwrap();

        let removed = std::process::Command::new("subst")
            .args([drive.as_str(), "/D"])
            .status()
            .unwrap();
        assert!(
            removed.success() && subst(&drive, &b),
            "cannot redefine {drive}"
        );
        let by_path = std::fs::read_link(format!(r"{drive}\d\link.png")).unwrap();
        assert_eq!(by_path, Path::new("from-b.png"));
        assert_eq!(reparse_target(&link).unwrap(), Path::new("from-a.png"));
    }

    /// A relative and an absolute symbolic link and a junction are each followed by the walk, as
    /// is a link to a name that is not valid Unicode (an unpaired surrogate).
    #[test]
    fn links_and_junctions_still_resolve() {
        use std::io::Read as _;
        use std::os::windows::ffi::OsStringExt as _;
        let folder = tempfile::tempdir().unwrap();
        let real = folder.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("shot.png"), b"shot").unwrap();
        let relative = folder.path().join("relative.png");
        std::os::windows::fs::symlink_file(r"real\shot.png", relative).unwrap();
        let absolute = folder.path().join("absolute.png");
        std::os::windows::fs::symlink_file(real.join("shot.png"), absolute).unwrap();
        let lone = real.join(std::ffi::OsString::from_wide(&[
            0x6C, 0xD800, 0x2E, 0x70, 0x6E, 0x67,
        ]));
        std::fs::write(&lone, b"lone").unwrap();
        std::os::windows::fs::symlink_file(&lone, folder.path().join("lone.png")).unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(folder.path().join("junction"))
            .arg(&real)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        for (path, want) in [
            ("relative.png", "shot"),
            ("absolute.png", "shot"),
            (r"junction\shot.png", "shot"),
            ("lone.png", "lone"),
        ] {
            let mut file = open_target(&folder.path().join(path), path)
                .unwrap()
                .expect(path);
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, want.as_bytes(), "{path}");
        }
    }

    /// A handle to a file that is no reparse point has no link target.
    #[test]
    fn a_plain_file_has_no_link_target() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("shot.png"), b"shot").unwrap();
        let file = std::fs::File::open(folder.path().join("shot.png")).unwrap();
        assert!(reparse_target(&file).is_none());
    }

    /// `REPARSE_DATA_BUFFER` bytes with `tag`, the symbolic link `flags` when given, and `name` as
    /// the substitute name.
    fn reparse_bytes(tag: u32, flags: Option<u32>, name: &[u16]) -> Vec<u8> {
        let wide: Vec<u8> = name.iter().copied().flat_map(u16::to_le_bytes).collect();
        let length = u16::try_from(wide.len()).unwrap();
        let mut data = tag.to_le_bytes().to_vec();
        data.extend([0; 4]); // data length and reserved, not read
        data.extend([0, 0]); // substitute name offset
        data.extend(length.to_le_bytes());
        data.extend(length.to_le_bytes()); // print name offset, after the substitute name
        data.extend([0, 0]); // print name length
        data.extend(flags.map(u32::to_le_bytes).into_iter().flatten());
        data.extend(wide);
        data
    }

    #[test]
    fn reparse_data_gives_only_link_and_junction_targets() {
        use std::os::windows::ffi::OsStringExt as _;
        use windows_sys::Win32::System::SystemServices::{
            IO_REPARSE_TAG_APPEXECLINK, IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK,
        };
        let units = |name: &str| name.encode_utf16().collect::<Vec<u16>>();
        let target =
            |tag, flags, name: &str| parse_reparse(&reparse_bytes(tag, flags, &units(name)));
        let junction = |name| target(IO_REPARSE_TAG_MOUNT_POINT, None, name);
        let absolute = |name| target(IO_REPARSE_TAG_SYMLINK, Some(0), name);
        let relative = |name| target(IO_REPARSE_TAG_SYMLINK, Some(1), name);
        let some = |path: &str| Some(PathBuf::from(path));

        assert_eq!(junction(r"\??\C:\real"), some(r"C:\real"));
        assert_eq!(absolute(r"\??\C:\real\shot.png"), some(r"C:\real\shot.png"));
        assert_eq!(relative(r"real\shot.png"), some(r"real\shot.png"));
        assert_eq!(relative(r"\??\C:\real"), some(r"\??\C:\real"));
        // NT names Win32 would read otherwise keep their prefix, which the walk refuses.
        for name in [
            r"\??\UNC\host\share\a.png",
            r"\??\Volume{0}\a.png",
            r"\??\C:\a\..\b.png",
            r"\??\C:\a\.\b.png",
            r"\??\C:\a/b.png",
            r"\??\C:",
        ] {
            assert_eq!(absolute(name), some(name));
            assert!(check_safe_path(Path::new(name), name).is_err(), "{name}");
        }
        // A name that is not valid Unicode keeps every unit, with only the prefix taken off.
        let lone = [units(r"\??\C:\a"), vec![0xD800], units(".png")].concat();
        let want = std::ffi::OsString::from_wide(&lone[4..]);
        let read = parse_reparse(&reparse_bytes(IO_REPARSE_TAG_SYMLINK, Some(0), &lone));
        assert_eq!(read, Some(PathBuf::from(want)));
        assert_eq!(target(IO_REPARSE_TAG_APPEXECLINK, None, r"C:\real"), None);
        let whole = reparse_bytes(IO_REPARSE_TAG_SYMLINK, Some(0), &units(r"C:\real"));
        for cut in [0, 3, 12, 19, whole.len() - 1] {
            assert_eq!(parse_reparse(&whole[..cut]), None, "{cut}");
        }
        let mut odd = whole;
        odd[10] = 1; // a substitute name of 1 byte is not UTF-16
        assert_eq!(parse_reparse(&odd), None);
    }
}
