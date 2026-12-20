//! Tests for the home a snapshot command resolves and for what a restore checks first.

use super::state_tests::state_of;
#[cfg(unix)]
use super::tests::{created_id, read_row, MARKER};
use super::tests::{fake_snapshot, sqlite_with_row, write};
use super::*;
use tempfile::tempdir;

#[cfg(unix)]
#[test]
fn a_home_reached_through_a_link_is_restored_whole() {
    let tmp = tempdir().unwrap();
    let (real, link) = (tmp.path().join("real"), tmp.path().join("link"));
    write(&real.join("config.yaml"), "model: before\n");
    drop(sqlite_with_row(&real.join("sessions.db"), "before"));
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let id = created_id(&snapshot(&link, &["create"]));
    write(&real.join("config.yaml"), "model: after\n");
    fs::remove_file(real.join("sessions.db")).unwrap();

    assert_eq!(
        snapshot(&link, &["restore", &id]),
        format!("Restored 2 files from snapshot {id}.\n{RESTART}")
    );
    assert_eq!(
        fs::read_to_string(real.join("config.yaml")).unwrap(),
        "model: before\n"
    );
    assert_eq!(read_row(&real.join("sessions.db")), "before");
    // A database the restore had to create is owner-only.
    let mode = fs::metadata(real.join("sessions.db"))
        .unwrap()
        .permissions();
    assert_eq!(mode.mode() & 0o777, 0o600);
}

#[test]
fn a_missing_home_is_not_called_a_link() {
    let tmp = tempdir().unwrap();
    let missing = tmp.path().join("absent");
    for args in [&["list"][..], &["create"], &["prune"], &["restore", "1"]] {
        assert_eq!(
            snapshot(&missing, args),
            format!(
                "No state snapshots: the home folder {} does not exist.",
                missing.display()
            ),
            "{args:?}"
        );
    }
    assert!(!missing.exists());
}

#[cfg(unix)]
#[test]
fn a_home_that_cannot_be_resolved_says_so() {
    if unsafe { libc::geteuid() } == 0 {
        return; // root passes any folder
    }
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("shut/home");
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(tmp.path().join("shut"), fs::Permissions::from_mode(0o000)).unwrap();
    let out = snapshot(&home, &["list"]);
    fs::set_permissions(tmp.path().join("shut"), fs::Permissions::from_mode(0o700)).unwrap();
    let start = format!(
        "Refused: the home folder {} cannot be resolved (",
        home.display()
    );
    assert!(out.starts_with(&start), "{out}");
}

#[test]
fn a_file_where_a_folder_should_be_is_refused_before_writing() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    write(&home.join("config.yaml"), "live");
    write(&home.join("alpha"), "a file");
    for (id, rel) in [("s", "alpha/kanban/boards.json"), ("t", "auth.json/x")] {
        write(&home.join("auth.json"), "live");
        fake_snapshot(home, id, &["config.yaml", rel], "restored");
        assert_eq!(
            restore(home, id).unwrap_err(),
            format!("'{rel}' needs a folder where the home has a file")
        );
    }
    for (live, text) in [
        ("config.yaml", "live"),
        ("alpha", "a file"),
        ("auth.json", "live"),
    ] {
        assert_eq!(fs::read_to_string(home.join(live)).unwrap(), text);
    }
}

#[cfg(unix)]
#[test]
fn state_that_cannot_be_listed_is_named_and_keeps_older_snapshots() {
    if unsafe { libc::geteuid() } == 0 {
        return; // root reads any folder
    }
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    for n in 0..DEFAULT_KEEP {
        let id = format!("20000101-0000{n:02}");
        fake_snapshot(home, &id, &["config.yaml"], "old");
    }
    write(&home.join("config.yaml"), "model: x\n");
    write(&home.join("cron/j1.json"), MARKER);
    write(&home.join("alpha/kanban/boards.json"), MARKER);
    let shut = |rel: &str, mode| {
        fs::set_permissions(home.join(rel), fs::Permissions::from_mode(mode)).unwrap()
    };
    shut("cron", 0o000);
    shut("alpha", 0o000);
    let out = snapshot(home, &["create"]);
    shut("cron", 0o700);
    shut("alpha", 0o700);
    assert!(
        out.contains("Could not copy these files: cron, alpha/kanban/boards.json."),
        "{out}"
    );
    assert!(!out.contains(MARKER));
    assert_eq!(snapshot_ids(&home.join(SNAPSHOTS)).len(), DEFAULT_KEEP + 1);
}

#[test]
fn manifest_text_is_printed_without_control_characters() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let escape = "\u{1b}]0;x\u{7}";
    let dir = fake_snapshot(home, "s", &[], "");
    let mut edited = Manifest {
        label: Some(format!("{escape}red")),
        ..Manifest::default()
    };
    edited.files.insert(format!("{escape}.json"), 1);
    fs::write(dir.join(MANIFEST), serde_json::to_vec(&edited).unwrap()).unwrap();

    let listed = snapshot(home, &["list"]);
    assert!(listed.ends_with("  ?]0;x?red"), "{listed:?}");
    let refused = restore(home, "s").unwrap_err();
    // Windows rejects control characters in the path before checking membership.
    if cfg!(windows) {
        assert_eq!(refused, "refused unsafe path '?]0;x?.json'");
    } else {
        assert_eq!(
            refused,
            "'?]0;x?.json' is not a state file a snapshot holds"
        );
    }

    // Snapshot folder names too, where the system allows such a name.
    #[cfg(unix)]
    {
        let (empty, full) = (format!("z{escape}"), format!("y{escape}"));
        fake_snapshot(home, &empty, &[], "");
        fake_snapshot(home, &full, &["config.yaml"], "restored");
        let usage = snapshot(home, &["restore"]);
        assert!(usage.ends_with("\nMost recent: z?]0;x?"), "{usage:?}");
        assert_eq!(
            restore(home, &empty).unwrap_err(),
            "snapshot z?]0;x? lists no files"
        );
        assert_eq!(
            restore(home, &full).unwrap(),
            format!("Restored 1 files from snapshot y?]0;x?.\n{RESTART}")
        );
    }
}

#[test]
fn a_second_restore_of_one_home_is_refused_whilst_one_runs() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    write(&home.join("config.yaml"), "live");
    fake_snapshot(home, "s", &["config.yaml"], "restored");
    // Another process's restore, as the lock sees it: a second open file holding the lock.
    let running = fs::File::create(home.join(SNAPSHOTS).join(".restore.lock")).unwrap();
    running.lock().unwrap();
    assert_eq!(
        restore(home, "s").unwrap_err(),
        "another restore of this home is running; nothing was changed"
    );
    assert_eq!(
        fs::read_to_string(home.join("config.yaml")).unwrap(),
        "live"
    );
    // Unlocked explicitly: closing alone may not release it whilst another test forks a child.
    running.unlock().unwrap();
    drop(running);
    assert!(restore(home, "s").is_ok());
    assert_eq!(
        fs::read_to_string(home.join("config.yaml")).unwrap(),
        "restored"
    );
}

#[test]
fn two_manifest_keys_for_one_file_are_refused_before_writing() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    write(&home.join("config.yaml"), "live");
    write(&home.join("cron/j.json"), "live");
    drop(sqlite_with_row(&home.join("sessions.db"), "live"));
    let before = state_of(home, false);
    for (id, first, second) in [
        ("s", "cron//j.json", "cron/j.json"),
        ("t", "cron/./j.json", "cron/j.json"),
        ("u", "sessions.db", "sessions.db/"),
    ] {
        let dir = fake_snapshot(home, id, &["config.yaml"], "restored");
        match first.ends_with(".db") {
            true => drop(sqlite_with_row(&dir.join(first), "restored")),
            false => write(&dir.join(second), "restored"),
        }
        let mut manifest = read_manifest(&dir).unwrap();
        manifest
            .files
            .extend([(first.to_string(), 1), (second.to_string(), 1)]);
        fs::write(dir.join(MANIFEST), serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert_eq!(
            restore(home, id).unwrap_err(),
            format!("'{first}' and '{second}' name the same file")
        );
        assert_eq!(state_of(home, false), before, "{id}");
        assert!(!home.join(SNAPSHOTS).join(RESTORE_STAGING).exists());
    }
}
