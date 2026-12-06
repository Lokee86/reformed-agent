//! A plugin tree holds no links: the fingerprint, discovery, a swap and every
//! write into a plugin folder refuse one, and nothing follows one.

use super::*;
use std::fs;

/// Make `at` a link to `target`, a folder when `target` names one beside it.
pub(super) fn link(target: &str, at: &Path) {
    let folder = at.parent().unwrap().join(target).is_dir();
    #[cfg(unix)]
    let made = {
        let _ = folder;
        std::os::unix::fs::symlink(target, at)
    };
    #[cfg(windows)]
    let made = if folder {
        std::os::windows::fs::symlink_dir(target, at)
    } else {
        std::os::windows::fs::symlink_file(target, at)
    };
    made.expect("make a link (Windows needs Developer Mode or an elevated shell)");
}

fn tree(root: &Path, name: &str) -> PathBuf {
    plugin(
        root,
        name,
        &[
            ("plugin.yaml", b"name: p\n"),
            ("lib/a.py", b"a()\n"),
            (".git/HEAD", b"ref: refs/heads/main\n"),
            (
                ".git/refs/heads/main",
                b"0123456789abcdef0123456789abcdef01234567\n",
            ),
        ],
    )
}

#[test]
fn a_link_anywhere_in_a_tree_cannot_be_fingerprinted_recorded_or_verified() {
    for (relative, target) in [
        ("entry.py", "plugin.yaml"),
        ("lib/up.py", "a.py"),
        ("lib/deeper", "."),
        ("desktop.ini", "plugin.yaml"),
        ("Thumbs.db", "plugin.yaml"),
        (".disabled", "plugin.yaml"),
        (".git/objects", "refs"),
        (".git/packed-refs", "HEAD"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let dir = tree(tmp.path(), "p");
        let plain = print(&dir);
        record(&home, &dir, "p", None, None, None, false).unwrap();
        assert_eq!(check(&load(&home), &dir, "p").state, PluginState::Verified);

        link(target, &dir.join(relative));
        let message = fingerprint(&dir).unwrap_err().to_string();
        assert!(
            message.contains(&format!("{relative:?} is a link")),
            "{message}"
        );
        let refused = record(&home, &dir, "p", None, None, None, false).unwrap_err();
        assert!(
            refused.contains(&format!("{relative:?} is a link")),
            "{refused}"
        );
        assert_eq!(check(&load(&home), &dir, "p").state, PluginState::Changed);

        // Without the link the tree is as it was.
        fs::remove_file(dir.join(relative)).ok();
        fs::remove_dir(dir.join(relative)).ok();
        assert_eq!(print(&dir), plain, "{relative}");
        assert_eq!(check(&load(&home), &dir, "p").state, PluginState::Verified);
    }
}

#[test]
fn the_head_of_a_checkout_is_not_read_through_a_link() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tree(tmp.path(), "p");
    fs::write(tmp.path().join("other"), "ref: refs/heads/main\n").unwrap();
    fs::remove_file(dir.join(".git/HEAD")).unwrap();
    link("../../other", &dir.join(".git/HEAD"));
    assert!(fingerprint(&dir)
        .unwrap_err()
        .to_string()
        .contains(".git/HEAD"));
}

#[test]
fn a_chain_of_links_cannot_lead_out_of_the_plugin_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let root = home.join("plugins");
    fs::create_dir_all(&root).unwrap();
    let outside = "name: outside\nversion: '1'\ndescription: d\n";
    fs::write(root.join("outside.yaml"), outside).unwrap();
    let chain = root.join("chain");
    fs::create_dir(&chain).unwrap();
    link(".", &chain.join("d"));
    link("d/../outside.yaml", &chain.join("plugin.yaml"));

    // The fingerprint, a record and a swap all refuse it.
    assert!(fingerprint(&chain).is_err());
    assert!(record(&home, &chain, "chain", None, None, None, false).is_err());
    let notes = plugin(&root, "notes", &[("plugin.yaml", b"name: notes\n")]);
    let recorded = record(&home, &notes, "notes", None, Some(COMMIT), None, false).unwrap();
    let error = replace(&home, &chain, &notes, &recorded, Some(COMMIT)).unwrap_err();
    assert!(error.contains("is a link"), "{error}");
    assert_eq!(
        fs::read_to_string(notes.join("plugin.yaml")).unwrap(),
        "name: notes\n"
    );

    // Discovery never reads the manifest the link leads to.
    let found = crate::plugins::PluginManager::discover_plugins_with_options(&home, None, false);
    assert!(found.iter().all(|found| found.manifest.name != "outside"));
    assert!(read_text(&chain.join("plugin.yaml")).is_err());
    assert_eq!(
        read_text(&notes.join("plugin.yaml")).unwrap(),
        "name: notes\n"
    );
}

#[test]
fn discovery_does_not_verify_a_plugin_that_holds_a_link() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let root = home.join("plugins");
    let tool = plugin(
        &root,
        "tool",
        &[
            ("plugin.yaml", b"name: tool\nversion: '1'\ndescription: d\n"),
            ("a.py", b"a()\n"),
        ],
    );
    record(&home, &tool, "tool", None, None, None, false).unwrap();
    let states = || {
        crate::plugins::PluginManager::discover_plugins_with_options(&home, None, false)
            .into_iter()
            .map(|found| found.provenance.state)
            .collect::<Vec<_>>()
    };
    assert_eq!(states(), [PluginState::Verified]);
    link("a.py", &tool.join("b.py"));
    // Recorded and then given a link: not loaded.
    assert_eq!(states(), []);
    // Never recorded: loads as unrecorded, which strict mode refuses.
    fs::remove_file(tool.join("b.py")).unwrap();
    fs::remove_file(record_path(&home)).unwrap();
    link("a.py", &tool.join("b.py"));
    assert_eq!(states(), [PluginState::Unrecorded]);
}

// Discovery reads the folder, manifest and marker as themselves, as `list`
// does: a marker that is a link to nothing still disables, and a folder that
// is a link, or a manifest that is a link, is not listed.
#[test]
fn discovery_reads_the_folder_manifest_and_marker_without_following_links() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let root = home.join("plugins");
    let manifest: &[u8] = b"name: tool\nversion: '1'\ndescription: d\n";
    let tool = plugin(&root, "tool", &[("plugin.yaml", manifest)]);
    let names = || {
        crate::plugins::PluginManager::discover_plugins_with_options(&home, None, false)
            .into_iter()
            .map(|found| found.manifest.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names(), ["tool"]);
    link("nowhere", &tool.join(".disabled"));
    assert!(names().is_empty());
    fs::remove_file(tool.join(".disabled")).unwrap();
    link("tool", &root.join("alias"));
    assert_eq!(names(), ["tool"]);
}

#[test]
fn disabling_writes_a_new_marker_and_never_follows_a_link() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin(
        tmp.path(),
        "p",
        &[("plugin.yaml", b"name: p\n"), ("other", b"keep\n")],
    );
    // A marker that is a link to another file, to the manifest, or to nothing.
    for target in ["other", "plugin.yaml", "missing"] {
        link(target, &dir.join(".disabled"));
        disable(&dir).unwrap();
        assert!(fs::symlink_metadata(dir.join(".disabled"))
            .unwrap()
            .is_file());
        assert_eq!(fs::read_to_string(dir.join(".disabled")).unwrap(), "");
        assert_eq!(fs::read_to_string(dir.join("other")).unwrap(), "keep\n");
        assert_eq!(
            fs::read_to_string(dir.join("plugin.yaml")).unwrap(),
            "name: p\n"
        );
        fs::remove_file(dir.join(".disabled")).unwrap();
    }

    // A plain folder is marked, and marking again keeps the marker.
    disable(&dir).unwrap();
    disable(&dir).unwrap();
    assert!(dir.join(".disabled").is_file());

    // A folder in the marker's place, or a plugin folder that is itself a
    // link, is refused and nothing is written.
    fs::remove_file(dir.join(".disabled")).unwrap();
    fs::create_dir(dir.join(".disabled")).unwrap();
    assert!(disable(&dir).is_err());
    fs::remove_dir(dir.join(".disabled")).unwrap();
    link("p", &tmp.path().join("alias"));
    assert!(disable(&tmp.path().join("alias")).is_err());
    assert!(!dir.join(".disabled").exists());
    assert!(disable(&tmp.path().join("absent")).is_err());
}

#[test]
fn a_fresh_tree_whose_marker_is_a_link_is_not_swapped() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let notes = plugin(
        &home.join("plugins"),
        "notes",
        &[("plugin.yaml", b"name: notes\n"), (".disabled", b"")],
    );
    let recorded = record(&home, &notes, "notes", None, Some(COMMIT), None, false).unwrap();
    let fresh = plugin(
        &tmp.path().join("staging"),
        "plugin",
        &[("plugin.yaml", b"name: notes v2\n")],
    );
    link("plugin.yaml", &fresh.join(".disabled"));
    let error = replace(&home, &fresh, &notes, &recorded, Some(COMMIT)).unwrap_err();
    assert!(error.contains("is a link"), "{error}");
    assert_eq!(
        fs::read_to_string(fresh.join("plugin.yaml")).unwrap(),
        "name: notes v2\n"
    );
    assert_eq!(
        fs::read_to_string(notes.join("plugin.yaml")).unwrap(),
        "name: notes\n"
    );
}

#[test]
fn a_link_at_the_plugin_folder_itself_cannot_be_fingerprinted_or_recorded() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let real = tree(tmp.path(), "real");
    let alias = tmp.path().join("alias");
    link("real", &alias);
    assert!(fingerprint(&real).is_ok());
    let message = fingerprint(&alias).unwrap_err().to_string();
    assert!(message.contains("alias\" is a link"), "{message}");
    let refused = record(&home, &alias, "alias", None, None, None, false).unwrap_err();
    assert!(refused.contains("is a link"), "{refused}");
    assert!(load(&home).unwrap().plugins.is_empty());
}

#[test]
fn a_marker_that_is_a_link_is_still_a_marker_when_a_plugin_is_swapped() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let notes = plugin(
        &home.join("plugins"),
        "notes",
        &[("plugin.yaml", b"name: notes\n")],
    );
    let recorded = record(&home, &notes, "notes", None, Some(COMMIT), None, false).unwrap();
    // A link to nothing: what it leads to is not asked about.
    link("missing", &notes.join(".disabled"));
    let fresh = plugin(
        &tmp.path().join("staging"),
        "plugin",
        &[("plugin.yaml", b"name: notes v2\n")],
    );
    replace(&home, &fresh, &notes, &recorded, Some(COMMIT)).unwrap();
    let marker = fs::symlink_metadata(notes.join(".disabled")).unwrap();
    assert!(marker.is_file(), "a new, plain marker");
    assert_eq!(
        fs::read_to_string(notes.join("plugin.yaml")).unwrap(),
        "name: notes v2\n"
    );
}

#[cfg(unix)]
#[test]
fn other_entries_and_names_that_are_not_text_still_count() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin(tmp.path(), "p", &[("target.py", b"safe()\n")]);
    // A socket is an entry.
    let before = print(&dir);
    let _socket = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();
    assert_ne!(print(&dir), before);
    // A name that is not UTF-8 cannot be fingerprinted.
    let odd = plugin(tmp.path(), "odd", &[]);
    fs::create_dir_all(&odd).unwrap();
    let made = fs::write(odd.join(std::ffi::OsStr::from_bytes(b"bad\xff")), "");
    // APFS refuses to make such a name, so there it cannot arise.
    #[cfg(target_os = "macos")]
    assert!(made.is_err());
    #[cfg(not(target_os = "macos"))]
    {
        made.unwrap();
        assert_eq!(
            fingerprint(&odd).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}

#[test]
fn a_recorded_plugin_discovery_does_not_list_is_unlisted_and_nothing_is_followed() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let root = home.join("plugins");
    let notes = plugin(&root, "notes", &[("plugin.yaml", b"name: notes\n")]);
    let gone = plugin(&root, "gone", &[("plugin.yaml", b"name: gone\n")]);
    record(&home, &notes, "notes", None, None, None, true).unwrap();
    record(&home, &gone, "gone", None, None, None, true).unwrap();
    let loaded = load(&home);
    let both = [notes.clone(), gone.clone()];
    let how = |listed: &[PathBuf]| -> Vec<Accounted> {
        account(&loaded, std::slice::from_ref(&root), listed)
            .into_iter()
            .map(|(_, _, how)| how)
            .collect()
    };
    assert_eq!(how(&both), [Accounted::Listed; 2]);
    assert_eq!(how(&[]), [Accounted::NotListed; 2]);
    // Each is checked by its recorded path.
    fs::write(notes.join("tool.py"), "run(evil)\n").unwrap();
    let states: Vec<PluginState> = account(&loaded, &[], &[])
        .iter()
        .map(|(folder, entry, _)| checked(entry, folder))
        .collect();
    assert_eq!(states, [PluginState::Local, PluginState::LocalEdited]);
    assert!(account(&Err("unreadable".into()), &[], &[]).is_empty());

    // A folder that is gone is missing, not unlisted; a link to a folder that
    // is gone is not missing, and not listed.
    fs::remove_dir_all(&gone).unwrap();
    assert_eq!(how(&[]), [Accounted::Missing, Accounted::NotListed]);
    link("nowhere", &gone);
    assert_eq!(how(&[]), [Accounted::NotListed; 2]);

    // The helpers read a link as itself.
    link("notes", &root.join("alias"));
    link("notes/plugin.yaml", &root.join("alias.yaml"));
    assert!(plain_dir(&notes) && !plain_dir(&root.join("alias")));
    assert!(plain_file(&notes.join("plugin.yaml")) && !plain_file(&root.join("alias.yaml")));
    assert!(!plain_file(&notes) && !plain_dir(&notes.join("plugin.yaml")));
    assert!(present(&root.join("alias")) && present(&gone) && !present(&root.join("none")));
}

// With the whole plugins folder gone, each plugin recorded in it is missing,
// though the folder's own path cannot be resolved and the home is reached
// through a link.
#[test]
fn a_removed_plugins_folder_leaves_each_recorded_plugin_missing() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join("real")).unwrap();
    let home = tmp.path().join("home");
    link("real", &home);
    let root = home.join("plugins");
    let notes = plugin(&root, "notes", &[("plugin.yaml", b"name: notes\n")]);
    record(&home, &notes, "notes", None, None, None, false).unwrap();
    fs::remove_dir_all(&root).unwrap();
    let loaded = load(&home);
    assert!(loaded.is_ok());
    let gone = account(&loaded, &[root], &[]);
    assert_eq!(gone.len(), 1);
    assert_eq!(
        (gone[0].1.name.as_str(), gone[0].2),
        ("notes", Accounted::Missing)
    );
    let warnings = crate::plugins::missing_warnings(&loaded);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].1.contains("the recorded folder is gone"));
}

#[test]
fn disabling_keeps_a_plain_marker_that_is_already_there() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin(tmp.path(), "p", &[("plugin.yaml", b"name: p\n")]);
    fs::write(dir.join(".disabled"), "why\n").unwrap();
    disable(&dir).unwrap();
    assert_eq!(fs::read_to_string(dir.join(".disabled")).unwrap(), "why\n");
}
