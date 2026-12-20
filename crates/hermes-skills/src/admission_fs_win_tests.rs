//! Windows edge-case coverage tests for anchored handle helpers.

use std::path::Path;

use super::*;

#[test]
fn windows_path_prefix_dot_and_overlong_name_guards() {
    assert!(matches!(
        split_windows_root_and_segments(Path::new(r"\\server\share\dir")),
        Err(AdmissionError::UnsafeFile(_))
    ));
    assert!(matches!(
        split_windows_root_and_segments(Path::new(r"\\?\C:\foo\..\bar")),
        Err(AdmissionError::UnsafeFile(_))
    ));

    let tmp = tempfile::tempdir().unwrap();
    let dir = open_root_dir_handle(tmp.path()).unwrap();
    let overlong = "a".repeat(33_000);
    assert_eq!(open_relative_raw(&dir, &overlong, 0).unwrap_err(), -1);
}

#[test]
fn inspect_git_entry_handles_non_dir_oversized_file_and_junction() {
    let tmp = tempfile::tempdir().unwrap();
    let file_path = tmp.path().join("not_a_dir.txt");
    std::fs::write(&file_path, "x").unwrap();
    let not_dir = std::fs::File::open(&file_path).unwrap();
    assert!(matches!(
        AnchoredDirHandle(not_dir).inspect_git_entry(),
        PlatformGitEntry::Unsafe
    ));

    let big_dir = tmp.path().join("big_git_file");
    std::fs::create_dir_all(&big_dir).unwrap();
    std::fs::write(big_dir.join(".git"), vec![b'a'; 5000]).unwrap();
    let big_chain = open_verified_chain(&big_dir).unwrap();
    assert!(matches!(
        big_chain.last().unwrap().inspect_git_entry(),
        PlatformGitEntry::Unsafe
    ));

    let target = tmp.path().join("junction_target");
    let host = tmp.path().join("junction_host");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::create_dir_all(&host).unwrap();
    let link = host.join(".git");
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&target)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "mklink /J should succeed without elevation"
    );
    let host_chain = open_verified_chain(&host).unwrap();
    assert!(matches!(
        host_chain.last().unwrap().inspect_git_entry(),
        PlatformGitEntry::Unsafe
    ));
}
