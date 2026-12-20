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
    let _subst_lock = SUBST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
    let root = open_dir_pinned(Path::new(&format!("{drive}\\"))).unwrap();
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
    let by_path = std::fs::read_link(format!("{drive}\\d\\link.png")).unwrap();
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
    std::os::windows::fs::symlink_file("real\\shot.png", relative).unwrap();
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
    let policy = SensitivePolicy::from_env(None).unwrap();
    for (path, want) in [
        ("relative.png", "shot"),
        ("absolute.png", "shot"),
        ("junction\\shot.png", "shot"),
        ("lone.png", "lone"),
    ] {
        let mut file = open_target(&folder.path().join(path), path, &policy)
            .unwrap()
            .expect(path);
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, want.as_bytes(), "{path}");
    }
    let dir_suffix = folder.path().join("dir_suffix.png");
    std::os::windows::fs::symlink_file("real\\", &dir_suffix).unwrap();
    assert!(open_target(&dir_suffix, "dir_suffix.png", &policy)
        .unwrap()
        .is_none());
}

/// A handle to a file that is no reparse point has no link target, and cyclic junctions stop.
#[test]
fn a_plain_file_has_no_link_target() {
    let policy = SensitivePolicy::from_env(None).unwrap();
    let folder = tempfile::tempdir().unwrap();
    let shot = folder.path().join("shot.png");
    std::fs::write(&shot, b"shot").unwrap();
    let file = std::fs::File::open(&shot).unwrap();
    assert!(reparse_target(&file).is_none());
    let mut cur = shot;
    let mut remaining_hops = MAX_SYMLINK_DEPTH;
    assert!(expand_windows_link(
        &file,
        &mut cur,
        "shot.png",
        &mut remaining_hops,
        Path::new(""),
        &policy,
    )
    .unwrap()
    .is_none());
    assert!(open_target(Path::new("shot.png"), "shot.png", &policy)
        .unwrap()
        .is_none());
    let (j1, j2) = (folder.path().join("j1"), folder.path().join("j2"));
    for (link, target) in [(&j1, &j2), (&j2, &j1)] {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
    }
    assert!(open_target(&j1.join("shot.png"), "loop", &policy)
        .unwrap()
        .is_none());
    let _ = std::fs::remove_dir(&j1);
    let _ = std::fs::remove_dir(&j2);
}

/// `expand_short_names` skips relative/UNC paths and unmapped drives, folds `..`/`.`, and
/// resolves existing ancestors when the leaf is absent.
#[test]
fn expand_short_names_handles_non_disk_and_absent_leaves() {
    assert_eq!(expand_short_names(Path::new("relative\\shot.png")), None);
    assert_eq!(
        expand_short_names(Path::new("\\\\host\\share\\shot.png")),
        None
    );
    let unmapped = ('M'..='Z')
        .rev()
        .map(|letter| PathBuf::from(format!("{letter}:\\absent\\shot.png")))
        .find(|p| !Path::new(p.components().next().unwrap().as_os_str()).exists());
    if let Some(missing_drive) = unmapped {
        assert_eq!(expand_short_names(&missing_drive), None);
    }
    let dir = tempfile::tempdir().unwrap();
    let nested = dir
        .path()
        .join("sub")
        .join("..")
        .join(".")
        .join("absent.png");
    let expanded = expand_short_names(&nested).expect("disk path expands");
    assert_eq!(
        expanded.file_name().and_then(|n| n.to_str()),
        Some("absent.png")
    );
    let clamped = dir.path().join("..\\..\\..\\..\\..\\..\\..\\absent.png");
    assert!(expand_short_names(&clamped).is_some());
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
    let target = |tag, flags, name: &str| parse_reparse(&reparse_bytes(tag, flags, &units(name)));
    let junction = |name| target(IO_REPARSE_TAG_MOUNT_POINT, None, name);
    let absolute = |name| target(IO_REPARSE_TAG_SYMLINK, Some(0), name);
    let relative = |name| target(IO_REPARSE_TAG_SYMLINK, Some(1), name);
    let some = |path: &str| Some(PathBuf::from(path));

    assert_eq!(junction("\\??\\C:\\real"), some("C:\\real"));
    assert_eq!(
        absolute("\\??\\C:\\real\\shot.png"),
        some("C:\\real\\shot.png")
    );
    assert_eq!(relative("real\\shot.png"), some("real\\shot.png"));
    assert_eq!(relative("\\??\\C:\\real"), some("\\??\\C:\\real"));
    // NT names Win32 would read otherwise keep their prefix, which the walk refuses.
    for name in [
        "\\??\\UNC\\host\\share\\a.png",
        "\\??\\Volume{0}\\a.png",
        "\\??\\C:\\a\\..\\b.png",
        "\\??\\C:\\a\\.\\b.png",
        "\\??\\C:\\a/b.png",
        "\\??\\C:",
    ] {
        assert_eq!(absolute(name), some(name));
        assert!(check_safe_path(Path::new(name), name).is_err(), "{name}");
    }
    // A name that is not valid Unicode keeps every unit, with only the prefix taken off.
    let lone = [units("\\??\\C:\\a"), vec![0xD800], units(".png")].concat();
    let want = std::ffi::OsString::from_wide(&lone[4..]);
    let read = parse_reparse(&reparse_bytes(IO_REPARSE_TAG_SYMLINK, Some(0), &lone));
    assert_eq!(read, Some(PathBuf::from(want)));
    assert_eq!(target(IO_REPARSE_TAG_APPEXECLINK, None, "C:\\real"), None);
    let whole = reparse_bytes(IO_REPARSE_TAG_SYMLINK, Some(0), &units("C:\\real"));
    for cut in [0, 3, 12, 19, whole.len() - 1] {
        assert_eq!(parse_reparse(&whole[..cut]), None, "{cut}");
    }
    let mut odd = whole;
    odd[10] = 1; // a substitute name of 1 byte is not UTF-16
    assert_eq!(parse_reparse(&odd), None);
}

/// A `subst` drive mapped onto a sensitive directory and a non-filesystem handle are refused on
/// Windows before reading any bytes.
#[test]
fn windows_subst_roots_and_non_fs_handles_are_refused() {
    use std::os::windows::io::{FromRawHandle as _, IntoRawHandle as _};
    let _subst_lock = SUBST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let policy = SensitivePolicy::new(&[cwd.to_path_buf()], None).unwrap();
    std::fs::create_dir_all(cwd.join(".ssh")).unwrap();
    std::fs::write(cwd.join(".ssh\\shot.png"), b"png").unwrap();

    let drive = ('M'..='Z')
        .rev()
        .map(|letter| format!("{letter}:"))
        .find(|d| subst(d, &cwd.join(".ssh")))
        .expect("no free drive letter");
    let _mapping = Mapping(drive.clone());
    assert_eq!(
        super::super::resolve_with(&format!("{drive}\\shot.png"), cwd, &policy).err(),
        Some(Refused::SensitivePath)
    );

    let (reader, _writer) = std::io::pipe().unwrap();
    // SAFETY: `reader` transfers unique ownership of its raw handle to `File`.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let pipe = unsafe { std::fs::File::from_raw_handle(reader.into_raw_handle()) };
    assert_eq!(check_handle_path(&pipe, &policy), Err(Refused::UnknownHome));
}
