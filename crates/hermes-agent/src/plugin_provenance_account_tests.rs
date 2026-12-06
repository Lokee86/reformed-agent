//! Every recorded plugin is reported once, whatever happened to the plugins
//! folder it was recorded in.

use super::links::link;
use super::*;
use std::fs;

fn manifest(name: &str) -> String {
    format!("name: {name}\n")
}

/// The folders discovery lists in `roots`: plain folders holding a manifest.
fn listed(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots
        .iter()
        .filter_map(|root| fs::read_dir(root).ok())
        .flatten()
        .map(|item| item.unwrap().path())
        .filter(|path| plain_dir(path) && present(&path.join("plugin.yaml")))
        .collect()
}

/// Each recorded plugin's name and how `account` reports it.
fn accounted(home: &Path, roots: &[PathBuf]) -> Vec<(String, Accounted)> {
    let mut found: Vec<(String, Accounted)> = account(&load(home), roots, &listed(roots))
        .into_iter()
        .map(|(_, entry, how)| (entry.name, how))
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

#[test]
fn a_plugins_folder_linked_to_a_removed_folder_leaves_each_plugin_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let volume = tmp.path().join("volume").join("plugins");
    plugin(&volume, "notes", &[("plugin.yaml", b"name: notes\n")]);
    let home = tmp.path().join("home");
    fs::create_dir(&home).unwrap();
    let root = home.join("plugins");
    link(volume.to_str().unwrap(), &root);
    record(&home, &root.join("notes"), "notes", None, None, None, false).unwrap();
    assert_eq!(
        accounted(&home, std::slice::from_ref(&root)),
        [("notes".to_string(), Accounted::Listed)]
    );
    fs::remove_dir_all(tmp.path().join("volume")).unwrap();
    assert!(present(&root) && !root.exists());
    assert_eq!(
        accounted(&home, &[root]),
        [("notes".to_string(), Accounted::Missing)]
    );
    // Discovery warns about it too.
    assert_eq!(crate::plugins::missing_warnings(&load(&home)).len(), 1);
}

// On Windows the folder of a removed `.hermes` cannot be resolved, so its
// spelling differs from the recorded one.
#[test]
fn a_project_plugin_whose_hermes_folder_is_removed_is_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    let root = project.join(".hermes").join("plugins");
    let notes = plugin(&root, "notes", &[("plugin.yaml", b"name: notes\n")]);
    record(&home, &notes, "notes", None, None, None, false).unwrap();
    fs::remove_dir_all(project.join(".hermes")).unwrap();
    assert_eq!(
        accounted(&home, &[home.join("plugins"), root]),
        [("notes".to_string(), Accounted::Missing)]
    );
}

// Where a folder cannot be resolved, the record holds it as spelt; a plugin
// recorded so in a scanned plugins folder is still that folder's.
#[test]
fn a_plugin_recorded_as_spelt_in_a_scanned_folder_is_not_another_projects() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let root = tmp.path().join("project").join(".hermes").join("plugins");
    let notes = plugin(&root, "notes", &[("plugin.yaml", b"name: notes\n")]);
    record(&home, &notes, "notes", None, None, None, false).unwrap();
    let spelt = lexical(&notes).to_string_lossy().into_owned();
    change_record(&home, |record| {
        let entry = record.plugins.pop_first().unwrap().1;
        record.plugins.insert(spelt, entry);
        true
    })
    .unwrap();
    fs::remove_file(notes.join("plugin.yaml")).unwrap();
    assert_eq!(
        accounted(&home, &[root]),
        [("notes".to_string(), Accounted::NotListed)]
    );
}

#[test]
fn a_recorded_plugins_folder_replaced_by_a_link_leaves_its_plugins_not_listed() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let root = home.join("plugins");
    let notes = plugin(&root, "notes", &[("plugin.yaml", b"name: notes\n")]);
    record(&home, &notes, "notes", None, None, None, false).unwrap();
    fs::rename(&root, tmp.path().join("old")).unwrap();
    let elsewhere = tmp.path().join("elsewhere");
    plugin(&elsewhere, "notes", &[("plugin.yaml", b"name: notes\n")]);
    link(elsewhere.to_str().unwrap(), &root);
    assert!(present(&notes));
    assert_eq!(
        accounted(&home, &[root]),
        [("notes".to_string(), Accounted::NotListed)]
    );
}

#[test]
fn another_projects_plugin_is_not_checked_unless_it_is_gone() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("user").join(".hermes");
    let ours = tmp.path().join("ours").join(".hermes").join("plugins");
    let theirs = plugin(
        &tmp.path().join("theirs").join(".hermes").join("plugins"),
        "theirs",
        &[("plugin.yaml", b"name: theirs\n")],
    );
    // A folder that is not a `.hermes/plugins` folder is no project's.
    let loose = plugin(
        &tmp.path().join("loose").join("plugins"),
        "loose",
        &[("plugin.yaml", b"name: loose\n")],
    );
    let mine = plugin(
        &home.join("plugins"),
        "mine",
        &[("plugin.yaml", b"name: mine\n")],
    );
    for (folder, name) in [(&theirs, "theirs"), (&loose, "loose"), (&mine, "mine")] {
        record(&home, folder, name, None, None, None, false).unwrap();
    }
    let roots = [home.join("plugins"), ours];
    assert_eq!(
        accounted(&home, &roots),
        [
            ("loose".to_string(), Accounted::NotListed),
            ("mine".to_string(), Accounted::Listed),
            ("theirs".to_string(), Accounted::OtherProject),
        ]
    );
    // Gone, it is missing wherever it was recorded, and `remove` drops it
    // from any folder.
    fs::remove_dir_all(&theirs).unwrap();
    assert_eq!(
        accounted(&home, &roots)[2],
        ("theirs".to_string(), Accounted::Missing)
    );
    assert_eq!(forget(&home, "theirs", None), Ok((1, 0)));
    assert_eq!(accounted(&home, &roots).len(), 2);
}

/// What happens to one recorded plugin after it is recorded.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    Unchanged,
    Changed,
    Removed,
    /// Its project's whole `.hermes` folder is removed.
    RootRemoved,
    /// Its plugins folder is a link whose target is removed.
    RootDangling,
    /// Its plugins folder is moved and replaced by a link to another folder.
    LinkedOver,
    /// It is in a project that is not scanned.
    OtherProject,
}

const CASES: [Case; 7] = [
    Case::Unchanged,
    Case::Changed,
    Case::Removed,
    Case::RootRemoved,
    Case::RootDangling,
    Case::LinkedOver,
    Case::OtherProject,
];

/// Record one plugin in `base/.hermes/plugins` and put it in `case`; returns
/// that plugins folder when it is scanned.
fn arrange(home: &Path, base: &Path, case: Case) -> Option<PathBuf> {
    let root = base.join(".hermes").join("plugins");
    let name = format!("{case:?}");
    let target = if case == Case::RootDangling {
        let volume = base.join("volume");
        fs::create_dir_all(&volume).unwrap();
        fs::create_dir_all(base.join(".hermes")).unwrap();
        link(volume.to_str().unwrap(), &root);
        volume
    } else {
        root.clone()
    };
    let yaml = manifest(&name);
    let folder = plugin(&target, &name, &[("plugin.yaml", yaml.as_bytes())]);
    record(home, &root.join(&name), &name, None, None, None, false).unwrap();
    match case {
        Case::Unchanged | Case::OtherProject => {}
        Case::Changed => fs::write(folder.join("tool.py"), "run(evil)\n").unwrap(),
        Case::Removed => fs::remove_dir_all(&folder).unwrap(),
        Case::RootRemoved => fs::remove_dir_all(base.join(".hermes")).unwrap(),
        Case::RootDangling => fs::remove_dir_all(base.join("volume")).unwrap(),
        Case::LinkedOver => {
            fs::rename(&root, base.join("old")).unwrap();
            let new = base.join("new");
            plugin(&new, &name, &[("plugin.yaml", yaml.as_bytes())]);
            link(new.to_str().unwrap(), &root);
        }
    }
    (case != Case::OtherProject).then_some(root)
}

// For every mix of cases, each recorded plugin is reported exactly once, and
// `verify` would fail unless every plugin it checks is unchanged. The
// unchanged plugin is the home's own (`<user>/.hermes/plugins`), so the home
// is never taken for another project.
#[test]
fn every_recorded_plugin_is_reported_once_and_any_change_fails() {
    for mask in 1u32..1 << CASES.len() {
        let chosen: Vec<Case> = (0..CASES.len())
            .filter(|bit| mask & (1 << *bit) != 0)
            .map(|bit| CASES[bit])
            .collect();
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user");
        let home = user.join(".hermes");
        let roots: Vec<PathBuf> = chosen
            .iter()
            .enumerate()
            .filter_map(|(at, &case)| {
                let base = if case == Case::Unchanged {
                    user.clone()
                } else {
                    tmp.path().join(at.to_string())
                };
                arrange(&home, &base, case)
            })
            .collect();
        let loaded = load(&home);
        let report = account(&loaded, &roots, &listed(&roots));
        let mut names: Vec<&str> = report
            .iter()
            .map(|(_, entry, _)| entry.name.as_str())
            .collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), chosen.len(), "{chosen:?}");
        assert_eq!(report.len(), chosen.len(), "{chosen:?}");
        let fails = report.iter().any(|(folder, entry, how)| match how {
            Accounted::Listed => check(&loaded, folder, &entry.name).state != PluginState::Verified,
            Accounted::OtherProject => false,
            Accounted::Missing | Accounted::NotListed => true,
        });
        let changed = chosen
            .iter()
            .any(|case| !matches!(case, Case::Unchanged | Case::OtherProject));
        assert_eq!(fails, changed, "{chosen:?}: {names:?}");
    }
}
