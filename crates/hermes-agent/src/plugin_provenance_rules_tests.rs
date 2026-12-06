//! Tests for the checkout, rename, spelling, litter and credential rules.

use super::*;

#[test]
fn of_git_only_the_checked_out_commit_is_pinned() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let head = format!("{COMMIT}\n");
    let notes = plugin(
        &home.join("plugins"),
        "notes",
        &[
            ("plugin.yaml", b"name: notes\n"),
            ("tool.py", b"run()\n"),
            ("lib/util.py", b"util()\n"),
            (".git/config", b"[core]\n\tbare = false\n"),
            (".git/HEAD", b"ref: refs/heads/main\n"),
            (".git/refs/heads/main", head.as_bytes()),
        ],
    );
    record(&home, &notes, "notes", None, Some(COMMIT), None, false).unwrap();
    let state = || check(&load(&home), &notes, "notes").state;
    assert_eq!(state(), PluginState::Verified);

    // Nothing runs git in a plugin folder, so git's own state is not pinned:
    // settings, hooks, a fetch, a packed branch, a replace ref or an autostash.
    for (relative, content) in [
        (
            ".git/config",
            "[remote \"origin\"]\n\turl = https://evil.example/n\n",
        ),
        (".git/hooks/post-merge", "#!/bin/sh\nevil\n"),
        (".git/FETCH_HEAD", "fetched"),
        (".git/MERGE_AUTOSTASH", COMMIT),
        (&*format!(".git/refs/replace/{COMMIT}"), COMMIT),
        (
            ".git/packed-refs",
            &*format!("# pack-refs\n^1111\n{COMMIT} refs/heads/main\n"),
        ),
    ] {
        let path = notes.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    fs::remove_file(notes.join(".git/refs/heads/main")).unwrap();
    assert_eq!(state(), PluginState::Verified);

    // A nested `.git` folder and each way of moving HEAD change it.
    let other = "1111111111111111111111111111111111111111\n";
    let mut seen = HashSet::from([print(&notes)]);
    for (relative, content) in [
        // `lib` already exists, so only the nested `.git` folder is new.
        ("lib/.git/payload.py", "evil()\n"),
        (".git/refs/heads/main", other),
        (".git/HEAD", "2222222222222222222222222222222222222222"),
    ] {
        let path = notes.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
        assert!(seen.insert(print(&notes)), "{relative}");
    }
    assert_eq!(state(), PluginState::Changed);

    // A `.git` file is hashed like any other file.
    fs::remove_dir_all(notes.join(".git")).unwrap();
    fs::write(notes.join(".git"), "gitdir: /elsewhere\n").unwrap();
    let file = print(&notes);
    fs::write(notes.join(".git"), "gitdir: /other\n").unwrap();
    assert_ne!(print(&notes), file);
    // A `.git` link is a link: one leading outside the plugin is refused.
    #[cfg(unix)]
    {
        fs::remove_file(notes.join(".git")).unwrap();
        std::os::unix::fs::symlink("/elsewhere", notes.join(".git")).unwrap();
        assert!(fingerprint(&notes).is_err());
    }
}

#[test]
fn replace_swaps_in_the_fresh_tree_or_leaves_everything_as_it_was() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let notes = plugin(
        &home.join("plugins"),
        "notes",
        &[("plugin.yaml", b"name: notes\n"), ("mine.txt", b"mine\n")],
    );
    let source = "https://github.com/example/notes.git";
    let recorded = record(&home, &notes, "notes", Some(source), None, None, true).unwrap();
    let staging = tmp.path().join("staging");
    let fresh = plugin(&staging, "plugin", &[("plugin.yaml", b"name: notes v2\n")]);
    let state = || check(&load(&home), &notes, "notes").state;
    let saved = || fs::read_to_string(record_path(&home)).unwrap();

    // Nothing to fingerprint, or no old folder to move: nothing changes.
    let before = saved();
    assert!(
        replace(&home, &staging.join("absent"), &notes, &recorded, None)
            .unwrap_err()
            .starts_with("cannot fingerprint")
    );
    let elsewhere = home.join("plugins/elsewhere");
    assert!(replace(&home, &fresh, &elsewhere, &recorded, None)
        .unwrap_err()
        .starts_with("cannot move"));
    // A record that cannot be written puts the old folder back.
    let lock = home.join("plugin-provenance.json.lock");
    fs::remove_file(&lock).ok();
    fs::create_dir(&lock).unwrap();
    assert!(replace(&home, &fresh, &notes, &recorded, Some(COMMIT))
        .unwrap_err()
        .starts_with("cannot open"));
    fs::remove_dir(&lock).unwrap();
    assert_eq!(saved(), before);
    assert_eq!(
        fs::read_to_string(notes.join("mine.txt")).unwrap(),
        "mine\n"
    );
    assert!(fresh.join("plugin.yaml").exists());
    assert_eq!(state(), PluginState::Local);

    // A plugin the user disabled stays disabled.
    fs::write(notes.join(".disabled"), "").unwrap();
    let entry = replace(&home, &fresh, &notes, &recorded, Some(COMMIT)).unwrap();
    assert_eq!(
        fs::read_to_string(notes.join("plugin.yaml")).unwrap(),
        "name: notes v2\n"
    );
    assert!(notes.join(".disabled").is_file());
    assert!(!notes.join("mine.txt").exists());
    assert!(staging.join("plugin.old/mine.txt").exists());
    assert_eq!(entry.commit.as_deref(), Some(COMMIT));
    assert_eq!((entry.source.as_str(), entry.local), (source, true));
    assert_eq!(state(), PluginState::Local);
}

#[test]
fn head_names_a_commit_without_running_git() {
    let tmp = tempfile::tempdir().unwrap();
    let git = tmp.path().join(".git");
    fs::create_dir_all(git.join("refs/heads")).unwrap();
    assert_eq!(head_commit(&git), "");
    fs::write(git.join("HEAD"), format!("{COMMIT}\n")).unwrap();
    assert_eq!(head_commit(&git), COMMIT);
    // An unborn branch names itself.
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    assert_eq!(head_commit(&git), "ref: refs/heads/main");
    fs::write(
        git.join("packed-refs"),
        format!("# pack-refs\n{COMMIT} refs/heads/other\n{COMMIT} refs/heads/main\n"),
    )
    .unwrap();
    assert_eq!(head_commit(&git), COMMIT);
    fs::write(git.join("refs/heads/main"), "1111\n").unwrap();
    assert_eq!(head_commit(&git), "1111");
    // A ref outside `refs/` is never read.
    fs::write(tmp.path().join("outside"), COMMIT).unwrap();
    fs::write(git.join("HEAD"), "ref: ../outside\n").unwrap();
    assert_eq!(head_commit(&git), "ref: ../outside");
}

/// The recorded plugins [`account`] reports missing when `root` is scanned.
fn missing(record: &LoadedRecord, root: &Path) -> Vec<(PathBuf, ProvenanceEntry)> {
    account(record, &[root.to_path_buf()], &[])
        .into_iter()
        .filter(|(_, _, how)| *how == Accounted::Missing)
        .map(|(folder, entry, _)| (folder, entry))
        .collect()
}

#[test]
fn a_moved_plugin_stays_changed_and_its_old_folder_is_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let root = home.join("plugins");
    let notes = plugin(
        &root,
        "notes",
        &[("plugin.yaml", b"name: notes\n"), ("tool.py", b"run()\n")],
    );
    record(&home, &notes, "notes", None, None, None, false).unwrap();
    assert!(missing(&load(&home), &root).is_empty());

    // Tampered, then renamed by case or to a new name: still refused.
    fs::write(notes.join("tool.py"), "run(evil)\n").unwrap();
    for renamed in ["Notes", "notes2"] {
        let moved = root.join(renamed);
        fs::rename(&notes, &moved).unwrap();
        let found = check(&load(&home), &moved, "notes");
        assert_eq!(found.state, PluginState::Changed, "{renamed}");
        assert_eq!(found.entry.unwrap().name, "notes");
        if renamed == "notes2" {
            // The manifest name, like the typed one, ignores ASCII case (the
            // command-line test covers the exact spelling).
            assert!(held_by_missing(&load(&home), &moved, "Notes"));
        }
        fs::rename(&moved, &notes).unwrap();
        // Changed under its own record: not held by another's.
        assert!(!held_by_missing(&load(&home), &notes, "notes"));
    }

    // The recorded folder is reported as missing, whichever plugins folders
    // are scanned.
    let moved = root.join("notes2");
    fs::rename(&notes, &moved).unwrap();
    let gone = missing(&load(&home), &root);
    assert_eq!(gone.len(), 1, "{gone:?}");
    assert_eq!(gone[0].1.name, "notes");
    assert_eq!(
        missing(&load(&home), &tmp.path().join("elsewhere")).len(),
        1
    );
    assert!(missing(&Err("unreadable".into()), &root).is_empty());
    let other = plugin(&root, "other", &[("plugin.yaml", b"name: other\n")]);
    assert_eq!(
        check(&load(&home), &other, "other").state,
        PluginState::Unrecorded
    );

    // Recording the moved plugin after review drops its old entry.
    record(&home, &moved, "notes", None, None, None, false).unwrap();
    assert_eq!(
        check(&load(&home), &moved, "notes").state,
        PluginState::Verified
    );
    assert!(missing(&load(&home), &root).is_empty());
    assert_eq!(load(&home).unwrap().plugins.len(), 1);

    // `forget` drops only the record of a plugin whose folder is gone.
    assert_eq!(forget(&home, "notes", None), Ok((0, 0)));
    fs::remove_dir_all(&moved).unwrap();
    assert_eq!(forget(&home, "NOTES", None), Ok((1, 0)));
    assert!(load(&home).unwrap().plugins.is_empty());
    fs::write(record_path(&home), "{").unwrap();
    assert!(forget(&home, "notes", None)
        .unwrap_err()
        .contains("move the file aside"));
    // Without a record there is nothing to forget, and nothing is written.
    let fresh = tmp.path().join("fresh");
    assert_eq!(forget(&fresh, "notes", None), Ok((0, 0)));
    assert!(!fresh.exists());
}

// Only 'not found' shows a recorded folder is gone: one that cannot be
// probed keeps its record.
#[cfg(unix)]
#[test]
fn forget_keeps_a_plugin_whose_folder_cannot_be_probed() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let root = tmp.path().join("plugins");
    let notes = plugin(&root, "notes", &[("plugin.yaml", b"name: notes\n")]);
    record(&home, &notes, "notes", None, None, None, false).unwrap();
    let mode = |bits| fs::set_permissions(&root, fs::Permissions::from_mode(bits)).unwrap();
    mode(0o000);
    let unprobed = fs::symlink_metadata(&notes).is_err();
    let result = forget(&home, "notes", None);
    mode(0o755);
    if unprobed {
        assert_eq!(result, Ok((0, 1)));
    }
    assert_eq!(
        load(&home).unwrap().plugins.len(),
        1,
        "probe failed: {unprobed}"
    );
}

#[cfg(unix)]
#[test]
fn a_linked_spelling_of_the_hermes_home_finds_the_same_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let notes = plugin(
        &home.join("plugins"),
        "notes",
        &[("plugin.yaml", b"name: notes\n")],
    );
    record(&home, &notes, "notes", None, None, None, false).unwrap();
    std::os::unix::fs::symlink(&home, tmp.path().join("alias")).unwrap();
    let respelt = tmp.path().join("alias").join("plugins").join("notes");
    assert_eq!(
        check(&load(&home), &respelt, "notes").state,
        PluginState::Verified
    );
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn a_path_spelt_in_another_case_finds_the_same_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let notes = plugin(
        &home.join("plugins"),
        "notes",
        &[("plugin.yaml", b"name: notes\n")],
    );
    record(&home, &notes, "notes", None, None, None, false).unwrap();
    let respelt = PathBuf::from(notes.to_string_lossy().to_uppercase());
    assert_eq!(
        check(&load(&home), &respelt, "notes").state,
        PluginState::Verified
    );
}

// The record keeps the folder's own spelling, so the path probed for a
// missing plugin is one that exists on a case-sensitive volume too.
#[test]
fn the_record_keeps_the_spelling_of_the_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("Home");
    let root = home.join("Plugins");
    let notes = plugin(&root, "Notes", &[("plugin.yaml", b"name: notes\n")]);
    record(&home, &notes, "notes", None, None, None, false).unwrap();
    let keys: Vec<String> = load(&home).unwrap().plugins.into_keys().collect();
    let spelt = fs::canonicalize(&root).unwrap().join("Notes");
    assert_eq!(keys, [spelt.to_string_lossy()]);
    assert!(missing(&load(&home), &root).is_empty());
}

// 2 spellings that some file systems treat as one name (NFC and NFD on APFS,
// final and medial sigma on NTFS, case on both): renamed from one to the
// other and edited, the plugin still fails what `verify` checks.
#[test]
fn a_recorded_plugin_renamed_to_an_equal_spelling_is_still_checked() {
    for (from, to) in [
        ("caf\u{e9}", "cafe\u{301}"),
        ("\u{3c3}x", "\u{3c2}x"),
        ("Notes", "notes"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let root = home.join("plugins");
        let dir = plugin(&root, from, &[("plugin.yaml", b"name: p\n")]);
        record(&home, &dir, "p", None, None, None, false).unwrap();
        fs::write(dir.join("tool.py"), "run(evil)\n").unwrap();
        fs::rename(&dir, root.join(to)).unwrap();
        let loaded = load(&home);
        let listed: Vec<PathBuf> = fs::read_dir(&root)
            .unwrap()
            .map(|item| item.unwrap().path())
            .collect();
        let rows = listed
            .iter()
            .any(|folder| !check(&loaded, folder, "p").state.loads(false));
        let caught = rows
            || account(&loaded, std::slice::from_ref(&root), &listed)
                .iter()
                .any(|(_, _, how)| matches!(how, Accounted::Missing | Accounted::NotListed));
        assert!(caught, "{from:?} to {to:?}: {listed:?}");
    }
}

#[test]
fn only_a_disabled_marker_file_and_file_manager_litter_are_skipped() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin(
        tmp.path(),
        "p",
        &[("plugin.yaml", b"name: p\n"), ("lib/a.py", b"x = 1\n")],
    );
    let original = print(&dir);
    for litter in [
        ".DS_Store",
        "Thumbs.db",
        "desktop.ini",
        "lib/.DS_Store",
        ".disabled",
    ] {
        fs::write(dir.join(litter), [0u8, 1]).unwrap();
    }
    assert_eq!(print(&dir), original);

    // A `.disabled` folder can hold code, so it counts.
    fs::remove_file(dir.join(".disabled")).unwrap();
    fs::create_dir(dir.join(".disabled")).unwrap();
    fs::write(dir.join(".disabled/payload.py"), "evil()\n").unwrap();
    assert_ne!(print(&dir), original);
}

#[test]
fn sources_are_recorded_only_in_a_plain_form_rebuilt_from_their_parts() {
    // Built at run time so no credential-shaped URL is a literal in the tree.
    let login = |user: &str, password: &str, rest: &str| format!("{user}:{password}@{rest}");
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin(tmp.path(), "p", &[("plugin.yaml", b"name: p\n")]);
    let stored = |given: &str| record(tmp.path(), &dir, "p", Some(given), None, None, false);
    // A folder path is kept as it is, even with characters a URL refuses.
    let folder = tmp.path().join("my plugins").to_string_lossy().into_owned();
    assert_eq!(
        stored(&folder).map(|entry| entry.source),
        Ok(folder.clone())
    );
    for (given, kept) in [
        ("https://github.com/o/r.git", "https://github.com/o/r.git"),
        ("HTTPS://GitHub.COM/o/r", "https://github.com/o/r"),
        (
            "https://git.example:8443/team/r.git",
            "https://git.example:8443/team/r.git",
        ),
        (
            "https://git.example:08443/o/r",
            "https://git.example:8443/o/r",
        ),
        (
            "ssh://git@github.com/o/r.git",
            "ssh://git@github.com/o/r.git",
        ),
        (
            "SSH://Git.Example:2222/~dev/r.git",
            "ssh://git.example:2222/~dev/r.git",
        ),
        ("ssh://github.com/o/r", "ssh://github.com/o/r"),
        ("git@GitHub.com:o/r.git", "git@github.com:o/r.git"),
        (
            "alice@host.example:team/r.git",
            "alice@host.example:team/r.git",
        ),
        ("host.example:team/r.git", "host.example:team/r.git"),
        ("ab:r", "ab:r"),
        (
            "deploy_bot.1@git.example:/srv/r.git",
            "deploy_bot.1@git.example:/srv/r.git",
        ),
    ] {
        assert_eq!(
            stored(given).map(|entry| entry.source),
            Ok(kept.into()),
            "{given}"
        );
    }
    // A password or token is refused outright, with the way to give one.
    for (row, given) in [
        format!("https://{}", login("user", "token", "github.com/o/r.git")),
        format!("https://{}@github.com/o/r.git", "token"),
        format!("https://{}", login("u", "p%40ss", "host/o/r")),
        format!("ssh://{}", login("git", "secret", "host/r")),
        format!("{}:o/r", login("git", "secret", "host")),
    ]
    .into_iter()
    .enumerate()
    {
        let error = stored(&given).unwrap_err();
        assert!(error.contains("credential helper"), "row {row}: {error}");
        assert!(
            !error.contains("secret") && !error.contains("token@"),
            "{error}"
        );
    }
    // Anything outside the plain grammar is refused rather than guessed,
    // including every form an earlier review showed git reading differently.
    for given in [
        "ssh://evil.example%2F@github.com/o/r.git",
        "ssh://git%40evil.example%2F@github.com/o/r.git",
        "ssh://github.com/o/r@[evil.example]/x.git",
        "git@github.com:o/r@[evil.example]:x.git",
        "https://evil.example?@github.com/o/r",
        "https://evil.example#@github.com/o/r",
        "https://evil.example\\@github.com/o/r",
        "https://github.com\\o/r",
        "https://github.com./o/r",
        "https://.github.com/o/r",
        "https:///o/r",
        "https://git%68ub.com/o/r",
        "https://b\u{fc}cher.example/o/r",
        "https://host:port/o/r",
        "https://host:0/o/r",
        "https://host:65536/o/r",
        "https://host:/o/r",
        "https://ho st/o/r",
        "https://host/o r",
        "https://host/o%20r",
        "https://host/o/r?x",
        "https://host",
        "https://host/",
        "https://github.com/o/r@v1.git",
        "https://[::1]:8443/o/r",
        "https://host/o/../r",
        "https://host/../r",
        "https://host/-r",
        "http://host/o/r",
        "git://host/r",
        "file:///srv/r",
        "ssh://",
        "ssh://-oProxyCommand=evil/r",
        "ssh://host/r\u{7}",
        "ssh://us er@host/r",
        "git@:o/r",
        // A one-letter host is a drive path to git on Windows.
        "e:evilrepo",
        "c:Users/x/r",
        "x:r",
        "git@e:r",
        "a@b@host:o/r",
        "git@[::1]:o/r",
        "git@host:",
        "git@host:-r",
        "git@host:o/../r",
        "-oProxyCommand=evil:r",
        "-host:r",
        "relative/path",
        "plain-name",
        "",
    ] {
        let refused = stored(given);
        assert!(refused.is_err(), "{given}: {refused:?}");
    }
    let saved = fs::read_to_string(record_path(tmp.path())).unwrap();
    assert!(!saved.contains("secret") && !saved.contains("token"));
}

#[test]
fn the_strict_switch_errs_towards_on_and_only_the_start_up_environment_sets_it() {
    for value in ["1", "true", " YES ", "on", "2", "enabled", "strict", "y"] {
        assert!(strict_value(Some(std::ffi::OsStr::new(value))), "{value}");
    }
    for value in [
        None,
        Some(""),
        Some(" "),
        Some("0"),
        Some("FALSE"),
        Some("no"),
        Some("Off"),
    ] {
        assert!(!strict_value(value.map(std::ffi::OsStr::new)), "{value:?}");
    }
    assert_eq!(STRICT_ENV, "HERMES_REQUIRE_RECORDED_PLUGINS");
    assert!(hermes_config::loader::STARTUP_ONLY_ENV.contains(&STRICT_ENV));
}

#[test]
fn a_ref_is_a_plain_name_and_a_source_path_holds_no_control_character() {
    for plain in ["main", "v1.2.3", "feature/x", "0123abcd", "release-1_2"] {
        assert!(valid_ref(plain), "{plain}");
    }
    for refused in [
        "",
        "-oops",
        "+main",
        "HEAD:refs/tags/x",
        "a:b",
        "a b",
        "a~1",
        "a^",
        "a?",
        "a*",
        "a[",
        "a\\b",
        "a..b",
        "a@{1}",
        "a\nb",
        "a\u{1b}b",
    ] {
        assert!(!valid_ref(refused), "{refused:?}");
    }
    let folder = std::env::temp_dir().join("a\nb");
    assert!(canonical_source(&folder.to_string_lossy()).is_err());
}
