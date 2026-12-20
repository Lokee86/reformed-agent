use super::*;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;

#[test]
fn covers_unix_open_readdir_fstatat_and_special_file_errors() {
    let base = tempfile::tempdir().unwrap();
    let missing = base.path().join("does-not-exist");
    assert!(matches!(
        open_dir_nofollow(&missing),
        Err(AdmissionError::Io(_))
    ));

    let reg = base.path().join("file.txt");
    std::fs::write(&reg, "x").unwrap();
    assert!(matches!(
        open_dir_nofollow(&reg),
        Err(AdmissionError::UnsafeFile(_))
    ));

    let root = base.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let mut budget = WalkBudget::default();
    let mut out = BTreeMap::new();
    assert!(matches!(
        walk_root_anchored(&root, &["missing-seg"], &mut budget, &mut out),
        Err(AdmissionError::Io(_))
    ));

    assert!(matches!(
        check_readdir_errno(std::io::Error::from_raw_os_error(libc::EIO)),
        Err(AdmissionError::Io(_))
    ));

    // Non-UTF-8 filename inside skill dir rejected.
    let non_utf8_dir = base.path().join("non-utf8");
    std::fs::create_dir(&non_utf8_dir).unwrap();
    let bad_name = std::ffi::OsStr::from_bytes(b"bad\xff.txt");
    std::fs::write(non_utf8_dir.join(bad_name), "x").unwrap();
    let mut b2 = WalkBudget::default();
    let mut o2 = BTreeMap::new();
    assert!(matches!(
        walk_root_anchored(&non_utf8_dir, &[], &mut b2, &mut o2),
        Err(AdmissionError::UnsafeFile(_))
    ));

    // Symlink inside skill dir rejected as non-regular entry.
    let sym_dir = base.path().join("sym-dir");
    std::fs::create_dir(&sym_dir).unwrap();
    symlink(&reg, sym_dir.join("link.txt")).unwrap();
    let mut b3 = WalkBudget::default();
    let mut o3 = BTreeMap::new();
    assert!(matches!(
        walk_root_anchored(&sym_dir, &[], &mut b3, &mut o3),
        Err(AdmissionError::UnsafeFile(_))
    ));

    // Too many files (> MAX_SKILL_FILE_COUNT) rejected.
    let many_dir = base.path().join("many");
    std::fs::create_dir(&many_dir).unwrap();
    for i in 0..=MAX_SKILL_FILE_COUNT {
        std::fs::write(many_dir.join(format!("f{i:03}.txt")), "x").unwrap();
    }
    let mut b4 = WalkBudget::default();
    let mut o4 = BTreeMap::new();
    assert!(matches!(
        walk_root_anchored(&many_dir, &[], &mut b4, &mut o4),
        Err(AdmissionError::BudgetExceeded(_))
    ));

    // Direct defensive error paths (invalid fd / FIFO).
    let c_name = CString::new("x").unwrap();
    assert!(matches!(
        read_child_regular_file(-1, &c_name, "x"),
        Err(AdmissionError::UnsafeFile(_))
    ));
    assert!(matches!(
        fstatat_nofollow(-1, &c_name),
        Err(AdmissionError::Io(_))
    ));
    let mut b5 = WalkBudget::default();
    let mut o5 = BTreeMap::new();
    assert!(matches!(
        walk_dir_fd(-1, "", 0, &mut b5, &mut o5),
        Err(AdmissionError::Io(_))
    ));

    let fifo_dir = base.path().join("fifo");
    std::fs::create_dir(&fifo_dir).unwrap();
    let fifo_path = fifo_dir.join("pipe");
    let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid NUL-terminated path in tempdir.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    let dir_fd = open_dir_nofollow(&fifo_dir).unwrap();
    let c_pipe = CString::new("pipe").unwrap();
    let res = read_child_regular_file(dir_fd, &c_pipe, "pipe");
    // SAFETY: dir_fd is an open fd owned by this test.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe { libc::close(dir_fd) };
    assert!(matches!(res, Err(AdmissionError::UnsafeFile(_))));
}
