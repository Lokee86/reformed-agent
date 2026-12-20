//! Tests for what a snapshot holds and for the failure paths of `create` and `restore`.

use super::put_back::FAULTS;
#[cfg(unix)]
use super::tests::fake_snapshot;
use super::tests::{created_id, read_row, sqlite_with_row, write, MARKER};
use super::*;
use tempfile::tempdir;

/// Every path in `home` outside `state-snapshots` with its bytes, or a database's row when `rows`.
pub(super) fn state_of(home: &Path, rows: bool) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut dirs = vec![home.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for path in fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()) {
            let rel = path.strip_prefix(home).unwrap().to_string_lossy();
            let rel = rel.replace('\\', "/");
            if rel == SNAPSHOTS {
                continue;
            }
            let value = if path.is_dir() {
                dirs.push(path.clone());
                b"folder".to_vec()
            } else if rows && rel.ends_with(".db") {
                read_row(&path).into_bytes()
            } else {
                fs::read(&path).unwrap()
            };
            out.insert(rel, value);
        }
    }
    out
}

fn set_faults(faults: &[(&'static str, &str)]) {
    let faults = faults.iter().map(|(s, r)| (*s, r.to_string())).collect();
    FAULTS.set(faults);
}

#[test]
fn a_restore_that_fails_at_any_file_changes_nothing() {
    let tmp = tempdir().unwrap();
    // Resolved as `snapshot` resolves it: on macOS a temporary folder sits behind a link.
    let home = &fs::canonicalize(tmp.path()).unwrap();
    for rel in [
        ".env",
        "config.yaml",
        "alpha/kanban/boards.json",
        "cron/j1.json",
    ] {
        write(&home.join(rel), &format!("{rel} as snapshotted"));
    }
    drop(sqlite_with_row(
        &home.join("memory_store.db"),
        "as snapshotted",
    ));
    drop(sqlite_with_row(
        &home.join("retaindb_queue.db"),
        "as snapshotted",
    ));
    let id = created_id(&snapshot(home, &["create"]));
    let snapshotted = state_of(home, true);
    // The live home: changed files, a missing folder and a missing database.
    for rel in [".env", "config.yaml", "cron/j1.json"] {
        write(&home.join(rel), "live");
    }
    fs::remove_dir_all(home.join("alpha")).unwrap();
    fs::remove_file(home.join("retaindb_queue.db")).unwrap();
    let live = Connection::open(home.join("memory_store.db")).unwrap();
    live.execute("UPDATE t SET v = 'live'", []).unwrap();
    drop(live);
    let (bytes, rows) = (state_of(home, false), state_of(home, true));
    let staging = home.join(SNAPSHOTS).join(RESTORE_STAGING);

    // Plain files move first, then databases, so a fault at each file covers every position.
    let files = read_manifest(&home.join(SNAPSHOTS).join(&id))
        .unwrap()
        .files;
    assert_eq!(files.len(), 6);
    for step in ["stage", "move"] {
        for rel in files.keys() {
            set_faults(&[(step, rel)]);
            let out = restore(home, &id).unwrap_err();
            assert!(out.ends_with("nothing in the home was changed"), "{out}");
            assert!(!staging.exists(), "{step} {rel}");
            // A database put back through SQLite has the same rows but a new schema counter.
            match step {
                "stage" => assert_eq!(state_of(home, false), bytes, "{step} {rel}"),
                _ => assert_eq!(state_of(home, true), rows, "{step} {rel}"),
            }
        }
    }

    // When a moved file cannot be put back either, the error says so and the copy is kept.
    set_faults(&[("move", "retaindb_queue.db"), ("undo", "config.yaml")]);
    let out = restore(home, &id).unwrap_err();
    assert!(
        out.contains("these restored files could not be put back: config.yaml."),
        "{out}"
    );
    assert_eq!(fs::read(staging.join("old/config.yaml")).unwrap(), b"live");

    // Until the user deletes that folder, as after a killed restore, every restore refuses and
    // leaves it and the home as they are.
    let (held, home_now) = (staging.join("old"), state_of(home, false));
    let kept = format!(
        "The home's earlier copies are kept in {}; delete {} once nothing in it is needed, as \
         restores refuse until then.",
        held.display(),
        staging.display()
    );
    set_faults(&[]);
    assert_eq!(
        restore(home, &id).unwrap_err(),
        format!(
            "an earlier restore did not finish, and {} may hold the only copies of files it \
             replaced. Put back any you need, delete {}, then restore again; nothing in the home \
             was changed",
            held.display(),
            staging.display()
        )
    );
    assert_eq!(fs::read(held.join("config.yaml")).unwrap(), b"live");
    assert_eq!(state_of(home, false), home_now);
    fs::remove_dir_all(&staging).unwrap();

    // When a move cannot undo itself either, both errors and the file's state are named and the
    // earlier copy is kept: a file moved aside, then a database created.
    set_faults(&[("move", "config.yaml"), ("undo", "config.yaml")]);
    assert_eq!(
        restore(home, &id).unwrap_err(),
        format!(
            "'config.yaml' could not be restored (injected fault) or put back (injected fault), \
             so the home has none. {kept}"
        )
    );
    assert!(!home.join("config.yaml").exists());
    assert_eq!(
        fs::read(held.join("config.yaml")).unwrap(),
        b"config.yaml as snapshotted"
    );
    fs::remove_dir_all(&staging).unwrap();
    set_faults(&[("move", "retaindb_queue.db"), ("undo", "retaindb_queue.db")]);
    assert_eq!(
        restore(home, &id).unwrap_err(),
        format!(
            "'retaindb_queue.db' could not be restored (injected fault) or removed again \
             (injected fault), so the home has one it did not have. {kept}"
        )
    );
    assert!(home.join("retaindb_queue.db").exists());
    assert!(held.join("memory_store.db").exists());
    fs::remove_dir_all(&staging).unwrap();

    // Then a restore completes.
    set_faults(&[]);
    let out = snapshot(home, &["restore", &id]);
    assert!(out.starts_with("Restored 6 files"), "{out}");
    assert!(!staging.exists());
    assert_eq!(state_of(home, true), snapshotted);
}

#[test]
fn a_restore_stopped_whilst_staging_does_not_block_the_next() {
    let tmp = tempdir().unwrap();
    let home = &fs::canonicalize(tmp.path()).unwrap();
    write(&home.join("config.yaml"), "as snapshotted");
    drop(sqlite_with_row(
        &home.join("memory_store.db"),
        "as snapshotted",
    ));
    let id = created_id(&snapshot(home, &["create"]));
    write(&home.join("config.yaml"), "live");
    // What a restore killed whilst staging leaves: staged files and a live database's copy.
    let staging = home.join(SNAPSHOTS).join(RESTORE_STAGING);
    write(&staging.join("new/config.yaml"), "as snapshotted");
    write(
        &staging.join("old/memory_store.db"),
        "copy of the live database",
    );

    let out = restore(home, &id).unwrap();
    assert!(out.starts_with("Restored 2 files"), "{out}");
    assert_eq!(
        fs::read_to_string(home.join("config.yaml")).unwrap(),
        "as snapshotted"
    );
    assert!(!staging.exists());

    // A folder with the marker but no earlier copies holds nothing to keep, so it goes too.
    write(&home.join("config.yaml"), "live");
    write(&staging.join("moving"), "");
    assert!(restore(home, &id).is_ok());
    assert!(!staging.exists());

    // Failing to write the marker is a staging failure: nothing moves and the folder goes.
    write(&home.join("config.yaml"), "live");
    let before = state_of(home, false);
    set_faults(&[("stage", "moving")]);
    assert_eq!(
        restore(home, &id).unwrap_err(),
        "the restore could not begin (injected fault); nothing in the home was changed"
    );
    set_faults(&[]);
    assert_eq!(state_of(home, false), before);
    assert!(!staging.exists());
}

#[test]
fn a_failed_publish_leaves_no_staging_folder() {
    let tmp = tempdir().unwrap();
    let (staging, taken) = (tmp.path().join(".s.partial"), tmp.path().join("s"));
    write(&staging.join(".env"), MARKER);
    write(&taken.join("other.txt"), "x");
    assert!(publish(&staging, &taken, &Manifest::default()).is_err());
    assert!(!staging.exists());
    assert_eq!(fs::read_dir(&taken).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn list_prune_and_restore_do_not_follow_a_linked_snapshot_folder() {
    let tmp = tempdir().unwrap();
    let (home, outside) = (tmp.path().join("home"), tmp.path().join("outside"));
    fake_snapshot(&outside, "20000101-000000", &["config.yaml"], "x");
    fs::create_dir_all(&home).unwrap();
    std::os::unix::fs::symlink(outside.join(SNAPSHOTS), home.join(SNAPSHOTS)).unwrap();
    for args in [&["list"][..], &["prune", "0"], &["restore", "1"]] {
        assert_eq!(snapshot(&home, args), LINKED_ROOT, "{args:?}");
    }
    assert!(outside.join(SNAPSHOTS).join("20000101-000000").is_dir());
}

#[cfg(unix)]
#[test]
fn a_state_file_that_cannot_be_read_is_named_and_keeps_older_snapshots() {
    if unsafe { libc::geteuid() } == 0 {
        return; // root reads any file
    }
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    for n in 0..DEFAULT_KEEP {
        fake_snapshot(
            home,
            &format!("20000101-0000{n:02}"),
            &["config.yaml"],
            "old",
        );
    }
    write(&home.join("config.yaml"), "model: x\n");
    write(&home.join(".env"), MARKER);
    fs::set_permissions(home.join(".env"), fs::Permissions::from_mode(0o000)).unwrap();
    let out = snapshot(home, &["create"]);
    assert!(out.contains("Could not copy these files: .env"), "{out}");
    assert!(!out.contains(MARKER));
    assert_eq!(snapshot_ids(&home.join(SNAPSHOTS)).len(), DEFAULT_KEEP + 1);
}

#[tokio::test]
async fn sessions_and_cron_jobs_round_trip_in_the_default_layout() {
    use hermes_cron::JobPersistence;
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let sessions = hermes_agent::session_persistence::SessionPersistence::new(home);
    sessions.set_meta("probe", "before").unwrap();
    let cron = hermes_cron::FileJobPersistence::with_dir(home.join("cron"));
    let job = hermes_cron::CronJob::new("0 * * * *", "probe");
    cron.save_job(&job).await.unwrap();

    let id = created_id(&snapshot(home, &["create"]));
    sessions.set_meta("probe", "after").unwrap();
    cron.delete_job(&job.id).await.unwrap();
    assert!(snapshot(home, &["restore", &id]).starts_with("Restored"));

    assert_eq!(
        sessions.get_meta("probe").unwrap().as_deref(),
        Some("before")
    );
    let jobs = cron.load_jobs().await.unwrap();
    assert_eq!(jobs.iter().map(|j| &j.id).collect::<Vec<_>>(), [&job.id]);
}

#[test]
fn the_state_list_names_this_trees_stores() {
    assert_eq!(
        state_entries(),
        [
            "config.yaml",
            ".env",
            "auth.json",
            "cron",
            "channel_directory.json",
            "pairing.json",
            "sessions.db",
            "alpha/kanban/boards.json",
            "gateway_state.json",
            "desktop_admissions.db",
            "memory_store.db",
            "retaindb_queue.db",
            "auth/tokens.json",
            "todos.json",
            "webhooks.json",
            "webhook_subscriptions.json",
        ]
    );
}
