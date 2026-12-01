//! `bash_on_path` picks the `bash.exe` that `bash()` starts on Windows. PATH
//! values are built with the host's separator, so these run on every host.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::bash_on_path;
use crate::py;

/// Git's `usr\bin` under an absolute folder.
fn git_bin() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("Git")
        .join("usr")
        .join("bin")
}

/// The `bash.exe` found when `first` precedes Git's folder on PATH and both
/// hold one.
fn found_after(first: &Path) -> String {
    let git = git_bin();
    let path: OsString = std::env::join_paths([first, git.as_path()]).unwrap();
    let in_git = git.join("bash.exe");
    let in_first = first.join("bash.exe");
    bash_on_path(Some(path.as_os_str()), |exe| {
        exe == in_git || exe == in_first
    })
}

#[test]
fn takes_the_first_absolute_entry_that_holds_bash_exe() {
    let other = Path::new(env!("CARGO_MANIFEST_DIR")).join("System");
    let git = git_bin();
    let path = std::env::join_paths([other.as_path(), git.as_path()]).unwrap();
    let in_git = git.join("bash.exe");
    let found = bash_on_path(Some(path.as_os_str()), |exe| exe == in_git);
    assert_eq!(found, py::path_str(&in_git));
    assert_eq!(found_after(&other), py::path_str(&other.join("bash.exe")));
}

#[test]
fn skips_the_current_folder() {
    let in_git = git_bin().join("bash.exe");
    assert_eq!(found_after(Path::new(".")), py::path_str(&in_git));
    assert_eq!(found_after(Path::new("tools")), py::path_str(&in_git));
}

#[test]
fn skips_an_empty_entry() {
    let in_git = git_bin().join("bash.exe");
    assert_eq!(found_after(Path::new("")), py::path_str(&in_git));
}

#[test]
fn skips_an_entry_that_is_not_unicode() {
    #[cfg(unix)]
    let name = {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(b"\xff").to_owned()
    };
    #[cfg(windows)]
    let name = {
        use std::os::windows::ffi::OsStringExt;
        OsString::from_wide(&[0xD800])
    };
    let first = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
    let in_git = git_bin().join("bash.exe");
    assert_eq!(found_after(&first), py::path_str(&in_git));
}

#[test]
fn falls_back_to_bash_without_a_match() {
    let path = std::env::join_paths([git_bin()]).unwrap();
    assert_eq!(bash_on_path(Some(path.as_os_str()), |_| false), "bash");
    assert_eq!(bash_on_path(None, |_| true), "bash");
}

fn system_folder(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("Windows")
        .join(name)
}

#[test]
fn skips_the_system_folder_in_any_case() {
    let in_git = git_bin().join("bash.exe");
    assert_eq!(
        found_after(&system_folder("System32")),
        py::path_str(&in_git)
    );
    assert_eq!(
        found_after(&system_folder("system32")),
        py::path_str(&in_git)
    );
    assert_eq!(
        found_after(&system_folder("System32").join("")),
        py::path_str(&in_git)
    );
}

#[test]
fn skips_the_store_alias_folder_in_any_case() {
    let in_git = git_bin().join("bash.exe");
    let apps = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("Microsoft")
        .join("WindowsApps");
    assert_eq!(found_after(&apps), py::path_str(&in_git));
    assert_eq!(
        found_after(&apps.with_file_name("windowsapps")),
        py::path_str(&in_git)
    );
}

#[test]
fn falls_back_to_bash_when_only_the_store_alias_folder_holds_it() {
    let apps = Path::new(env!("CARGO_MANIFEST_DIR")).join("WindowsApps");
    let path = std::env::join_paths([apps]).unwrap();
    assert_eq!(bash_on_path(Some(path.as_os_str()), |_| true), "bash");
}

#[test]
fn falls_back_to_bash_when_only_the_system_folder_holds_it() {
    let path = std::env::join_paths([system_folder("System32")]).unwrap();
    assert_eq!(bash_on_path(Some(path.as_os_str()), |_| true), "bash");
}
