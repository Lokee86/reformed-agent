use super::*;
use tempfile::tempdir;

pub(super) const MARKER: &str = "BACKUP_MARKER=never-printed-4417";

pub(super) fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

pub(super) fn sqlite_with_row(path: &Path, value: &str) -> Connection {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE t(v TEXT);",
    )
    .unwrap();
    db.execute("INSERT INTO t VALUES (?1)", [value]).unwrap();
    db
}

pub(super) fn read_row(path: &Path) -> String {
    Connection::open(path)
        .unwrap()
        .query_row("SELECT v FROM t", [], |row| row.get(0))
        .unwrap()
}

/// A published snapshot whose manifest lists `files`, each written with `text`.
pub(super) fn fake_snapshot(home: &Path, id: &str, files: &[&str], text: &str) -> PathBuf {
    let dir = home.join(SNAPSHOTS).join(id);
    let mut manifest = Manifest::default();
    for rel in files {
        if !rel.is_empty() && !rel.contains("..") && !rel.starts_with('/') {
            write(&dir.join(rel), text);
        }
        manifest.files.insert(rel.to_string(), text.len() as u64);
    }
    write(
        &dir.join(MANIFEST),
        &serde_json::to_string(&manifest).unwrap(),
    );
    dir
}

pub(super) fn created_id(out: &str) -> String {
    let line = out.lines().next().unwrap();
    let id = line.strip_prefix("State snapshot created: ").expect(out);
    id.split(' ').next().unwrap().to_string()
}

#[test]
fn snapshots_are_written_only_under_state_snapshots_and_never_print_secrets() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    write(&home.join(".env"), MARKER);
    write(
        &home.join("auth.json"),
        &format!("{{\"token\":\"{MARKER}\"}}"),
    );
    write(&home.join("config.yaml"), "model: x\n");
    write(&home.join("cron/j1.json"), "{}");
    write(&home.join("cron/runs/r1.json"), "{}");
    write(&home.join("cron/workspaces/scratch.txt"), "big");
    write(&home.join("cron/attachments/a.txt"), "big");
    write(&home.join("unlisted.txt"), "not state");
    let before: Vec<_> = fs::read_dir(home)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();

    let out = snapshot(home, &["create", "a/../b c"]);
    let id = created_id(&out);
    assert!(id.ends_with("-a-..-b-c"), "{out}");
    let listed = snapshot(home, &["list"]);
    assert!(
        listed.contains(&id) && listed.contains("a-..-b-c"),
        "{listed}"
    );
    for text in [&out, &listed] {
        assert!(!text.contains(MARKER), "{text}");
    }
    let after: Vec<_> = fs::read_dir(home)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(after.len(), before.len() + 1, "only state-snapshots is new");

    let snap = home.join(SNAPSHOTS).join(&id);
    let manifest = read_manifest(&snap).unwrap();
    let files: Vec<_> = manifest.files.keys().map(String::as_str).collect();
    assert_eq!(
        files,
        [
            ".env",
            "auth.json",
            "config.yaml",
            "cron/j1.json",
            "cron/runs/r1.json"
        ]
    );
    assert_eq!(fs::read_to_string(snap.join(".env")).unwrap(), MARKER);
    assert!(fs::read_dir(home.join(SNAPSHOTS))
        .unwrap()
        .flatten()
        .all(|e| !e.file_name().to_string_lossy().ends_with(".partial")));

    #[cfg(unix)]
    {
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&home.join(SNAPSHOTS)), 0o700);
        assert_eq!(mode(&snap), 0o700);
        assert_eq!(mode(&snap.join("cron")), 0o700);
        for rel in files.iter().copied().chain([MANIFEST]) {
            assert_eq!(mode(&snap.join(rel)), 0o600, "{rel}");
        }
    }
}

#[test]
fn nothing_to_snapshot_leaves_no_snapshot() {
    let tmp = tempdir().unwrap();
    assert_eq!(
        snapshot(tmp.path(), &["create"]),
        "No state files found to snapshot."
    );
    assert!(snapshot_ids(&tmp.path().join(SNAPSHOTS)).is_empty());
    assert!(snapshot(tmp.path(), &[]).starts_with("No state snapshots yet"));
}

#[cfg(unix)]
#[test]
fn a_linked_snapshot_folder_is_refused_not_written_through() {
    let tmp = tempdir().unwrap();
    let (home, outside) = (tmp.path().join("home"), tmp.path().join("outside"));
    fs::create_dir_all(&outside).unwrap();
    write(&home.join("config.yaml"), "model: x\n");
    std::os::unix::fs::symlink(&outside, home.join(SNAPSHOTS)).unwrap();
    let out = snapshot(&home, &["create"]);
    assert!(
        out.starts_with("Snapshot not created:") && out.contains("not a plain folder"),
        "{out}"
    );
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn databases_are_copied_through_the_sqlite_backup_api() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    // The row lives only in the open WAL, so a plain file copy would lose it.
    let _live = sqlite_with_row(&home.join("sessions.db"), "from the wal");
    let out = snapshot(home, &["create"]);
    let snap = home.join(SNAPSHOTS).join(created_id(&out));
    assert_eq!(read_row(&snap.join("sessions.db")), "from the wal");
}

#[test]
fn a_failed_database_copy_keeps_older_snapshots() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    for n in 0..DEFAULT_KEEP + 1 {
        fake_snapshot(
            home,
            &format!("20000101-0000{n:02}"),
            &["config.yaml"],
            "old",
        );
    }
    write(&home.join("sessions.db"), "not a database");
    assert!(snapshot(home, &["create"]).starts_with("Snapshot aborted"));

    write(&home.join("config.yaml"), "model: x\n");
    let out = snapshot(home, &["create"]);
    assert!(
        out.contains("Could not copy these files: sessions.db"),
        "{out}"
    );
    assert_eq!(snapshot_ids(&home.join(SNAPSHOTS)).len(), DEFAULT_KEEP + 2);
    let manifest = read_manifest(&home.join(SNAPSHOTS).join(created_id(&out))).unwrap();
    assert_eq!(manifest.failed, ["sessions.db"]);
    assert!(!manifest.files.contains_key("sessions.db"));

    fs::remove_file(home.join("sessions.db")).unwrap();
    snapshot(home, &["create", "again"]);
    let ids = snapshot_ids(&home.join(SNAPSHOTS));
    assert_eq!(ids.len(), DEFAULT_KEEP);
    assert!(ids[0].ends_with("-again") && !ids.contains(&"20000101-000001".to_string()));
}

#[test]
fn prune_takes_a_decimal_count_only() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    for n in 1..=3 {
        fake_snapshot(home, &format!("2000010{n}-000000"), &["config.yaml"], "x");
    }
    for bad in ["-1", "+1", "1.0", "x", "99999999999999999999999"] {
        assert_eq!(snapshot(home, &["prune", bad]), PRUNE_USAGE, "{bad}");
    }
    assert_eq!(
        snapshot(home, &["prune"]),
        "Pruned 0 snapshot(s); kept the newest 20."
    );
    assert_eq!(
        snapshot(home, &["prune", "1"]),
        "Pruned 2 snapshot(s); kept the newest 1."
    );
    assert_eq!(snapshot_ids(&home.join(SNAPSHOTS)), ["20000103-000000"]);
}

#[test]
fn restore_puts_back_files_and_databases() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    write(&home.join("config.yaml"), "model: before\n");
    write(&home.join("alpha/kanban/boards.json"), "{}");
    drop(sqlite_with_row(&home.join("memory_store.db"), "before"));
    let id = created_id(&snapshot(home, &["create"]));
    write(&home.join("config.yaml"), "model: after\n");
    fs::remove_dir_all(home.join("alpha")).unwrap();
    let live = Connection::open(home.join("memory_store.db")).unwrap();
    live.execute("UPDATE t SET v = 'after'", []).unwrap();

    assert!(snapshot(home, &["restore"]).ends_with(&format!("Most recent: {id}")));
    assert_eq!(
        snapshot(home, &["restore", &id]),
        format!("Restored 3 files from snapshot {id}.\n{RESTART}")
    );
    assert_eq!(
        fs::read_to_string(home.join("config.yaml")).unwrap(),
        "model: before\n"
    );
    assert_eq!(read_row(&home.join("memory_store.db")), "before");
    #[cfg(unix)]
    {
        let mode = |p: &str| fs::metadata(home.join(p)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode("config.yaml"), 0o600);
        // Folders the restore had to make are owner-only too.
        assert_eq!(mode("alpha"), 0o700);
        assert_eq!(mode("alpha/kanban"), 0o700);
    }
    assert!(snapshot(home, &["restore", "9"]).contains("there is no snapshot number 9"));
    assert!(snapshot(home, &["bogus"]).starts_with("Unknown snapshot subcommand 'bogus'."));
}

#[test]
fn restore_refuses_ids_that_leave_the_snapshot_folder() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    write(&home.join("config.yaml"), "live");
    fake_snapshot(home, "good", &["config.yaml"], "restored");
    write(
        &home.join("manifest.json"),
        &serde_json::to_string(&Manifest::default()).unwrap(),
    );
    // Only a folder `list` shows can be restored, so no id can name a path: a drive (`C:`,
    // `C:name`) would replace the whole path on Windows.
    for id in ["a/b", "..\\x", ".", "..", "C:", "C:name", "absent"] {
        let out = snapshot(home, &["restore", id]);
        assert_eq!(
            out,
            format!("Snapshot not restored: there is no snapshot '{id}'")
        );
    }
    assert_eq!(
        fs::read_to_string(home.join("config.yaml")).unwrap(),
        "live"
    );
}

#[test]
fn restore_refuses_unsafe_manifest_paths_before_writing_anything() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    write(&home.join("config.yaml"), "live");
    for bad in [
        "../outside.txt",
        "/tmp/outside.txt",
        "cron/../../outside.txt",
        "./x",
        "",
    ] {
        fake_snapshot(&home, "s", &["config.yaml", "todos.json", bad], "restored");
        let out = restore(&home, "s").unwrap_err();
        assert_eq!(out, format!("refused unsafe path '{bad}'"));
        assert_eq!(
            fs::read_to_string(home.join("config.yaml")).unwrap(),
            "live"
        );
        fs::remove_dir_all(home.join(SNAPSHOTS)).unwrap();
    }
    assert!(!tmp.path().join("outside.txt").exists());

    // A listed file the snapshot lacks, or a folder where the home has a file, is refused too.
    fake_snapshot(&home, "s", &["config.yaml"], "restored");
    fs::remove_file(home.join(SNAPSHOTS).join("s/config.yaml")).unwrap();
    assert!(restore(&home, "s")
        .unwrap_err()
        .contains("'config.yaml' is missing"));
    fs::remove_dir_all(home.join(SNAPSHOTS)).unwrap();
    fake_snapshot(&home, "s", &["config.yaml", "cron/jobs.json"], "restored");
    fs::create_dir_all(home.join("cron/jobs.json")).unwrap();
    assert!(restore(&home, "s")
        .unwrap_err()
        .contains("'cron/jobs.json' is missing"));
    assert_eq!(
        fs::read_to_string(home.join("config.yaml")).unwrap(),
        "live"
    );
    fs::remove_dir_all(home.join(SNAPSHOTS)).unwrap();

    // Only state files may be written: a snapshot from elsewhere cannot plant a hook or skill.
    fake_snapshot(&home, "s", &["config.yaml", "hooks/run.sh"], "restored");
    assert_eq!(
        restore(&home, "s").unwrap_err(),
        "'hooks/run.sh' is not a state file a snapshot holds"
    );
    // A manifest that lists nothing is refused, not reported as a restore.
    fake_snapshot(&home, "e", &[], "");
    assert_eq!(
        restore(&home, "e").unwrap_err(),
        "snapshot e lists no files"
    );
    assert_eq!(
        fs::read_to_string(home.join("config.yaml")).unwrap(),
        "live"
    );
    assert!(!home.join("hooks").exists());
}

#[cfg(unix)]
#[test]
fn restore_refuses_links_in_the_home_or_the_snapshot() {
    use std::os::unix::fs::symlink;
    let tmp = tempdir().unwrap();
    let (home, outside) = (tmp.path().join("home"), tmp.path().join("outside"));
    write(&outside.join("secret.txt"), MARKER);
    write(&home.join("config.yaml"), "live");
    fake_snapshot(&home, "s", &["config.yaml", "cron/jobs.json"], "restored");

    // A home file that is a link would send the write outside the home.
    symlink(outside.join("secret.txt"), home.join("auth.json")).unwrap();
    fake_snapshot(&home, "t", &["auth.json"], "restored");
    assert_eq!(
        restore(&home, "t").unwrap_err(),
        "refused unsafe path 'auth.json'"
    );
    // So would a linked folder on the way.
    symlink(&outside, home.join("cron")).unwrap();
    assert_eq!(
        restore(&home, "s").unwrap_err(),
        "refused unsafe path 'cron/jobs.json'"
    );
    fs::remove_file(home.join("cron")).unwrap();
    // A snapshot entry that is a link would read a file from outside the snapshot.
    let entry = home.join(SNAPSHOTS).join("s/cron/jobs.json");
    fs::remove_file(&entry).unwrap();
    symlink(outside.join("secret.txt"), &entry).unwrap();
    assert_eq!(
        restore(&home, "s").unwrap_err(),
        "refused unsafe path 'cron/jobs.json'"
    );
    // As would a linked snapshot or manifest.
    symlink(
        home.join(SNAPSHOTS).join("s"),
        home.join(SNAPSHOTS).join("u"),
    )
    .unwrap();
    assert_eq!(restore(&home, "u").unwrap_err(), "there is no snapshot 'u'");
    let manifest = home.join(SNAPSHOTS).join("t").join(MANIFEST);
    fs::remove_file(&manifest).unwrap();
    symlink(outside.join("secret.txt"), &manifest).unwrap();
    assert_eq!(
        restore(&home, "t").unwrap_err(),
        "refused unsafe path 'manifest.json'"
    );
    assert!(!snapshot(&home, &["list"]).contains(MARKER));

    assert_eq!(
        fs::read_to_string(outside.join("secret.txt")).unwrap(),
        MARKER
    );
    assert_eq!(
        fs::read_to_string(home.join("config.yaml")).unwrap(),
        "live"
    );
    assert!(!outside.join("jobs.json").exists());
}

#[test]
fn restore_refuses_whilst_a_gateway_owns_the_home() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    write(&home.join("config.yaml"), "live");
    fake_snapshot(home, "s", &["config.yaml"], "restored");
    write(&home.join("gateway.pid"), "4242\n");
    assert!(restore(home, "s")
        .unwrap_err()
        .starts_with("a gateway owns this home"));
    fs::remove_file(home.join("gateway.pid")).unwrap();

    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let lock = File::create(home.join("gateway.lock")).unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
        // The lock is tested through a second descriptor, as another process would.
        assert!(restore(home, "s")
            .unwrap_err()
            .starts_with("a gateway owns this home"));
        drop(lock);
    }
    assert_eq!(
        fs::read_to_string(home.join("config.yaml")).unwrap(),
        "live"
    );
    assert_eq!(
        restore(home, "s").unwrap(),
        format!("Restored 1 files from snapshot s.\n{RESTART}")
    );

    // Off Unix `hermes gateway stop` cannot tell a live gateway from a stale pid file and
    // deletes the file, so the user is sent to end the process instead.
    assert!(gateway_refusal(true).contains("`hermes gateway stop`"));
    let other = gateway_refusal(false);
    assert!(
        !other.contains("gateway stop") && other.contains("end the gateway process"),
        "{other}"
    );
}

#[test]
fn a_database_that_cannot_be_restored_names_itself() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    write(&home.join("config.yaml"), "live");
    fake_snapshot(home, "s", &["config.yaml", "sessions.db"], "not a database");
    let out = restore(home, "s").unwrap_err();
    assert!(
        out.starts_with("'sessions.db' in the snapshot is not a sound database ("),
        "{out}"
    );
    assert_eq!(
        fs::read_to_string(home.join("config.yaml")).unwrap(),
        "live"
    );
}

#[test]
fn export_and_import_map_to_profile_arguments() {
    assert_eq!(profile_argv("export", &[]).unwrap(), ["profile", "export"]);
    assert_eq!(
        profile_argv("export", &["work", "-o", "out.yaml"]).unwrap(),
        ["profile", "export", "work", "--output", "out.yaml"]
    );
    assert_eq!(
        profile_argv("import", &["my", "file.yaml", "--name", "work"]).unwrap(),
        ["profile", "import", "my file.yaml", "--import-name", "work"]
    );
    for (sub, args) in [
        ("export", &["a", "b"][..]),
        ("export", &["-o"][..]),
        ("import", &[][..]),
        ("import", &["--name", "x"][..]),
    ] {
        assert_eq!(profile_argv(sub, args), None, "{sub} {args:?}");
    }
}

#[cfg(unix)]
#[test]
fn export_and_import_run_the_profile_commands() {
    let _guard = crate::test_env_lock::lock();
    let previous = std::env::var_os("REFORMED_AGENT_BIN");
    std::env::set_var("REFORMED_AGENT_BIN", "echo");
    let ran = run_profile(profile_argv("export", &["work", "-o", "out.yaml"]).unwrap());
    std::env::set_var("REFORMED_AGENT_BIN", "/nonexistent/reformed");
    let failed = run_profile(profile_argv("import", &["a.yaml"]).unwrap());
    match previous {
        Some(value) => std::env::set_var("REFORMED_AGENT_BIN", value),
        None => std::env::remove_var("REFORMED_AGENT_BIN"),
    }
    assert_eq!(ran, "profile export work --output out.yaml");
    assert!(
        failed.starts_with("Could not run `profile import`: "),
        "{failed}"
    );
}

#[test]
fn a_taken_snapshot_id_gets_the_next_free_suffix() {
    let tmp = tempdir().unwrap();
    assert_eq!(free_id(tmp.path(), "20261206-010203"), "20261206-010203");
    fs::create_dir(tmp.path().join("20261206-010203")).unwrap();
    fs::write(tmp.path().join("20261206-010203-2"), "").unwrap();
    assert_eq!(free_id(tmp.path(), "20261206-010203"), "20261206-010203-3");
}
