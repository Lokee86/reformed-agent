//! Tests for a swap that cannot put the old folder back and one that cannot
//! keep a plugin disabled.

use super::*;

#[test]
fn a_failed_roll_back_says_where_the_old_copy_is() {
    for failing in [3, 4] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let notes = plugin(
            &home.join("plugins"),
            "notes",
            &[("plugin.yaml", b"name: notes\n"), ("mine.txt", b"mine\n")],
        );
        let recorded = record(&home, &notes, "notes", None, None, None, false).unwrap();
        let staging = tmp.path().join("staging");
        let fresh = plugin(&staging, "plugin", &[("plugin.yaml", b"name: notes v2\n")]);
        // The record cannot be written, so the swap is undone: moves 3 and 4.
        let lock = home.join("plugin-provenance.json.lock");
        fs::remove_file(&lock).ok();
        fs::create_dir(&lock).unwrap();
        let calls = std::cell::Cell::new(0);
        let rename = |from: &Path, to: &Path| {
            calls.set(calls.get() + 1);
            if calls.get() == failing {
                Err(io::Error::other("injected"))
            } else {
                fs::rename(from, to)
            }
        };
        let error =
            replace_with(&rename, &home, &fresh, &notes, &recorded, Some(COMMIT)).unwrap_err();
        let old = staging.join("plugin.old");
        assert!(error.starts_with("cannot open"), "{error}");
        assert!(error.contains("injected"), "{error}");
        assert!(
            error.contains(&format!("the old copy is in {}", old.display())),
            "{error}"
        );
        assert_eq!(fs::read_to_string(old.join("mine.txt")).unwrap(), "mine\n");
        // What is left fails `verify`: the fresh tree against the old entry
        // after move 3, no plugin folder after move 4.
        if failing == 3 {
            assert!(!fresh.exists());
            assert_eq!(
                check(&load(&home), &notes, "notes").state,
                PluginState::Changed
            );
        } else {
            assert!(!notes.exists());
        }
    }
}

#[test]
fn a_failed_second_move_puts_the_old_folder_back() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let notes = plugin(
        &home.join("plugins"),
        "notes",
        &[
            (
                "plugin.yaml",
                b"name: notes
",
            ),
            (
                "mine.txt", b"mine
",
            ),
        ],
    );
    let recorded = record(&home, &notes, "notes", None, Some(COMMIT), None, false).unwrap();
    let staging = tmp.path().join("staging");
    let fresh = plugin(
        &staging,
        "plugin",
        &[(
            "plugin.yaml",
            b"name: notes v2
",
        )],
    );
    let calls = std::cell::Cell::new(0);
    // The second move, the fresh tree into place, fails.
    let rename = |from: &Path, to: &Path| {
        calls.set(calls.get() + 1);
        if calls.get() == 2 {
            Err(io::Error::other("injected"))
        } else {
            fs::rename(from, to)
        }
    };
    let error = replace_with(&rename, &home, &fresh, &notes, &recorded, Some(COMMIT)).unwrap_err();
    assert!(error.contains("injected"), "{error}");
    assert!(!error.contains("the old copy is in"), "{error}");
    assert_eq!(
        fs::read_to_string(notes.join("mine.txt")).unwrap(),
        "mine
"
    );
    assert!(fresh.join("plugin.yaml").is_file());
    assert!(!staging.join("plugin.old").exists());
    assert_eq!(
        check(&load(&home), &notes, "notes").state,
        PluginState::Verified
    );
}

#[test]
fn a_plugin_that_cannot_stay_disabled_is_not_swapped() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let notes = plugin(
        &home.join("plugins"),
        "notes",
        &[("plugin.yaml", b"name: notes\n"), (".disabled", b"")],
    );
    let recorded = record(&home, &notes, "notes", None, None, None, false).unwrap();
    // A folder in the fresh tree where the marker goes.
    let fresh = plugin(
        &tmp.path().join("staging"),
        "plugin",
        &[("plugin.yaml", b"name: notes v2\n"), (".disabled/x", b"x")],
    );
    let error = replace(&home, &fresh, &notes, &recorded, Some(COMMIT)).unwrap_err();
    assert!(error.starts_with("cannot disable"), "{error}");
    assert!(notes.join(".disabled").is_file());
    assert_eq!(
        fs::read_to_string(notes.join("plugin.yaml")).unwrap(),
        "name: notes\n"
    );
}
