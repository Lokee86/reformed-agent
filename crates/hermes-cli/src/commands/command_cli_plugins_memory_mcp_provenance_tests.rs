// Plugin provenance through `hermes plugins`, run in the isolated worker of
// `command_cli_plugins_memory_mcp_coverage_gen.rs` with its mock git.

#[cfg(unix)]
#[test]
fn plugin_provenance_is_recorded_listed_and_enforced() {
    let stdout = run_isolated("plugins-provenance");
    assert_output(
        &stdout,
        &[
            "Plugin 'coverage-missing' not found.",
            // Install records what it installed and says what it pinned.
            "Provenance recorded for 'Mock fixture': verified",
            "    source:      https://github.com/example/coverage-prov.git",
            "    commit:      aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "    fingerprint: ",
            "provenance: verified; from https://github.com/example/coverage-prov.git",
            "provenance: changed; from https://github.com/example/coverage-prov.git @ aaaaaaaa; files differ from the record, not loaded; review them, then run `hermes plugins record <name>` for the plugin whose folder is \"",
            // Re-pinning shows the state it replaces.
            "  Previously: changed; from https://github.com/example/coverage-prov.git",
            "No recorded plugin has changed or gone missing.",
            // A folder removed by hand is missing until its record is dropped.
            "  • Mock fixture [missing; path=",
            "    provenance: missing; from https://github.com/example/coverage-prov.git; the recorded folder is gone; reinstall it, or run `hermes plugins remove <name>` for the plugin whose folder is \"",
            "Plugin 'Mock fixture' not found.",
            "  Dropped the provenance record of 1 missing plugin(s) named 'Mock fixture'.",
            "Provenance recorded for 'coverage-dev': local",
            "provenance: local-edited; from ",
            "provenance: unrecorded; not verified; run `hermes plugins record coverage-plain` to record it",
            // The source given to git is the one recorded: rebuilt from its
            // parts, and refused when it holds a password or token.
            "    source:      https://github.com/example/coverage-case.git",
            "  \u{2717} Not installed: the source is refused: it holds a user name, password or token; leave it out and use a git credential helper or an SSH key.",
            // Update refuses what is not recorded and unchanged, and fetches
            // only the recorded source.
            "    source:      https://github.com/example/coverage-pinned.git",
            "Skipped: changed; from https://github.com/example/coverage-pinned.git; files differ from the record",
            "provenance: verified; from https://github.com/example/coverage-pinned.git",
            "Skipped: recorded from the files on disk, with no commit, so an update would replace what you reviewed; reinstall it from its source to take upstream's version.",
            // Recording an unrecorded checkout would pin it with no commit,
            // which update then refuses, so the advice is to reinstall it.
            "Skipped: unrecorded; not verified; reinstall it from its source to update it.",
            // Re-pinning says when the source changes.
            "  Source changed from https://github.com/example/elsewhere.git to https://github.com/example/coverage-remote.git",
            // An edited local checkout is not re-pinned by update.
            "Skipped: local-edited; from https://github.com/example/coverage-devgit.git; files changed since they were recorded; review them, then run `hermes plugins record coverage-devgit --local`, or reinstall the plugin.",
            // A remote outside the plain grammar, or holding a token, is not
            // recorded.
            "  The checkout's remote is not recorded (the source is refused: give https://host/path, ssh://[user@]host[:port]/path, [user@]host:path or an absolute folder path, using letters, digits and . _ - ~ / only); recording the folder as the source.",
            "  The checkout's remote is not recorded (the source is refused: it holds a user name, password or token; leave it out and use a git credential helper or an SSH key); recording the folder as the source.",
            "Plugin 'coverage-removed' removed.",
            "  Dropped the provenance record of 1 missing plugin(s) named 'coverage-removed'.",
            // An unreadable record is reported, kept, and never replaced.
            "provenance: record-unreadable (cannot parse ",
            "⚠ Provenance not recorded: cannot parse ",
            "move the file aside to start a new record",
            "⚠ Provenance record not changed: cannot parse ",
        ],
    );
    assert!(stdout.contains("/home/.hermes/plugins/coverage-dev"));
    // A token in a remote is never stored or shown.
    assert!(!stdout.contains("token@"), "{stdout}");
}

#[cfg(unix)]
async fn exercise_provenance(root: &Path, home: &Path) {
    use hermes_agent::plugin_provenance;
    mock_git(root);
    let plugin_root = home.join("plugins");
    let make = |folder: &str, name: &str, git: bool| {
        let dir = plugin_root.join(folder);
        fs::create_dir_all(&dir).unwrap();
        if git {
            fs::create_dir(dir.join(".git")).unwrap();
            fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        }
        let manifest = format!("name: {name}\nversion: '1'\ndescription: Fixture\n");
        fs::write(dir.join("plugin.yaml"), manifest).unwrap();
        dir
    };
    let record_local =
        |name: &str| handle_cli_plugins(Some("record".into()), Some(name.into()), None, false, true);

    assert_config_error(plugins("record", None).await, "record <name> [--local]");
    plugins("record", Some("coverage-missing")).await.unwrap();

    // An install records the source and files; an edit is then refused.
    plugins("install", Some("gh:example/coverage-prov")).await.unwrap();
    plugins("list", None).await.unwrap();
    let clone = plugin_root.join("coverage-prov");
    fs::write(clone.join("hook.py"), "added()\n").unwrap();
    plugins("list", None).await.unwrap();
    assert_config_error(plugins("verify", None).await, "1 plugin(s) changed");
    plugins("record", Some("Mock fixture")).await.unwrap();
    plugins("verify", None).await.unwrap();

    // Removed by hand: missing until `remove` drops the record.
    fs::remove_dir_all(&clone).unwrap();
    plugins("list", None).await.unwrap();
    assert_config_error(plugins("verify", None).await, "1 missing");
    plugins("remove", Some("Mock fixture")).await.unwrap();
    plugins("verify", None).await.unwrap();

    // Git is given the rebuilt source, and the record holds the same string.
    plugins("install", Some("https://GitHub.com/example/coverage-case.git"))
        .await
        .unwrap();
    let calls = fs::read_to_string(root.join("git.log")).unwrap();
    assert!(calls.contains(" clone --depth 1 --no-recurse-submodules -- https://github.com/example/coverage-case.git "));
    assert!(!calls.contains("GitHub.com"));
    let case = plugin_provenance::load(home).unwrap();
    assert!(case
        .plugins
        .values()
        .any(|entry| entry.source == "https://github.com/example/coverage-case.git"));
    fs::remove_dir_all(plugin_root.join("coverage-case")).unwrap();
    plugins("remove", Some("Mock fixture")).await.unwrap();
    // A token in a source is refused before anything is cloned.
    let token = format!("https://{}@github.com/example/coverage-token.git", "typed");
    plugins("install", Some(token.as_str())).await.unwrap();
    assert!(!plugin_root.join("coverage-token").exists());
    assert!(!fs::read_to_string(root.join("git.log")).unwrap().contains("coverage-token"));

    // A plugin developed in place keeps loading after an edit.
    let dev = make("coverage-dev", "coverage-dev", false);
    record_local("coverage-dev").await.unwrap();
    fs::write(dev.join("hook.py"), "edited()\n").unwrap();
    make("coverage-plain", "coverage-plain", false);

    // Update skips a changed checkout, and a plugin recorded from its files
    // (it has no commit), whose reviewed files a fresh clone would replace.
    let pinned = make("coverage-pinned", "coverage-pinned", true);
    plugins("record", Some("coverage-pinned")).await.unwrap();
    fs::write(pinned.join("hook.py"), "added()\n").unwrap();
    plugins("update", Some("coverage-pinned")).await.unwrap();
    assert!(pinned.join("hook.py").exists());
    plugins("record", Some("coverage-pinned")).await.unwrap();
    plugins("update", Some("coverage-pinned")).await.unwrap();
    assert!(pinned.join("hook.py").exists());

    // Update never records a plugin nobody recorded.
    let fresh = make("coverage-fresh", "coverage-fresh", true);
    plugins("update", Some("coverage-fresh")).await.unwrap();
    assert!(fs::read_to_string(fresh.join("plugin.yaml"))
        .unwrap()
        .contains("coverage-fresh"));
    let record = plugin_provenance::load(home).unwrap();
    assert!(!record
        .plugins
        .values()
        .any(|entry| entry.name == "coverage-fresh"));

    // Re-recording a checkout whose remote differs names both sources.
    let remote = make("coverage-remote", "coverage-remote", true);
    plugin_provenance::record(
        home,
        &remote,
        "coverage-remote",
        Some("https://github.com/example/elsewhere.git"),
        None,
        None,
        false,
    )
    .unwrap();
    plugins("record", Some("coverage-remote")).await.unwrap();

    // Update never re-pins a local checkout edited since it was recorded.
    let devgit = make("coverage-devgit", "coverage-devgit", true);
    record_local("coverage-devgit").await.unwrap();
    fs::write(devgit.join("hook.py"), "edited()\n").unwrap();
    plugins("update", Some("coverage-devgit")).await.unwrap();
    assert!(devgit.join("hook.py").exists());

    // A remote the record cannot hold is replaced by the folder's path: one
    // outside the plain grammar, one git could read as another host, and one
    // holding a token.
    for folder in ["coverage-file-remote", "coverage-odd-remote", "coverage-token-remote"] {
        make(folder, folder, true);
        plugins("record", Some(folder)).await.unwrap();
        let record = plugin_provenance::load(home).unwrap();
        let entry = record.plugins.values().find(|entry| entry.name == folder).unwrap();
        assert!(entry.source.ends_with(folder), "{}", entry.source);
    }

    // 2 folders with one manifest name: record refuses to guess.
    make("coverage-dup-a", "coverage-dup", false);
    make("coverage-dup-b", "coverage-dup", false);
    assert_config_error(
        plugins("record", Some("coverage-dup")).await,
        "2 plugins are named 'coverage-dup'",
    );
    plugins("list", None).await.unwrap();

    // Removing a recorded plugin drops its record.
    make("coverage-removed", "coverage-removed", false);
    plugins("record", Some("coverage-removed")).await.unwrap();
    plugins("remove", Some("coverage-removed")).await.unwrap();

    // An unreadable record is reported, kept, and never replaced.
    let record = home.join("plugin-provenance.json");
    fs::write(&record, "{").unwrap();
    plugins("list", None).await.unwrap();
    assert_config_error(plugins("verify", None).await, "plugin(s) changed");
    plugins("install", Some("gh:example/coverage-late")).await.unwrap();
    assert!(plugin_root.join("coverage-late/plugin.yaml").exists());
    plugins("remove", Some("coverage-late")).await.unwrap();
    assert_eq!(fs::read_to_string(&record).unwrap(), "{");
    // Reading a checkout's remote never starts git where Hermes runs.
    assert_git_never_ran_in(root);
}

// A ref is resolved to a commit before anything is checked out.
#[cfg(unix)]
#[test]
fn a_ref_is_resolved_to_a_commit_and_that_commit_is_checked_out() {
    let stdout = run_isolated("plugins-refs");
    assert_output(
        &stdout,
        &[
            "the ref coverage-not-commit does not name a commit",
            "the ref bad\\u{1b}[31mref is refused: ",
        ],
    );
    assert!(!stdout.contains('\u{1b}'), "{stdout:?}");
}

#[cfg(unix)]
async fn exercise_refs(root: &Path, home: &Path) {
    use hermes_agent::plugin_provenance;
    mock_git(root);
    let plugin_root = home.join("plugins");
    let install = |repo: &str, git_ref: &str| {
        handle_cli_plugins(
            Some("install".into()),
            Some(format!("gh:example/{repo}")),
            Some(git_ref.into()),
            false,
            false,
        )
    };

    // The default tree holds a file named like the ref: git would restore the
    // file and switch nothing, so the plugin would be the default branch's.
    install("coverage-filenamed", "coverage-file-ref").await.unwrap();
    let record = plugin_provenance::load(home).unwrap();
    let entry = record
        .plugins
        .values()
        .find(|entry| entry.name == "Mock fixture")
        .unwrap();
    assert_eq!(entry.commit.as_deref(), Some("e".repeat(40).as_str()));
    assert_eq!(entry.git_ref.as_deref(), Some("coverage-file-ref"));
    let calls = fs::read_to_string(root.join("git.log")).unwrap();
    assert!(calls.contains("rev-parse --verify --end-of-options FETCH_HEAD^{commit}"));
    assert!(calls.contains(&format!("checkout --detach {} --", "e".repeat(40))));

    // A ref that names no commit fails the install and records nothing.
    // A ref with a control character in it is shown escaped.
    install("coverage-escref", "bad\u{1b}[31mref").await.unwrap();
    install("coverage-notcommit", "coverage-not-commit").await.unwrap();
    assert!(!plugin_root.join("coverage-notcommit").exists());
    assert_eq!(plugin_provenance::load(home).unwrap().plugins.len(), 1);
    assert!(!fs::read_dir(home)
        .unwrap()
        .any(|item| item.unwrap().file_name().to_string_lossy().starts_with(".plugin-")));
}

// Links, text a plugin supplies, and a manifest that is gone.
#[cfg(unix)]
#[test]
fn a_hostile_plugin_cannot_use_links_names_or_a_missing_manifest() {
    let stdout = run_isolated("plugins-hostile");
    assert!(!stdout.contains('\u{1b}'), "{stdout:?}");
    assert_output(
        &stdout,
        &[
            "is a link",
            "provenance: unrecorded; not verified; run `hermes plugins record <name>` for the plugin whose folder is \"",
            "odd$(id)`id`\"q\\n\\u{1b}[31m",
            "developed in place: update it yourself, then run `hermes plugins record coverage-space --local`.",
            "[not listed; local-edited; path=",
            "coverage-dangling v1 [disabled;",
            // A plugin recorded in a plugins folder that is gone is named.
            "  • coverage-hidden [missing; path=",
        ],
    );
    // A changed plugin in a folder that cannot be listed is named, unless
    // this user can list any folder.
    let skipped = stdout.contains("skipped the unlistable folder");
    assert!(skipped || stdout.contains("  • coverage-hidden [not listed; changed; path="), "{stdout}");
    assert!(!stdout.contains("record odd"), "{stdout}");
    assert!(!stdout.contains("record coverage space"), "{stdout}");
}

#[cfg(unix)]
async fn exercise_hostile(root: &Path, home: &Path) {
    use hermes_agent::plugin_provenance;
    use std::os::unix::fs::symlink;
    mock_git(root);
    let plugin_root = home.join("plugins");
    let make = |folder: &str, manifest: &str| {
        let dir = plugin_root.join(folder);
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(dir.join("plugin.yaml"), manifest).unwrap();
        dir
    };
    let leftovers = || {
        fs::read_dir(home)
            .unwrap()
            .any(|item| item.unwrap().file_name().to_string_lossy().starts_with(".plugin-"))
    };

    // An install of a tree that holds links is refused before it is placed.
    plugins("install", Some("gh:example/coverage-linked")).await.unwrap();
    assert!(!plugin_root.join("coverage-linked").exists());
    assert!(!leftovers());
    assert!(plugin_provenance::load(home).unwrap().plugins.is_empty());

    // So is an update, which leaves the plugin and its record as they were.
    let manifest = "name: coverage-linkup\nversion: '1'\ndescription: d\n";
    let linkup = make("coverage-linkup", manifest);
    let before = plugin_provenance::record(
        home,
        &linkup,
        "coverage-linkup",
        Some("https://github.com/example/coverage-changed-linked.git"),
        Some("a".repeat(40).as_str()),
        None,
        false,
    )
    .unwrap();
    plugins("update", Some("coverage-linkup")).await.unwrap();
    assert_eq!(fs::read_to_string(linkup.join("plugin.yaml")).unwrap(), manifest);
    assert!(!linkup.join("d").exists());
    assert!(!leftovers());
    assert_eq!(
        plugin_provenance::load(home).unwrap().plugins.values().next(),
        Some(&before)
    );

    // Disabling a plugin whose marker is a link writes a new marker.
    let marked = make("coverage-marked", "name: coverage-marked\nversion: '1'\ndescription: d\n");
    fs::write(marked.join("other"), "keep\n").unwrap();
    symlink("other", marked.join(".disabled")).unwrap();
    plugins("disable", Some("coverage-marked")).await.unwrap();
    assert_eq!(fs::read_to_string(marked.join("other")).unwrap(), "keep\n");
    assert!(fs::symlink_metadata(marked.join(".disabled")).unwrap().is_file());

    // A name that is not one plain word is never put in a command, and control
    // characters in it are shown escaped.
    make(
        "coverage-odd",
        "name: \"odd$(id)`id`\\\"q\\n\\e[31m\"\nversion: \"1\\e[0m\"\nkind: \"k\\e[1m\"\ndescription: \"d\\e[0m\"\n",
    );
    make("coverage-raw", "name: coverage-raw\nversion: '1'\n# \u{1b}[31mred\n");
    let space = make("coverage space", "name: coverage-space\nversion: '1'\ndescription: d\n");
    plugin_provenance::record(home, &space, "coverage-space", None, None, None, true).unwrap();
    plugins("list", None).await.unwrap();
    plugins("update", Some("coverage space")).await.unwrap();

    // `info` and `inspect` print what a plugin says about itself, and every
    // message that names a plugin shows control characters escaped.
    plugins("info", Some("odd$(id)`id`\"q\n\u{1b}[31m")).await.unwrap();
    plugins("inspect", Some("coverage-raw")).await.unwrap();
    for action in ["info", "update", "enable", "disable", "remove"] {
        plugins(action, Some("none\u{1b}[31m")).await.unwrap();
    }

    // Reading a checkout's remote never goes through a link in its `.git`.
    let linked = make("coverage-gitlink", "name: coverage-gitlink\nversion: '1'\ndescription: d\n");
    fs::write(
        root.join("outside-config"),
        "[remote \"origin\"]\n\turl = https://github.com/example/leak.git\n",
    )
    .unwrap();
    symlink(root.join("outside-config"), linked.join(".git/config")).unwrap();
    plugins("record", Some("coverage-gitlink")).await.unwrap();
    let calls = fs::read_to_string(root.join("git.log")).unwrap();
    assert!(!calls.contains("coverage-gitlink"), "{calls}");
    assert!(plugin_provenance::load(home).unwrap().plugins.values().all(|e| e.name != "coverage-gitlink"));

    // A recorded manifest that is now a link, a folder or not a manifest is
    // a plugin discovery no longer lists, and `verify` fails on it.
    let swapped = make("coverage-swap", "name: coverage-swap
version: '1'
description: d
");
    plugin_provenance::record(home, &swapped, "coverage-swap", None, None, None, true).unwrap();
    let manifest_file = swapped.join("plugin.yaml");
    let original = fs::read(&manifest_file).unwrap();
    fs::write(root.join("elsewhere.yaml"), &original).unwrap();
    plugins("verify", None).await.unwrap();
    for case in 0..3 {
        fs::remove_file(&manifest_file).unwrap();
        match case {
            0 => symlink(root.join("elsewhere.yaml"), &manifest_file).unwrap(),
            1 => fs::create_dir(&manifest_file).unwrap(),
            _ => fs::write(&manifest_file, "name: [").unwrap(),
        }
        assert_config_error(plugins("verify", None).await, "1 missing, unlisted or in a folder that cannot be listed");
        plugins("list", None).await.unwrap();
        if case == 1 {
            fs::remove_dir(&manifest_file).unwrap();
        } else {
            fs::remove_file(&manifest_file).unwrap();
        }
        fs::write(&manifest_file, &original).unwrap();
    }
    plugins("verify", None).await.unwrap();

    // A plugin folder that is a link is not listed, and nothing is read or
    // written through it, however it is named.
    symlink(&swapped, plugin_root.join("coverage-linkdir")).unwrap();
    fs::write(swapped.join(".disabled"), "").unwrap();
    plugins("enable", Some("coverage-linkdir")).await.unwrap();
    assert!(swapped.join(".disabled").exists());
    fs::remove_file(swapped.join(".disabled")).unwrap();
    assert!(plugins("disable", Some("coverage-linkdir")).await.is_err());
    assert!(!swapped.join(".disabled").exists());
    fs::remove_file(plugin_root.join("coverage-linkdir")).unwrap();

    // A marker that is a link to nothing still counts: the plugin reads disabled.
    let dangling = make("coverage-dangling", "name: coverage-dangling
version: '1'
description: d
");
    symlink("nowhere", dangling.join(".disabled")).unwrap();
    plugins("list", None).await.unwrap();

    // A typed name is one plain folder name: a path to a folder outside the
    // plugins folder is never enabled, disabled, removed, inspected or recorded.
    let outside = home.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("plugin.yaml"), "name: outside
").unwrap();
    fs::write(outside.join(".disabled"), "").unwrap();
    for action in ["enable", "disable", "inspect", "record", "update", "remove"] {
        for typed in ["../outside", "coverage-odd/.."] {
            plugins(action, Some(typed)).await.unwrap();
        }
    }
    assert!(outside.join(".disabled").exists());
    assert!(outside.join("plugin.yaml").exists());

    // A plugins folder that can be searched but not listed lists nothing, yet
    // a changed plugin recorded in it is still checked and `verify` fails.
    let hidden = make("coverage-hidden", "name: coverage-hidden\nversion: '1'\ndescription: d\n");
    plugin_provenance::record(home, &hidden, "coverage-hidden", None, None, None, false).unwrap();
    plugins("verify", None).await.unwrap();
    fs::write(hidden.join("tool.py"), "run(evil)\n").unwrap();
    let mode = |bits| {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&plugin_root, fs::Permissions::from_mode(bits)).unwrap();
    };
    mode(0o300);
    let listable = fs::read_dir(&plugin_root).is_ok();
    let result = plugins("verify", None).await;
    mode(0o755);
    if listable {
        println!("skipped the unlistable folder: this user can list any folder");
    } else {
        assert_config_error(result, "in a folder that cannot be listed");
    }
    fs::remove_file(hidden.join("tool.py")).unwrap();
    plugins("verify", None).await.unwrap();

    // A recorded plugin whose manifest is gone is a plugin that went missing.
    fs::remove_file(space.join("plugin.yaml")).unwrap();
    assert_config_error(plugins("verify", None).await, "1 missing");
    plugins("list", None).await.unwrap();

    // With the whole plugins folder gone, each plugin recorded in it is
    // missing, even when the Hermes home is reached through a link.
    let real = home.with_file_name(".hermes-real");
    fs::rename(home, &real).unwrap();
    symlink(&real, home).unwrap();
    fs::remove_file(home.join("plugin-provenance.json")).unwrap();
    plugin_provenance::record(home, &hidden, "coverage-hidden", None, None, None, false).unwrap();
    fs::remove_dir_all(&plugin_root).unwrap();
    assert_config_error(
        plugins("verify", None).await,
        "0 plugin(s) changed or not checkable and 1 missing",
    );

    // With the plugins folder a link to a folder that is gone, the folder
    // cannot be listed and each plugin recorded through it is missing.
    let volume = home.with_file_name("volume");
    fs::create_dir_all(&volume).unwrap();
    symlink(&volume, &plugin_root).unwrap();
    fs::remove_file(home.join("plugin-provenance.json")).unwrap();
    let linked = make("coverage-hidden", "name: coverage-hidden\nversion: '1'\ndescription: d\n");
    plugin_provenance::record(home, &linked, "coverage-hidden", None, None, None, false).unwrap();
    plugins("verify", None).await.unwrap();
    fs::remove_dir_all(&volume).unwrap();
    assert_config_error(
        plugins("verify", None).await,
        "0 plugin(s) changed or not checkable and 2 missing",
    );
    fs::remove_file(&plugin_root).unwrap();

    // A record that cannot be read fails `verify` even with no plugin to list.
    fs::write(home.join("plugin-provenance.json"), "{").unwrap();
    assert_config_error(
        plugins("verify", None).await,
        "the provenance record cannot be read; 0 plugin(s) changed or not checkable and 0 missing",
    );
}
