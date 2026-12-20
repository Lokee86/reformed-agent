//! Security and bounds tests for SQLite pre-open hardening and `/backup` subprocess guards.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};
use tempfile::tempdir;

use super::db_guard::{
    format_profile_output, open_hardened_sqlite, read_capped_stream, run_bounded_command,
    run_profile_command, scrubbed_profile_env_from, sqlite_sidecar_path,
    untrusted_sqlite_open_flags, validate_sqlite_file_and_sidecars, verify_untrusted_sqlite_db,
    BoundedCommandOutput, CapturedStream, PROFILE_OUTPUT_CAP_BYTES, TRUNCATED_OUTPUT_NOTICE,
};
use super::put_back::restore;
use super::{profile_argv, run_profile, Manifest, MANIFEST, SNAPSHOTS};

struct EnvVarGuard {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: &Path) -> Self {
        let previous = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, previous }
    }

    fn set_str(key: &'static str, value: &str) -> Self {
        Self::set(key, Path::new(value))
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match self.previous.as_ref() {
            Some(prev) => std::env::set_var(self.key, prev),
            None => std::env::remove_var(self.key),
        }
    }
}

fn create_valid_db(path: &Path) {
    let db = Connection::open(path).expect("open valid sqlite fixture");
    db.execute_batch(
        "CREATE TABLE notes(id INTEGER PRIMARY KEY, body TEXT); \
         INSERT INTO notes(body) VALUES ('ok');",
    )
    .expect("seed sqlite fixture");
}

fn create_link_or_reparse(target_dir: &Path, link_path: &Path) {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target_dir, link_path).expect("create unix symlink");
    }
    #[cfg(windows)]
    {
        use hermes_core::subprocess::CommandNoWindowExt;
        let out = Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(link_path)
            .arg(target_dir)
            .suppress_windows_console()
            .output()
            .expect("invoke mklink /J for junction fixture");
        assert!(out.status.success(), "mklink /J failed: {out:?}");
    }
}

fn remove_link_or_reparse(link_path: &Path) {
    #[cfg(windows)]
    fs::remove_dir(link_path).expect("remove windows junction");
    #[cfg(not(windows))]
    fs::remove_file(link_path).expect("remove unix symlink");
}

#[cfg(windows)]
fn write_windows_cmd_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("write windows cmd script");
    path
}

fn write_private_file(path: &Path, contents: &[u8]) {
    fs::write(path, contents).expect("write private fixture file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .expect("set 0o600 permissions");
    }
}

fn write_snapshot_with_db(home: &Path, id: &str) -> PathBuf {
    let snap_dir = home.join(SNAPSHOTS).join(id);
    fs::create_dir_all(&snap_dir).expect("create snapshot dir");
    write_private_file(&snap_dir.join("config.yaml"), b"model: restored\n");
    create_valid_db(&snap_dir.join("sessions.db"));
    let mut manifest = Manifest::default();
    manifest.files.insert("config.yaml".to_string(), 16);
    manifest.files.insert("sessions.db".to_string(), 4096);
    let raw = serde_json::to_vec(&manifest).expect("serialize test manifest");
    write_private_file(&snap_dir.join(MANIFEST), &raw);
    snap_dir
}

#[test]
fn open_flags_enforce_readonly_non_uri_contract() {
    let flags = untrusted_sqlite_open_flags();
    assert!(flags.contains(OpenFlags::SQLITE_OPEN_READ_ONLY));
    assert!(flags.contains(OpenFlags::SQLITE_OPEN_NO_MUTEX));
    assert!(!flags.contains(OpenFlags::SQLITE_OPEN_URI));
    assert!(!flags.contains(OpenFlags::SQLITE_OPEN_CREATE));
    assert!(!flags.contains(OpenFlags::SQLITE_OPEN_READ_WRITE));
    assert_eq!(
        sqlite_sidecar_path(Path::new("snap/sessions.db"), "-wal"),
        PathBuf::from("snap/sessions.db-wal")
    );
}

#[test]
fn verify_untrusted_sqlite_accepts_valid_db_and_regular_sidecars() {
    let tmp = tempdir().expect("create tempdir");
    let db_path = tmp.path().join("valid.db");
    create_valid_db(&db_path);
    verify_untrusted_sqlite_db(&db_path).expect("valid sqlite db should pass quick_check");

    for suffix in ["-wal", "-shm", "-journal"] {
        write_private_file(&sqlite_sidecar_path(&db_path, suffix), b"");
    }
    validate_sqlite_file_and_sidecars(&db_path).expect("regular sidecars should pass pre-open");

    let wal_db = tmp.path().join("wal.db");
    let conn = Connection::open(&wal_db).expect("open wal fixture");
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; CREATE TABLE kv(k TEXT); INSERT INTO kv VALUES ('v');",
    )
    .expect("populate wal fixture");
    drop(conn);
    verify_untrusted_sqlite_db(&wal_db).expect("clean WAL db should pass quick_check");
}

#[test]
fn verify_untrusted_sqlite_accepts_read_only_regular_files() {
    let tmp = tempdir().expect("create tempdir");
    let db_path = tmp.path().join("readonly.db");
    create_valid_db(&db_path);
    let sidecar = sqlite_sidecar_path(&db_path, "-journal");
    write_private_file(&sidecar, b"");
    for path in [&db_path, &sidecar] {
        let mut perms = fs::metadata(path)
            .expect("read fixture metadata")
            .permissions();
        perms.set_readonly(true);
        fs::set_permissions(path, perms).expect("mark fixture read-only");
    }
    validate_sqlite_file_and_sidecars(&db_path).expect("read-only regular files should pass");
}

#[test]
fn open_hardened_sqlite_sets_pragmas_and_blocks_writes_and_untrusted_views() {
    let tmp = tempdir().expect("create tempdir");
    let db_path = tmp.path().join("crafted.db");
    let setup = Connection::open(&db_path).expect("create crafted fixture");
    setup
        .execute_batch(
            "CREATE TABLE items(id INTEGER PRIMARY KEY, body TEXT); \
             CREATE VIEW evil_view AS SELECT name FROM pragma_database_list;",
        )
        .expect("seed crafted schema");
    let trusted_name: String = setup
        .query_row("SELECT name FROM evil_view", [], |row| row.get(0))
        .expect("view should work while trusted_schema=ON");
    assert_eq!(trusted_name, "main");
    drop(setup);

    let hardened = open_hardened_sqlite(&db_path).expect("open hardened connection");
    let pragma = |sql: &str| -> i64 {
        hardened
            .query_row(sql, [], |row| row.get(0))
            .expect("query defensive pragma")
    };
    assert_eq!(pragma("PRAGMA trusted_schema"), 0, "trusted_schema OFF");
    assert_eq!(pragma("PRAGMA query_only"), 1, "query_only ON");
    assert_eq!(pragma("PRAGMA busy_timeout"), 5000, "busy_timeout 5000ms");

    let write_err = hardened
        .execute("CREATE TABLE mutated(x INTEGER)", [])
        .expect_err("query_only + read-only must block writes");
    assert!(!write_err.to_string().is_empty());

    let view_err = hardened
        .query_row("SELECT name FROM evil_view", [], |row| {
            row.get::<_, String>(0)
        })
        .expect_err("trusted_schema=OFF must block pragma virtual table inside views");
    assert!(view_err.to_string().contains("unsafe"), "{view_err}");
    drop(hardened);

    verify_untrusted_sqlite_db(&db_path).expect("quick_check should pass without running view");
}

#[test]
fn verify_untrusted_sqlite_rejects_missing_corrupt_and_directory_targets() {
    let tmp = tempdir().expect("create tempdir");
    let missing_err = verify_untrusted_sqlite_db(&tmp.path().join("absent.db"))
        .expect_err("missing db must fail");
    assert!(missing_err.contains("cannot inspect database file"));

    let non_sqlite = tmp.path().join("garbage.db");
    write_private_file(&non_sqlite, b"not a valid sqlite header");
    let garbage_err = verify_untrusted_sqlite_db(&non_sqlite).expect_err("non-sqlite must fail");
    assert!(!garbage_err.is_empty());

    let dir_target = tmp.path().join("dir.db");
    fs::create_dir(&dir_target).expect("create directory fixture");
    let dir_err = verify_untrusted_sqlite_db(&dir_target).expect_err("directory db must fail");
    assert!(dir_err.contains("refused link or non-regular file for database file"));

    let corrupt_page = tmp.path().join("corrupt_page.db");
    let conn = Connection::open(&corrupt_page).expect("open corrupt page db");
    conn.execute_batch(
        "PRAGMA page_size = 4096; CREATE TABLE nums(v TEXT); INSERT INTO nums VALUES ('payload');",
    )
    .expect("seed two-page sqlite db");
    drop(conn);
    let mut raw = fs::read(&corrupt_page).expect("read two-page sqlite bytes");
    assert!(raw.len() >= 8192, "expected at least two 4096-byte pages");
    raw[4096..4112].fill(0xff);
    write_private_file(&corrupt_page, &raw);
    let page_err =
        verify_untrusted_sqlite_db(&corrupt_page).expect_err("corrupt B-tree page must fail");
    assert!(page_err.contains("in database main"), "{page_err}");
}

#[test]
fn verify_untrusted_sqlite_rejects_linked_reparse_and_dir_sidecars() {
    let tmp = tempdir().expect("create tempdir");
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).expect("create outside dir");

    let linked_db = tmp.path().join("linked.db");
    create_link_or_reparse(&outside, &linked_db);
    let linked_err = verify_untrusted_sqlite_db(&linked_db).expect_err("linked DB must fail");
    assert!(linked_err.contains("refused link or non-regular file for database file"));
    remove_link_or_reparse(&linked_db);

    #[cfg(unix)]
    {
        let target = tmp.path().join("target.db");
        create_valid_db(&target);
        std::os::unix::fs::symlink(&target, &linked_db).expect("link to a valid database");
        let file_link_err =
            verify_untrusted_sqlite_db(&linked_db).expect_err("link to a valid DB must fail");
        assert!(
            file_link_err.contains("refused link or non-regular file for database file"),
            "{file_link_err}"
        );
        remove_link_or_reparse(&linked_db);
    }

    let db_path = tmp.path().join("real.db");
    create_valid_db(&db_path);
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sqlite_sidecar_path(&db_path, suffix);
        fs::create_dir(&sidecar).expect("create dir sidecar");
        let dir_err = verify_untrusted_sqlite_db(&db_path).expect_err("dir sidecar must fail");
        assert!(dir_err.contains("refused link or non-regular file for database sidecar"));
        fs::remove_dir(&sidecar).expect("remove dir sidecar");

        create_link_or_reparse(&outside, &sidecar);
        let link_err = verify_untrusted_sqlite_db(&db_path).expect_err("link sidecar must fail");
        assert!(link_err.contains("refused link or non-regular file for database sidecar"));
        remove_link_or_reparse(&sidecar);
    }
}

#[test]
fn restore_refuses_linked_wal_sidecar_without_modifying_home_or_snapshot() {
    let tmp = tempdir().expect("create tempdir");
    let outside = tmp.path().join("outside");
    let home = tmp.path().join("home");
    fs::create_dir(&outside).expect("create outside dir");
    fs::create_dir(&home).expect("create home dir");
    write_private_file(&home.join("config.yaml"), b"live");
    let live_db = home.join("sessions.db");
    Connection::open(&live_db)
        .and_then(|db| db.execute_batch("CREATE TABLE live(v TEXT);"))
        .expect("seed live database");
    let snap = write_snapshot_with_db(&home, "s1");
    let snap_db = snap.join("sessions.db");
    let read = |path: &Path| fs::read(path).expect("read database bytes");
    let (live_before, snap_before) = (read(&live_db), read(&snap_db));

    let wal_link = sqlite_sidecar_path(&snap_db, "-wal");
    create_link_or_reparse(&outside, &wal_link);
    let restore_err = restore(&home, "s1").expect_err("restore must refuse linked wal sidecar");
    assert!(
        restore_err.contains("refused link or non-regular file for database sidecar"),
        "{restore_err}"
    );
    assert_eq!(
        fs::read_to_string(home.join("config.yaml")).expect("read live config"),
        "live"
    );
    assert_eq!(read(&live_db), live_before, "live database unchanged");
    assert_eq!(read(&snap_db), snap_before, "snapshot database unchanged");
    assert!(
        fs::symlink_metadata(&wal_link).is_ok(),
        "linked sidecar left in place"
    );
    remove_link_or_reparse(&wal_link);
}

#[test]
fn scrubbed_profile_env_drops_secrets_and_keeps_profile_and_system_vars() {
    let vars = [
        ("HERMES_HOME", "/tmp/h"),
        ("REFORMED_AGENT_HOME", "/tmp/r"),
        ("HERMES_PROFILE", "work"),
        ("PATH", "/usr/bin:/bin"),
        ("HOME", "/tmp/user"),
        ("TEMP", "/tmp"),
        ("LC_ALL", "C.UTF-8"),
        ("SystemRoot", "C:\\Windows"),
        ("OPENAI_API_KEY", "scrub-openai-dummy"),
        ("ANTHROPIC_API_KEY", "scrub-anthropic-dummy"),
        ("GITHUB_TOKEN", "scrub-github-dummy"),
        ("GH_TOKEN", "scrub-gh-dummy"),
        ("HERMES_KANBAN_BOARD", "board-1"),
        ("HERMES_GATEWAY_SECRET", "scrub-gw-dummy"),
        ("OP_SESSION_PERSONAL", "scrub-op-dummy"),
        ("AWS_SECRET_ACCESS_KEY", "scrub-aws-dummy"),
        ("CUSTOM_UNRELATED_API_KEY", "scrub-custom-dummy"),
    ];
    let kept = scrubbed_profile_env_from(vars);
    for key in [
        "HERMES_HOME",
        "REFORMED_AGENT_HOME",
        "HERMES_PROFILE",
        "PATH",
        "HOME",
        "TEMP",
        "LC_ALL",
        "SystemRoot",
    ] {
        assert!(kept.contains_key(key), "must retain {key}");
    }
    for secret in [
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "HERMES_KANBAN_BOARD",
        "HERMES_GATEWAY_SECRET",
        "OP_SESSION_PERSONAL",
        "AWS_SECRET_ACCESS_KEY",
        "CUSTOM_UNRELATED_API_KEY",
    ] {
        assert!(!kept.contains_key(secret), "must scrub {secret}");
    }
}

#[test]
fn run_profile_command_scrubs_parent_env_in_child_process() {
    let _lock = crate::test_env_lock::lock();
    let _openai = EnvVarGuard::set_str("OPENAI_API_KEY", "dummy-openai-scrub-check");
    let _custom = EnvVarGuard::set_str("CUSTOM_PARENT_TOKEN", "dummy-custom-scrub-check");
    let _profile = EnvVarGuard::set_str("HERMES_PROFILE", "backup-sec-profile");

    #[cfg(unix)]
    let out = {
        let argv = vec![
            "-c".to_string(),
            "[ -n \"$OPENAI_API_KEY\" ] && echo LEAK_OPENAI || echo NO_OPENAI; \
             [ -n \"$CUSTOM_PARENT_TOKEN\" ] && echo LEAK_CUSTOM || echo NO_CUSTOM; \
             printf 'PROFILE=%s\\n' \"$HERMES_PROFILE\""
                .to_string(),
        ];
        run_profile_command(Path::new("/bin/sh"), &argv).expect("run unix env probe")
    };
    #[cfg(windows)]
    let out = {
        let tmp = tempdir().expect("create tempdir");
        let script = write_windows_cmd_script(
            tmp.path(),
            "check_env.cmd",
            "@echo off\r\n\
             if defined OPENAI_API_KEY (echo LEAK_OPENAI) else (echo NO_OPENAI)\r\n\
             if defined CUSTOM_PARENT_TOKEN (echo LEAK_CUSTOM) else (echo NO_CUSTOM)\r\n\
             echo PROFILE=%HERMES_PROFILE%\r\n",
        );
        run_profile_command(&script, &[]).expect("run windows env probe")
    };
    let rendered = format_profile_output(&out);
    assert!(rendered.contains("NO_OPENAI"), "{rendered}");
    assert!(rendered.contains("NO_CUSTOM"), "{rendered}");
    assert!(
        rendered.contains("PROFILE=backup-sec-profile"),
        "{rendered}"
    );
}

#[test]
fn run_profile_forwards_args_and_formats_spawn_errors_cross_platform() {
    let _lock = crate::test_env_lock::lock();
    let tmp = tempdir().expect("create tempdir");

    #[cfg(unix)]
    let echo_bin = PathBuf::from("echo");
    #[cfg(windows)]
    let echo_bin =
        write_windows_cmd_script(tmp.path(), "echo_args.cmd", "@echo off\r\necho %*\r\n");

    let _bin_ok = EnvVarGuard::set("REFORMED_AGENT_BIN", &echo_bin);
    let ok_args = profile_argv("export", &["work", "-o", "out.yaml"]).expect("build export argv");
    assert_eq!(
        run_profile(ok_args),
        "profile export work --output out.yaml"
    );

    let missing_bin = tmp.path().join("definitely-missing-reformed-bin");
    let _bin_err = EnvVarGuard::set("REFORMED_AGENT_BIN", &missing_bin);
    let err_args = profile_argv("import", &["a.yaml"]).expect("build import argv");
    let failed = run_profile(err_args);
    assert!(
        failed.starts_with("Could not run `profile import`: "),
        "{failed}"
    );
}

#[test]
fn read_capped_stream_and_formatter_enforce_exact_cap_and_notice() {
    let small = read_capped_stream(io::Cursor::new(b"hello"), 16);
    assert_eq!(small.bytes, b"hello");
    assert!(!small.truncated);

    assert_eq!(
        PROFILE_OUTPUT_CAP_BYTES, 262_144,
        "the notice promises 256 KiB"
    );
    let over_buf = vec![b'z'; PROFILE_OUTPUT_CAP_BYTES + 8192];
    let capped = read_capped_stream(io::Cursor::new(over_buf), PROFILE_OUTPUT_CAP_BYTES);
    assert_eq!(capped.bytes.len(), PROFILE_OUTPUT_CAP_BYTES);
    assert!(capped.truncated);

    let plain = format_profile_output(&BoundedCommandOutput {
        stdout: CapturedStream {
            bytes: b"ok\n".to_vec(),
            truncated: false,
        },
        stderr: CapturedStream::default(),
    });
    assert_eq!(plain, "ok");

    for (stdout_truncated, stderr_truncated) in [(true, false), (false, true)] {
        let one_truncated = format_profile_output(&BoundedCommandOutput {
            stdout: CapturedStream {
                bytes: b"out".to_vec(),
                truncated: stdout_truncated,
            },
            stderr: CapturedStream {
                bytes: b"err".to_vec(),
                truncated: stderr_truncated,
            },
        });
        assert_eq!(one_truncated, format!("outerr{TRUNCATED_OUTPUT_NOTICE}"));
    }
}

#[test]
fn bounded_command_caps_stdout_and_stderr_at_256_kib_per_stream() {
    let tmp = tempdir().expect("create tempdir");
    let payload_path = tmp.path().join("big.txt");
    write_private_file(
        &payload_path,
        &vec![b'a'; PROFILE_OUTPUT_CAP_BYTES + 16 * 1024],
    );

    #[cfg(unix)]
    let cmd = {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", "cat \"$1\"; cat \"$1\" >&2", "sh"])
            .arg(&payload_path);
        c
    };
    #[cfg(windows)]
    let cmd = {
        let script = write_windows_cmd_script(
            tmp.path(),
            "flood.cmd",
            "@echo off\r\ntype \"%~dp0big.txt\"\r\ntype \"%~dp0big.txt\" 1>&2\r\n",
        );
        Command::new(script)
    };

    let out = run_bounded_command(cmd, Duration::from_secs(10), PROFILE_OUTPUT_CAP_BYTES)
        .expect("bounded flood command should succeed");
    assert_eq!(out.stdout.bytes.len(), PROFILE_OUTPUT_CAP_BYTES);
    assert!(out.stdout.truncated);
    assert_eq!(out.stderr.bytes.len(), PROFILE_OUTPUT_CAP_BYTES);
    assert!(out.stderr.truncated);
    assert!(format_profile_output(&out).ends_with(TRUNCATED_OUTPUT_NOTICE));
}

#[test]
fn bounded_command_kills_subprocess_on_timeout() {
    let tmp = tempdir().expect("create tempdir");
    let marker = tmp.path().join("survived");
    // The child writes `marker` two seconds in, unless it is killed at the timeout.
    #[cfg(unix)]
    let cmd = {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", "sleep 2; echo alive > \"$1\"", "sh"])
            .arg(&marker);
        c
    };
    #[cfg(windows)]
    let cmd = Command::new(write_windows_cmd_script(
        tmp.path(),
        "late_write.cmd",
        "@echo off\r\nping -n 3 127.0.0.1 >nul\r\necho alive>\"%~dp0survived\"\r\n",
    ));

    let started = Instant::now();
    let err = run_bounded_command(cmd, Duration::from_millis(200), PROFILE_OUTPUT_CAP_BYTES)
        .expect_err("long-running subprocess must time out");
    let elapsed = started.elapsed();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert!(err.to_string().contains("timed out"), "{err}");
    assert!(
        elapsed < Duration::from_secs(10),
        "child should be killed promptly, took {elapsed:?}"
    );
    std::thread::sleep(Duration::from_secs(4));
    assert!(!marker.exists(), "the child outlived its timeout");
}
