use super::*;

fn temp_replay_store(name: &str) -> (tempfile::TempDir, PathBuf, WebhookReplayStore) {
    let dir = replay_tempdir();
    let db = dir.path().join(name);
    let store = WebhookReplayStore::open(db.clone()).expect("open replay store");
    (dir, db, store)
}

#[test]
fn replay_open_flags_include_nofollow_and_rw_create() {
    let flags = replay_open_flags();
    assert!(flags.contains(OpenFlags::SQLITE_OPEN_NOFOLLOW));
    assert!(flags.contains(OpenFlags::SQLITE_OPEN_READ_WRITE));
    assert!(flags.contains(OpenFlags::SQLITE_OPEN_CREATE));
    assert!(flags.contains(OpenFlags::SQLITE_OPEN_NO_MUTEX));
    assert!(ensure_not_symlink(false, Path::new("replay.db")).is_ok());
    let Err(sym_err) = ensure_not_symlink(true, Path::new("replay.db-wal")) else {
        panic!("symlink path must fail closed");
    };
    assert!(sym_err.contains("refuses symlink path"), "{sym_err}");
}

#[test]
fn open_enforces_trusted_schema_off_and_secure_delete_on() {
    let (_dir, _db, store) = temp_replay_store("hardened.db");
    assert!(store
        .check_and_record("default", "hook", "digest-1", 1000)
        .expect("record digest"));

    let conn = store.conn.lock().expect("lock replay connection");
    let trusted_schema = query_pragma_i64(&conn, "PRAGMA trusted_schema;", "trusted_schema")
        .expect("trusted_schema");
    let secure_delete =
        query_pragma_i64(&conn, "PRAGMA secure_delete;", "secure_delete").expect("secure_delete");
    assert_eq!(trusted_schema, 0, "PRAGMA trusted_schema must be OFF (0)");
    assert_eq!(secure_delete, 1, "PRAGMA secure_delete must be ON (1)");
}

#[test]
fn verify_connection_hardening_rejects_relaxed_pragmas() {
    assert!(verify_connection_hardening(0, 1).is_ok());

    let Err(trusted_err) = verify_connection_hardening(1, 1) else {
        panic!("trusted_schema=1 must fail closed");
    };
    assert!(trusted_err.contains("trusted_schema=OFF"), "{trusted_err}");

    let Err(delete_off) = verify_connection_hardening(0, 0) else {
        panic!("secure_delete=0 must fail closed");
    };
    assert!(delete_off.contains("secure_delete=ON"), "{delete_off}");

    let Err(delete_fast) = verify_connection_hardening(0, 2) else {
        panic!("secure_delete=2 (FAST) must fail closed");
    };
    assert!(delete_fast.contains("secure_delete=ON"), "{delete_fast}");
}

#[test]
fn open_configured_and_schema_reject_invalid_targets() {
    let (dir, _db, store) = temp_replay_store("seed.db");
    drop(store);

    let Err(dir_err) = open_configured(dir.path()) else {
        panic!("opening directory as database must fail");
    };
    assert!(
        dir_err.contains("failed to open replay store database"),
        "{dir_err}"
    );

    let empty = dir.path().join("empty.db");
    drop(Connection::open(&empty).expect("create empty db"));
    let ro_conn =
        Connection::open_with_flags(&empty, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("open ro");
    let Err(schema_err) = initialise_replay_schema(&ro_conn) else {
        panic!("initialising schema on read-only connection must fail");
    };
    assert!(
        schema_err.contains("failed to initialise replay store schema"),
        "{schema_err}"
    );
}

#[test]
fn verify_replay_connection_rejects_readonly_query_only_and_bad_pragmas() {
    let (_dir, db, store) = temp_replay_store("verify.db");
    drop(store);

    let ro_conn =
        Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("open ro");
    ro_conn
        .execute_batch(
            "PRAGMA trusted_schema = OFF; PRAGMA secure_delete = ON; PRAGMA synchronous = FULL;",
        )
        .expect("configure ro pragmas");
    let Err(ro_err) = verify_replay_connection(&ro_conn) else {
        panic!("read-only database must fail verification");
    };
    assert!(ro_err.contains("opened read-only"), "{ro_err}");

    let Err(i64_err) = query_pragma_i64(&ro_conn, "SELECT 'bad'", "test_i64") else {
        panic!("non-integer row must fail query_pragma_i64");
    };
    assert!(i64_err.contains("test_i64"), "{i64_err}");

    let Err(str_err) = query_pragma_string(&ro_conn, "SELECT NULL", "test_str") else {
        panic!("NULL row must fail query_pragma_string");
    };
    assert!(str_err.contains("test_str"), "{str_err}");

    let rw_conn = open_configured(&db).expect("reopen rw");
    rw_conn
        .execute_batch("PRAGMA query_only = ON;")
        .expect("enable query_only");
    let Err(writable_err) = verify_replay_connection(&rw_conn) else {
        panic!("query_only connection must fail write check");
    };
    assert!(writable_err.contains("not writable"), "{writable_err}");
}

#[test]
fn verify_replay_pragmas_fails_closed_when_backing_file_query_errors() {
    let conn = Connection::open_in_memory().expect("open in-memory db");
    conn.execute_batch("CREATE TEMP TABLE pragma_database_list (name TEXT, file TEXT);")
        .expect("shadow pragma_database_list");
    let Err(err) = verify_replay_pragmas(&conn) else {
        panic!("backing file query error must fail closed");
    };
    assert!(
        err.contains("failed to verify replay store backing file"),
        "{err}"
    );

    let (_dir, db, store) = temp_replay_store("rollback-journal.db");
    drop(store);
    let relaxed = Connection::open(&db).expect("open replay db");
    relaxed
        .execute_batch("PRAGMA journal_mode = DELETE;")
        .expect("leave WAL");
    let Err(journal_err) = verify_replay_pragmas(&relaxed) else {
        panic!("non-WAL journal_mode must fail closed");
    };
    assert!(journal_err.contains("durable WAL"), "{journal_err}");
}

fn sqlite_failure(code: std::ffi::c_int) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None)
}

#[test]
fn is_sqlite_busy_or_locked_classifies_only_busy_and_locked_codes() {
    assert!(is_sqlite_busy_or_locked(&sqlite_failure(
        rusqlite::ffi::SQLITE_BUSY
    )));
    assert!(is_sqlite_busy_or_locked(&sqlite_failure(
        rusqlite::ffi::SQLITE_BUSY_RECOVERY
    )));
    assert!(is_sqlite_busy_or_locked(&sqlite_failure(
        rusqlite::ffi::SQLITE_LOCKED
    )));
    assert!(!is_sqlite_busy_or_locked(&sqlite_failure(
        rusqlite::ffi::SQLITE_READONLY
    )));
    assert!(!is_sqlite_busy_or_locked(
        &rusqlite::Error::QueryReturnedNoRows
    ));
}

#[test]
fn retry_sqlite_busy_retries_transient_busy_and_locked_until_ok() {
    let mut calls = 0u32;
    let value = retry_sqlite_busy(5, Duration::ZERO, || {
        calls += 1;
        match calls {
            1 => Err(sqlite_failure(rusqlite::ffi::SQLITE_BUSY)),
            2 => Err(sqlite_failure(rusqlite::ffi::SQLITE_LOCKED)),
            _ => Ok("initialised"),
        }
    })
    .expect("transient busy errors should succeed on retry");
    assert_eq!(value, "initialised");
    assert_eq!(calls, 3);
}

#[test]
fn retry_sqlite_busy_stops_when_exhausted_or_non_busy() {
    let mut exhausted_calls = 0u32;
    let Err(exhausted_err) = retry_sqlite_busy(3, Duration::ZERO, || {
        exhausted_calls += 1;
        Err::<(), _>(sqlite_failure(rusqlite::ffi::SQLITE_BUSY))
    }) else {
        panic!("exhausted busy retries must return Err");
    };
    assert_eq!(exhausted_calls, 3);
    assert!(is_sqlite_busy_or_locked(&exhausted_err));

    let mut zero_cap_calls = 0u32;
    assert!(retry_sqlite_busy(0, Duration::ZERO, || {
        zero_cap_calls += 1;
        Err::<(), _>(sqlite_failure(rusqlite::ffi::SQLITE_LOCKED))
    })
    .is_err());
    assert_eq!(zero_cap_calls, 1);

    let mut readonly_calls = 0u32;
    let Err(readonly_err) = retry_sqlite_busy(5, Duration::ZERO, || {
        readonly_calls += 1;
        Err::<(), _>(sqlite_failure(rusqlite::ffi::SQLITE_READONLY))
    }) else {
        panic!("non-busy sqlite error must fail immediately");
    };
    assert_eq!(readonly_calls, 1);
    assert!(!is_sqlite_busy_or_locked(&readonly_err));

    let mut other_calls = 0u32;
    assert!(retry_sqlite_busy(5, Duration::ZERO, || {
        other_calls += 1;
        Err::<(), _>(rusqlite::Error::QueryReturnedNoRows)
    })
    .is_err());
    assert_eq!(other_calls, 1);
}

#[test]
fn concurrent_first_open_and_record_tolerates_wal_init_contention() {
    use std::sync::{Arc, Barrier};

    let dir = replay_tempdir();
    let db = Arc::new(dir.path().join("wal-contention.db"));
    let start = Arc::new(Barrier::new(8));
    let workers: Vec<_> = (0usize..8)
        .map(|idx| {
            let db_path = Arc::clone(&db);
            let ready = Arc::clone(&start);
            std::thread::spawn(move || {
                ready.wait();
                let store = WebhookReplayStore::open(db_path.to_path_buf())
                    .expect("concurrent WAL first open must succeed");
                let digest = format!("wal-race-{idx}");
                let first = store
                    .check_and_record("p", "r", &digest, 5000)
                    .expect("first admission");
                let second = store
                    .check_and_record("p", "r", &digest, 5000)
                    .expect("replay check");
                (first, second)
            })
        })
        .collect();
    for worker in workers {
        assert_eq!(worker.join().expect("worker join"), (true, false));
    }
}

#[cfg(unix)]
#[test]
fn unix_permission_changes_preserve_the_sqlite_writer_lock() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    const CHILD_DB: &str = "HERMES_TEST_WEBHOOK_LOCK_DATABASE";
    if let Some(path) = std::env::var_os(CHILD_DB) {
        let second = Connection::open(path).expect("open second connection");
        second.busy_timeout(Duration::ZERO).expect("no busy wait");
        let err = second
            .execute_batch("BEGIN IMMEDIATE; ROLLBACK;")
            .expect_err("another process must not acquire the active writer lock");
        assert_eq!(
            err.sqlite_error_code(),
            Some(ErrorCode::DatabaseBusy),
            "{err}"
        );
        return;
    }

    let (_dir, db, store) = temp_replay_store("writer.db");
    let conn = store.conn.lock().expect("store connection");
    conn.execute_batch("BEGIN IMMEDIATE;")
        .expect("hold writer lock");
    for path in [db.clone(), replay_sidecar_path(&db, "-shm")] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).expect("loosen mode");
    }
    restrict_replay_permissions(&db).expect("restore owner-only access");
    let name = concat!(
        module_path!(),
        "::unix_permission_changes_preserve_the_sqlite_writer_lock"
    );
    let (_, test) = name.split_once("::").expect("crate-qualified test name");
    let mut child = Command::new(std::env::current_exe().expect("test binary"));
    child
        .args(["--exact", test, "--nocapture"])
        .env(CHILD_DB, &db);
    let output = crate::test_child::run_command_bounded(&mut child, test);
    conn.execute_batch("ROLLBACK;")
        .expect("release writer lock");
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "writer lock probe failed: {output:?}"
    );
}

#[cfg(unix)]
#[test]
fn unix_open_enforces_0600_mode_and_refuses_symlinks() {
    use std::os::unix::fs::PermissionsExt;

    let (dir, db, store) = temp_replay_store("mode.db");
    assert!(store
        .check_and_record("p", "r", "d1", 1000)
        .expect("write wal"));
    let mode = fs::metadata(&db).expect("db metadata").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "new replay db should be 0600");

    fs::set_permissions(&db, fs::Permissions::from_mode(0o644)).expect("loosen mode");
    let reopened = WebhookReplayStore::open(db.clone()).expect("reopen db");
    drop(reopened);
    let tightened = fs::metadata(&db).expect("db metadata").permissions().mode() & 0o777;
    assert_eq!(tightened, 0o600, "reopened replay db should be 0600");
    assert_sidecar_modes_0600(&db);

    let link = dir.path().join("link.db");
    std::os::unix::fs::symlink(&db, &link).expect("create symlink");
    assert!(
        WebhookReplayStore::open(link.clone()).is_err(),
        "symlink replay store path must be rejected"
    );
    assert!(restrict_regular_file_0600(&link).is_err());

    for suffix in ["-wal", "-shm"] {
        let host = dir.path().join(format!("symlink{suffix}.db"));
        let link = replay_sidecar_path(&host, suffix);
        std::os::unix::fs::symlink(&db, &link).expect("create sidecar symlink");
        let Err(err) = WebhookReplayStore::open(host) else {
            panic!("pre-planted {suffix} symlink must fail closed");
        };
        assert!(err.contains("refuses symlink path"), "{err}");
    }

    let missing = dir.path().join("no-such-dir").join("replay.db");
    assert!(precreate_owner_only(&missing).is_err());
    assert!(restrict_replay_permissions(&missing).is_err());
    assert_eq!(
        set_owner_only(&missing).expect_err("missing file").kind(),
        std::io::ErrorKind::NotFound
    );
    assert!(set_owner_only(Path::new("bad\0path")).is_err());
}

#[cfg(unix)]
#[test]
fn unix_permission_change_never_follows_a_swapped_symlink() {
    use std::os::unix::fs::PermissionsExt;

    let dir = replay_tempdir();
    let target = dir.path().join("unrelated.db");
    fs::write(&target, b"unrelated").expect("create unrelated file");
    fs::set_permissions(&target, fs::Permissions::from_mode(0o400)).expect("mark read only");
    let link = dir.path().join("swapped.db");
    std::os::unix::fs::symlink(&target, &link).expect("create symlink");
    // Some systems can change the link itself. None may change its target.
    let _ = set_owner_only(&link);
    let mode = fs::metadata(target)
        .expect("target metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o400);
}

#[cfg(unix)]
#[test]
fn unix_permission_hardening_fails_closed_on_identity_and_sidecar_errors() {
    use std::os::unix::fs::PermissionsExt;

    let path = Path::new("replay.db");
    assert!(ensure_same_file((1, 2), (1, 2), path).is_ok());
    for opened in [(9, 2), (1, 9)] {
        let Err(err) = ensure_same_file((1, 2), opened, path) else {
            panic!("identity mismatch {opened:?} must fail closed");
        };
        assert!(err.contains("changed during permission hardening"), "{err}");
    }

    let dir = replay_tempdir();
    let bare = dir.path().join("no-sidecars.db");
    fs::write(&bare, b"").expect("create store");
    restrict_replay_permissions(&bare).expect("missing sidecars are tolerated");
    let mode = fs::metadata(&bare).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "store without sidecars should be 0600");

    let dir_host = dir.path().join("dir-sidecar.db");
    fs::write(&dir_host, b"").expect("create store");
    fs::create_dir(replay_sidecar_path(&dir_host, "-shm")).expect("create -shm dir");
    let Err(dir_err) = restrict_replay_permissions(&dir_host) else {
        panic!("directory sidecar must fail closed");
    };
    assert!(dir_err.contains("refuses non-regular file"), "{dir_err}");

    // NAME_MAX is 255 bytes, so the store name fits but its "-wal" sidecar does not.
    let long_host = dir.path().join(format!("{}.db", "r".repeat(249)));
    fs::write(&long_host, b"").expect("create long-named store");
    let Err(long_err) = restrict_replay_permissions(&long_host) else {
        panic!("uninspectable sidecar must fail closed");
    };
    assert!(
        long_err.contains("failed to inspect replay sidecar"),
        "{long_err}"
    );
}

#[cfg(unix)]
#[test]
fn unix_concurrent_first_open_tolerates_already_exists_race() {
    use std::sync::{Arc, Barrier};

    let dir = replay_tempdir();
    let db = Arc::new(dir.path().join("concurrent-first-open.db"));
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let path = Arc::clone(&db);
            let gate = Arc::clone(&barrier);
            std::thread::spawn(move || {
                gate.wait();
                WebhookReplayStore::open((*path).clone())
            })
        })
        .collect();
    for handle in handles {
        let store = handle
            .join()
            .expect("join thread")
            .expect("concurrent open must succeed");
        assert_eq!(store.path(), db.as_path());
    }
}

#[cfg(unix)]
fn assert_sidecar_modes_0600(db: &Path) {
    use std::os::unix::fs::PermissionsExt;

    for suffix in ["-wal", "-shm"] {
        let mut sidecar = db.as_os_str().to_os_string();
        sidecar.push(suffix);
        let sidecar_path = PathBuf::from(sidecar);
        if sidecar_path.exists() {
            let sidecar_mode = fs::metadata(&sidecar_path)
                .expect("sidecar metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(sidecar_mode, 0o600, "sidecar {suffix} should be 0600");
        }
    }
}
