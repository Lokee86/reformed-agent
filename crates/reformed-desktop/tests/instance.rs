//! One window per Hermes home.

use reformed_desktop::instance;

#[test]
fn a_second_lock_is_refused_until_the_first_is_released() {
    let home = tempfile::tempdir().unwrap();
    let first = instance::acquire(home.path()).expect("first lock");
    assert!(home.path().join(instance::LOCK_FILE).is_file());

    let second = instance::acquire(home.path()).expect_err("second lock refused");
    assert!(second.already_open());
    assert!(
        second.to_string().contains("already open"),
        "message: {second}"
    );

    drop(first);
    instance::acquire(home.path()).expect("lock released with the first");
}

#[test]
fn a_home_that_cannot_be_created_is_an_error_naming_it() {
    let parent = tempfile::tempdir().unwrap();
    let file = parent.path().join("not-a-folder");
    std::fs::write(&file, b"").unwrap();
    let home = file.join("home");

    let err = instance::acquire(&home).expect_err("no home");
    assert!(!err.already_open());
    let message = err.to_string();
    assert!(
        message.starts_with("Couldn't create the home "),
        "message: {message}"
    );
    assert!(message.contains("home"), "message: {message}");
}

/// The home's mode on Unix, its access list on Windows.
fn permissions(path: &std::path::Path) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        format!(
            "{:o}",
            path.metadata().unwrap().permissions().mode() & 0o7777
        )
    }
    #[cfg(windows)]
    {
        let out = std::process::Command::new("icacls")
            .arg(path)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

#[test]
fn a_missing_home_is_created_owner_only() {
    let parent = tempfile::tempdir().unwrap();
    let home = parent.path().join("home");
    instance::acquire(&home).expect("lock");
    assert!(home.is_dir());
    #[cfg(unix)]
    assert_eq!(permissions(&home), "700");
}

#[test]
fn an_existing_home_keeps_its_permissions() {
    let home = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let before = permissions(home.path());
    instance::acquire(home.path()).expect("lock");
    assert_eq!(permissions(home.path()), before);
}

#[test]
fn a_lock_file_that_cannot_be_opened_is_an_error_naming_it() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(instance::LOCK_FILE)).unwrap();

    let err = instance::acquire(home.path()).expect_err("a folder in the lock's place");
    assert!(!err.already_open());
    let message = err.to_string();
    assert!(
        message.starts_with("Couldn't take the lock "),
        "message: {message}"
    );
}
