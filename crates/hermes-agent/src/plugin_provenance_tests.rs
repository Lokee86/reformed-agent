use super::*;
use std::fs;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn plugin(root: &Path, name: &str, files: &[(&str, &[u8])]) -> PathBuf {
    let dir = root.join(name);
    for (relative, content) in files {
        let path = dir.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    dir
}

fn print(dir: &Path) -> String {
    fingerprint(dir).unwrap()
}

#[test]
fn fingerprint_matches_the_documented_algorithm() {
    // The expected value comes from a separate implementation of the
    // documented algorithm, so a platform or ordering change shows here.
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin(
        tmp.path(),
        "golden",
        &[
            ("plugin.yaml", b"name: golden\r\nversion: '1'\r\n"),
            ("src/main.py", b"print('hi')\n"),
            ("data.bin", b"\x00\r\n"),
        ],
    );
    assert_eq!(
        print(&dir),
        "ed6260360ecb6bbd38092ec378e2c32a2cff1c72b6a03d839e95e3b7f18dc362"
    );
}

#[test]
fn fingerprint_ignores_line_endings_order_git_and_the_disabled_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let unix = plugin(
        tmp.path(),
        "unix",
        &[
            ("plugin.yaml", b"name: a\nversion: '1'\n"),
            ("lib/a.py", b"x = 1\n"),
            (".git/HEAD", b"ref: refs/heads/main\n"),
        ],
    );
    // Git's objects, index and logs change on every fetch and are left out.
    let windows = plugin(
        tmp.path(),
        "windows",
        &[
            ("lib/a.py", b"x = 1\r\n"),
            ("plugin.yaml", b"name: a\r\nversion: '1'\r\n"),
            (".git/HEAD", b"ref: refs/heads/main\r\n"),
            (".git/index", b"index"),
            (".git/objects/ab/cdef", b"object"),
            (".git/logs/HEAD", b"log"),
            (".disabled", b""),
        ],
    );
    assert_eq!(print(&unix), print(&windows));

    // Binary content is hashed raw: a carriage return there is a change.
    let binary = plugin(tmp.path(), "binary", &[("blob", b"\x00\n")]);
    let binary_crlf = plugin(tmp.path(), "binary_crlf", &[("blob", b"\x00\r\n")]);
    assert_ne!(print(&binary), print(&binary_crlf));
    let latin1 = plugin(tmp.path(), "latin1", &[("blob", b"\xff\n")]);
    let latin1_crlf = plugin(tmp.path(), "latin1_crlf", &[("blob", b"\xff\r\n")]);
    assert_ne!(print(&latin1), print(&latin1_crlf));

    // A `.disabled` file below the top level is plugin content.
    let nested = plugin(tmp.path(), "nested", &[("lib/a.py", b"x = 1\n")]);
    let before = print(&nested);
    fs::write(nested.join("lib/.disabled"), "").unwrap();
    assert_ne!(print(&nested), before);
}

#[test]
fn fingerprint_detects_changed_added_and_removed_files() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin(
        tmp.path(),
        "p",
        &[("plugin.yaml", b"name: p\n"), ("tool.py", b"run()\n")],
    );
    let original = print(&dir);
    let mut seen = HashSet::from([original.clone()]);

    fs::write(dir.join("tool.py"), "run(evil)\n").unwrap();
    assert!(seen.insert(print(&dir)), "changed file");
    fs::write(dir.join("tool.py"), "run()\n").unwrap();
    assert_eq!(print(&dir), original);

    fs::write(dir.join("extra.py"), "").unwrap();
    assert!(seen.insert(print(&dir)), "added file");
    fs::remove_file(dir.join("extra.py")).unwrap();

    fs::create_dir(dir.join("empty")).unwrap();
    assert!(seen.insert(print(&dir)), "added folder");
    fs::remove_dir(dir.join("empty")).unwrap();

    fs::remove_file(dir.join("tool.py")).unwrap();
    assert!(seen.insert(print(&dir)), "removed file");

    // A file moved between names keeps its bytes but changes the print.
    fs::write(dir.join("tool2.py"), "run()\n").unwrap();
    assert!(seen.insert(print(&dir)), "renamed file");

    assert!(fingerprint(&tmp.path().join("missing")).is_err());
}

#[test]
fn states_follow_the_record_and_the_files() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let installed = plugin(tmp.path(), "installed", &[("plugin.yaml", b"name: i\n")]);
    let developed = plugin(tmp.path(), "developed", &[("plugin.yaml", b"name: d\n")]);
    let unrecorded = plugin(tmp.path(), "unrecorded", &[("plugin.yaml", b"name: u\n")]);

    let entry = record(
        &home,
        &installed,
        "i",
        Some("https://github.com/example/i.git"),
        Some(COMMIT),
        None,
        false,
    )
    .unwrap();
    assert_eq!(entry.fingerprint, print(&installed));
    assert_eq!(entry.subfolder, None);
    let local = record(&home, &developed, "d", None, None, None, true).unwrap();
    assert_eq!(
        local.source,
        std::path::absolute(&developed).unwrap().to_string_lossy()
    );

    let state = |dir: &Path| check(&load(&home), dir, "x").state;
    assert_eq!(state(&installed), PluginState::Verified);
    assert_eq!(state(&developed), PluginState::Local);
    assert_eq!(state(&unrecorded), PluginState::Unrecorded);

    fs::write(installed.join("plugin.yaml"), "name: i\nextra: 1\n").unwrap();
    fs::write(developed.join("plugin.yaml"), "name: d\nextra: 1\n").unwrap();
    assert_eq!(state(&installed), PluginState::Changed);
    assert_eq!(state(&developed), PluginState::LocalEdited);

    // Recording again re-pins the reviewed files.
    record(&home, &installed, "i", None, None, None, false).unwrap();
    assert_eq!(state(&installed), PluginState::Verified);

    // A recorded plugin whose files cannot be read is changed, not verified.
    fs::remove_dir_all(&installed).unwrap();
    assert_eq!(state(&installed), PluginState::Changed);

    // The key ignores `.` and `..` in the path it is given.
    let roundabout = tmp.path().join("x").join("..").join(".").join("developed");
    assert_eq!(state(&roundabout), PluginState::LocalEdited);
}

#[test]
fn record_file_is_valid_json_with_every_field() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin(tmp.path(), "p", &[("plugin.yaml", b"name: p\n")]);
    record(
        tmp.path(),
        &dir,
        "p",
        Some("git@github.com:example/p.git"),
        Some(COMMIT),
        None,
        false,
    )
    .unwrap();
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(record_path(tmp.path())).unwrap()).unwrap();
    let entry = &raw["plugins"][key(&dir)];
    assert_eq!(raw["version"], 1);
    assert_eq!(entry["name"], "p");
    assert_eq!(entry["source"], "git@github.com:example/p.git");
    assert_eq!(entry["commit"], COMMIT);
    assert_eq!(entry["subfolder"], serde_json::Value::Null);
    assert_eq!(entry["fingerprint"], print(&dir));
    assert_eq!(entry["local"], false);
    assert!(entry["recorded_at"]
        .as_str()
        .unwrap()
        .parse::<jiff::Timestamp>()
        .is_ok());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(record_path(tmp.path()))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn a_corrupt_record_is_unreadable_never_verified_and_never_overwritten() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin(tmp.path(), "p", &[("plugin.yaml", b"name: p\n")]);
    record(tmp.path(), &dir, "p", None, None, None, false).unwrap();
    assert_eq!(
        check(&load(tmp.path()), &dir, "p").state,
        PluginState::Verified
    );

    let path = record_path(tmp.path());
    fs::write(&path, "{\"version\": 1, \"plugins\": {").unwrap();
    let loaded = load(tmp.path());
    let found = check(&loaded, &dir, "p");
    assert!(
        matches!(&found.state, PluginState::RecordUnreadable(reason) if reason.contains("cannot parse")),
        "{found:?}"
    );
    assert!(found.state.loads(false));
    assert!(!found.state.loads(true));
    assert_eq!(found.entry, None);

    let error = record(tmp.path(), &dir, "p", None, None, None, false).unwrap_err();
    assert!(error.contains("move the file aside"), "{error}");
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "{\"version\": 1, \"plugins\": {"
    );

    // A record that cannot be read at all is reported the same way.
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(load(tmp.path()).unwrap_err().contains("cannot read"));

    // So is a record from a later version.
    fs::remove_dir(&path).unwrap();
    fs::write(&path, "{\"version\": 2, \"plugins\": {}}").unwrap();
    assert!(load(tmp.path())
        .unwrap_err()
        .contains("unsupported record version 2"));
}

#[test]
fn recorded_paths_cannot_traverse() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin(tmp.path(), "p", &[("plugin.yaml", b"name: p\n")]);
    let print = print(&dir);
    let folder = key(&dir);
    let absolute = |path: &str| {
        let mut base = std::path::absolute(&dir).unwrap();
        base.push(path);
        base.to_string_lossy().into_owned()
    };

    // Each entry differs from a valid one in a single field.
    let valid = serde_json::json!({
        "name": "p",
        "source": "https://github.com/example/p.git",
        "commit": COMMIT,
        "subfolder": "plugins/p",
        "git_ref": "v1.2.3",
        "recorded_at": "2026-12-04T00:00:00Z",
        "fingerprint": print,
        "local": false
    });
    let cases: Vec<(String, &str, serde_json::Value)> = vec![
        (folder.clone(), "subfolder", "../outside".into()),
        (folder.clone(), "subfolder", "plugins/../../outside".into()),
        (folder.clone(), "subfolder", absolute("x").into()),
        (folder.clone(), "subfolder", "".into()),
        (folder.clone(), "subfolder", "./p".into()),
        (folder.clone(), "source", "../../outside".into()),
        (folder.clone(), "source", absolute("../outside").into()),
        (folder.clone(), "source", "file:///etc/passwd".into()),
        (folder.clone(), "git_ref", "".into()),
        (folder.clone(), "git_ref", "-oops".into()),
        (folder.clone(), "git_ref", "v1\u{7}".into()),
        (folder.clone(), "git_ref", "HEAD:refs/tags/x".into()),
        (folder.clone(), "git_ref", "a b".into()),
        (folder.clone(), "commit", "abc".into()),
        (folder.clone(), "commit", COMMIT.to_uppercase().into()),
        (folder.clone(), "fingerprint", "0".repeat(63).into()),
        (absolute("../q"), "name", "p".into()),
        ("relative/p".into(), "name", "p".into()),
    ];
    for (plugin_key, field, value) in cases {
        let mut entry = valid.clone();
        entry[field] = value.clone();
        let text = serde_json::json!({"version": 1, "plugins": {plugin_key.clone(): entry}});
        fs::write(record_path(tmp.path()), text.to_string()).unwrap();
        let found = check(&load(tmp.path()), &dir, "p").state;
        assert!(
            matches!(&found, PluginState::RecordUnreadable(reason) if reason.contains("invalid entry")),
            "{plugin_key} {field}={value}: {found:?}"
        );
    }

    let mut entry = valid.clone();
    entry["source"] = absolute("").into();
    entry["subfolder"] = serde_json::Value::Null;
    let text = serde_json::json!({"version": 1, "plugins": {folder.clone(): entry}});
    fs::write(record_path(tmp.path()), text.to_string()).unwrap();
    assert_eq!(
        check(&load(tmp.path()), &dir, "p").state,
        PluginState::Verified
    );
    // A record written before the field existed still reads.
    entry.as_object_mut().unwrap().remove("git_ref");
    let text = serde_json::json!({"version": 1, "plugins": {folder.clone(): entry}});
    fs::write(record_path(tmp.path()), text.to_string()).unwrap();
    assert_eq!(
        check(&load(tmp.path()), &dir, "p").state,
        PluginState::Verified
    );

    // Writes refuse the same values, and leave the record as it was.
    fs::remove_file(record_path(tmp.path())).unwrap();
    for source in ["../../outside", "relative/path", "file:///etc"] {
        let error = record(tmp.path(), &dir, "p", Some(source), None, None, false).unwrap_err();
        assert!(
            error.contains("invalid entry") || error.starts_with("the source is refused"),
            "{source}: {error}"
        );
    }
    let error = record(tmp.path(), &dir, "p", None, Some("HEAD"), None, false).unwrap_err();
    assert!(error.contains("invalid entry"), "{error}");
    assert!(!record_path(tmp.path()).exists());
}

#[test]
fn record_reports_files_it_cannot_write() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin(tmp.path(), "p", &[("plugin.yaml", b"name: p\n")]);

    let missing = record(
        tmp.path(),
        &tmp.path().join("gone"),
        "g",
        None,
        None,
        None,
        false,
    );
    assert!(missing.unwrap_err().contains("cannot fingerprint"));

    let file_home = tmp.path().join("file-home");
    fs::write(&file_home, "").unwrap();
    let error = record(&file_home, &dir, "p", None, None, None, false).unwrap_err();
    assert!(error.contains("cannot create"), "{error}");

    let home = tmp.path().join("home");
    fs::create_dir_all(record_path(&home).with_extension("json.lock")).unwrap();
    let error = record(&home, &dir, "p", None, None, None, false).unwrap_err();
    assert!(error.contains("cannot open"), "{error}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sealed = tmp.path().join("sealed");
        fs::create_dir(&sealed).unwrap();
        fs::write(record_path(&sealed).with_extension("json.lock"), "").unwrap();
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o500)).unwrap();
        let result = record(&sealed, &dir, "p", None, None, None, false);
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o700)).unwrap();
        // A superuser can write anywhere; everyone else is refused.
        if let Err(error) = result {
            assert!(error.contains("cannot write"), "{error}");
        }
    }
}

const WORKER: &str = "HERMES_PLUGIN_PROVENANCE_WORKER";
const PER_WORKER: usize = 12;

#[test]
fn two_processes_recording_at_once_keep_every_entry() {
    if let Ok(spec) = std::env::var(WORKER) {
        let (worker, home) = spec.split_once('|').unwrap();
        let home = Path::new(home);
        for index in 0..PER_WORKER {
            let dir = home.join("plugins").join(format!("w{worker}-{index}"));
            record(home, &dir, "p", None, None, None, false).unwrap();
        }
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    for worker in 0..2 {
        for index in 0..PER_WORKER {
            plugin(
                &home.join("plugins"),
                &format!("w{worker}-{index}"),
                &[(
                    "plugin.yaml",
                    format!("name: w{worker}-{index}\n").as_bytes(),
                )],
            );
        }
    }
    let (_, module) = module_path!().split_once("::").unwrap();
    let test = format!("{module}::two_processes_recording_at_once_keep_every_entry");
    let children: Vec<_> = (0..2)
        .map(|worker| {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap()); // nosemgrep: rust.lang.security.current-exe.current-exe
            child
                .args(["--exact", &test, "--nocapture"])
                .env(WORKER, format!("{worker}|{}", home.display()));
            if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
                child.env("LLVM_PROFILE_FILE", std::path::absolute(profile).unwrap());
            }
            child.spawn().unwrap()
        })
        .collect();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }

    let loaded = load(home).unwrap();
    assert_eq!(loaded.plugins.len(), 2 * PER_WORKER);
    for (folder, entry) in &loaded.plugins {
        assert_eq!(
            check(&load(home), Path::new(folder), &entry.name).state,
            PluginState::Verified
        );
        assert_eq!(entry.fingerprint, print(Path::new(folder)));
    }
}

#[test]
fn descriptions_name_the_state_source_and_next_command() {
    let entry = ProvenanceEntry {
        name: "p".into(),
        source: "https://github.com/example/p.git".into(),
        commit: Some(COMMIT.into()),
        git_ref: None,
        subfolder: None,
        recorded_at: "2026-12-04T00:00:00Z".into(),
        fingerprint: "0".repeat(64),
        local: false,
    };
    let with = |state: PluginState, entry: Option<&ProvenanceEntry>| {
        Provenance {
            state,
            entry: entry.cloned(),
        }
        .describe("p", Path::new("/plugins/p"))
    };
    let local = ProvenanceEntry {
        source: "/home/me/p".into(),
        commit: None,
        local: true,
        ..entry.clone()
    };
    assert_eq!(
        with(PluginState::Verified, Some(&entry)),
        "verified; from https://github.com/example/p.git @ 01234567"
    );
    assert_eq!(
        with(PluginState::Changed, Some(&entry)),
        "changed; from https://github.com/example/p.git @ 01234567; files differ from the record, not loaded; review them, then run `hermes plugins record p`"
    );
    assert_eq!(
        with(PluginState::Local, Some(&local)),
        "local; from /home/me/p"
    );
    assert_eq!(
        with(PluginState::LocalEdited, Some(&local)),
        "local-edited; from /home/me/p; files changed since they were recorded; review them, then run `hermes plugins record p --local`, or reinstall the plugin"
    );
    assert_eq!(
        with(PluginState::Unrecorded, None),
        "unrecorded; not verified; run `hermes plugins record p` to record it"
    );
    assert_eq!(
        with(PluginState::RecordUnreadable("bad".into()), None),
        "record-unreadable (bad); not verified"
    );
    assert_eq!(
        with(PluginState::Missing, Some(&entry)),
        "missing; from https://github.com/example/p.git @ 01234567; the recorded folder is gone; reinstall it, or run `hermes plugins remove p` to drop its record; that run removes no installed plugin"
    );
    // A name that is not one plain word is never put in a command.
    assert_eq!(
        Provenance {
            state: PluginState::Unrecorded,
            entry: None,
        }
        .describe("Mock fixture\n--local", Path::new("/plugins/p")),
        "unrecorded; not verified; run `hermes plugins record <name>` for the plugin whose folder is \"/plugins/p\" to record it"
    );

    // (state, loads with the strict setting off, loads with it on)
    for (state, open, strict) in [
        (PluginState::Verified, true, true),
        (PluginState::Local, true, true),
        (PluginState::LocalEdited, true, false),
        (PluginState::Unrecorded, true, false),
        (PluginState::RecordUnreadable(String::new()), true, false),
        (PluginState::Changed, false, false),
        (PluginState::Missing, false, false),
    ] {
        assert_eq!(state.loads(false), open, "{state:?}");
        assert_eq!(state.loads(true), strict, "{state:?}");
    }
}

#[test]
fn each_state_is_reported_once_per_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("p");
    assert!(first_report(&dir, &PluginState::Unrecorded));
    assert!(!first_report(&dir, &PluginState::Unrecorded));
    assert!(first_report(&dir, &PluginState::Changed));
    assert!(first_report(
        &tmp.path().join("q"),
        &PluginState::Unrecorded
    ));
}

#[path = "plugin_provenance_account_tests.rs"]
mod account;
#[path = "plugin_provenance_links_tests.rs"]
mod links;
#[path = "plugin_provenance_rules_tests.rs"]
mod rules;
#[path = "plugin_provenance_swap_tests.rs"]
mod swap;
#[path = "plugin_provenance_text_tests.rs"]
mod text;
