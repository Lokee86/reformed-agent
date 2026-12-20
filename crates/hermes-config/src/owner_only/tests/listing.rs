//! How the walk lists a folder and treats what the listing shows.

use super::*;

#[test]
fn an_entry_deleted_after_the_listing_counts_as_gone_and_one_still_there_does_not() {
    use windows_sys::Win32::Storage::FileSystem::{FILE_LIST_DIRECTORY, READ_CONTROL};
    let dir = tempfile::tempdir().unwrap();
    let (gone, kept) = (dir.path().join("gone.tmp"), dir.path().join("kept.json"));
    std::fs::write(&gone, "x").unwrap();
    std::fs::write(&kept, "x").unwrap();
    let id = |path: &Path| crate::file_identity(path).unwrap().file as i64;
    let (gone_id, kept_id) = (id(&gone), id(&kept));
    let folder = windows::open(dir.path(), FILE_LIST_DIRECTORY).unwrap();
    std::fs::remove_file(&gone).unwrap();

    let err = windows::open_by_id(&folder, gone_id, READ_CONTROL).unwrap_err();

    let room = windows::WALK.entries;
    assert!(
        windows::vanished(&folder, gone_id, &err, room).unwrap(),
        "{err}"
    );
    let denied = std::io::Error::from_raw_os_error(5);
    assert!(!windows::vanished(&folder, kept_id, &denied, room).unwrap());
    let missing = std::io::Error::from_raw_os_error(2);
    assert!(!windows::vanished(&folder, kept_id, &missing, room).unwrap());
    // A listing cut short at the bound cannot show the entry has gone.
    assert!(!windows::vanished(&folder, gone_id, &err, 0).unwrap());
}

#[test]
fn a_folder_longer_than_one_listing_call_is_narrowed_throughout() {
    use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("sessions");
    std::fs::create_dir(&folder).unwrap();
    // Inherited by each file made after it.
    icacls(&folder, &["/grant", "*S-1-5-32-546:(OI)(CI)(R)"]);
    // A record for `0000.md` takes 120 bytes, so 546 fill one 64 KiB call.
    let files: Vec<_> = (0..1000)
        .map(|i| folder.join(format!("{i:04}.md")))
        .collect();
    for file in &files {
        std::fs::write(file, "x").unwrap();
    }

    create_dir_owner_only(&folder).unwrap();

    let user = windows::current_user().unwrap();
    let ours = windows::Descriptor::parse(&windows::sddl(&user, false)).unwrap();
    let left_open: Vec<_> = files
        .iter()
        .filter(|file| {
            let opened = windows::open(file, READ_CONTROL).unwrap();
            !windows::Current::read(&opened)
                .unwrap()
                .matches(&ours)
                .unwrap()
        })
        .collect();
    assert!(left_open.is_empty(), "not narrowed: {left_open:?}");
}

#[test]
fn a_listing_record_is_read_only_from_within_its_buffer() {
    use std::mem::offset_of;
    use windows_sys::Win32::Storage::FileSystem::FILE_ID_BOTH_DIR_INFO as Info;
    let set = |bytes: &mut [u8], at: usize, value: &[u8]| {
        bytes[at..at + value.len()].copy_from_slice(value);
    };
    // One record named `a` that ends where the buffer ends, 106 bytes in,
    // short of the 112 bytes the whole structure takes.
    let name_at = offset_of!(Info, FileName);
    let mut bytes = vec![0u8; name_at + 2];
    set(
        &mut bytes,
        offset_of!(Info, FileNameLength),
        &2u32.to_ne_bytes(),
    );
    set(&mut bytes, offset_of!(Info, FileId), &7i64.to_ne_bytes());
    set(&mut bytes, name_at, &u16::from(b'a').to_ne_bytes());
    let mut entries = Vec::new();

    windows::records(&bytes, &mut entries).unwrap();

    assert_eq!(entries.len(), 1);
    assert_eq!((entries[0].name.to_str(), entries[0].id), (Some("a"), 7));
    // A name said to run past the buffer, or a next record that would.
    set(
        &mut bytes,
        offset_of!(Info, FileNameLength),
        &4u32.to_ne_bytes(),
    );
    assert!(windows::records(&bytes, &mut Vec::new()).is_err());
    set(
        &mut bytes,
        offset_of!(Info, FileNameLength),
        &2u32.to_ne_bytes(),
    );
    set(
        &mut bytes,
        offset_of!(Info, NextEntryOffset),
        &8u32.to_ne_bytes(),
    );
    assert!(windows::records(&bytes, &mut Vec::new()).is_err());
}

#[test]
fn a_listing_stops_once_it_passes_the_room_left() {
    use windows_sys::Win32::Storage::FileSystem::FILE_LIST_DIRECTORY;
    let dir = tempfile::tempdir().unwrap();
    for i in 0..1000 {
        std::fs::write(dir.path().join(format!("{i:04}.md")), "x").unwrap();
    }
    let folder = windows::open(dir.path(), FILE_LIST_DIRECTORY).unwrap();

    let short = windows::list(&folder, 10).unwrap().len();
    let whole = windows::list(&folder, usize::MAX).unwrap().len();

    // One listing call returns at most 546 entries named like these.
    assert!((11..=546).contains(&short), "{short} listed");
    assert_eq!(whole, 1000);
}

#[test]
fn walk_error_and_race_paths_refuse_or_skip_cleanly() {
    use windows_sys::Win32::Storage::FileSystem::{FILE_LIST_DIRECTORY, READ_CONTROL};
    let dir = tempfile::tempdir().unwrap();
    let user = windows::current_user().unwrap();
    let file_a = dir.path().join("a.txt");
    let file_b = dir.path().join("b.txt");
    let sub = dir.path().join("sub");
    std::fs::write(&file_a, "a").unwrap();
    std::fs::write(&file_b, "b").unwrap();
    std::fs::create_dir(&sub).unwrap();

    // `list` on a regular file fails with a non-ERROR_NO_MORE_FILES error.
    let a_handle = windows::open(&file_a, READ_CONTROL).unwrap();
    assert!(windows::list(&a_handle, 10).is_err());

    // `vanished` returns false for unrelated error codes.
    let folder = windows::open(dir.path(), FILE_LIST_DIRECTORY).unwrap();
    assert!(!windows::vanished(&folder, 0, &io::Error::other("other"), 10).unwrap());

    // `Narrowing::start` rejects replaced files and handles with no file identity.
    assert!(windows::Narrowing::start(&file_a, &a_handle, &user, |_| {
        windows::open(&file_b, READ_CONTROL)
    })
    .is_err());
    assert!(windows::Narrowing::start(&file_a, &a_handle, &user, |_| {
        std::fs::File::open(r"\\.\NUL")
    })
    .is_err());

    // `Narrowing::finish` returns refusal when handle lacks WRITE_DAC.
    let ours_file = windows::Descriptor::parse(&windows::sddl(&user, false)).unwrap();
    let ours_dir = windows::Descriptor::parse(&windows::sddl(&user, true)).unwrap();
    let n = windows::Narrowing::start(&file_a, &a_handle, &user, |_| {
        windows::open(&file_a, READ_CONTROL)
    })
    .unwrap();
    assert!(n.finish(&ours_file).is_err());

    // `count_with` skips unreadable subfolders without failing.
    let mut left = 10;
    windows::count_with(
        &folder,
        dir.path(),
        1,
        windows::WALK,
        &mut left,
        &|_, _, _| Err(io::Error::from_raw_os_error(5)),
    )
    .unwrap();

    // `narrow_within_with`: non-vanished error fails.
    let mut left = 10;
    assert!(windows::narrow_within_with(
        &folder,
        dir.path(),
        1,
        &mut left,
        &windows::NarrowContext {
            user: &user,
            ours: (&ours_file, &ours_dir),
            walk: windows::WALK,
            open_entry: &|_, _, _| Err(io::Error::other("io")),
        },
    )
    .is_err());

    // `narrow_within_with`: file changed identity between list and open fails.
    let mut left = 10;
    let b_path = file_b.clone();
    assert!(windows::narrow_within_with(
        &folder,
        dir.path(),
        1,
        &mut left,
        &windows::NarrowContext {
            user: &user,
            ours: (&ours_file, &ours_dir),
            walk: windows::WALK,
            open_entry: &|_, _, access| windows::open(&b_path, access),
        },
    )
    .is_err());

    // `narrow_within_with`: vanished entry is skipped cleanly.
    let vanish_dir = tempfile::tempdir().unwrap();
    let doomed = vanish_dir.path().join("doomed.txt");
    std::fs::write(&doomed, "x").unwrap();
    let v_folder = windows::open(vanish_dir.path(), FILE_LIST_DIRECTORY).unwrap();
    let mut left = 10;
    windows::narrow_within_with(
        &v_folder,
        vanish_dir.path(),
        1,
        &mut left,
        &windows::NarrowContext {
            user: &user,
            ours: (&ours_file, &ours_dir),
            walk: windows::WALK,
            open_entry: &|d, id, access| {
                let _ = std::fs::remove_file(&doomed);
                windows::open_by_id(d, id, access)
            },
        },
    )
    .unwrap();
}
