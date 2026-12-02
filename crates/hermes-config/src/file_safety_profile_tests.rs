//! Profile home discovery and incomplete-enumeration boundary tests for `file_safety`.

use super::*;

#[test]
fn refuses_the_roots_and_a_siblings_stores_whilst_a_profile_is_active() {
    let fx = fixture();
    let active = fx.home.join("profiles").join("work");
    std::fs::create_dir_all(&active).expect("active profile");
    for relative in [
        "auth.json",
        "profiles/other/auth.json",
        "profiles/other/auth/tokens.json",
    ] {
        let path = touch(&home_path(&fx.home, relative)).to_path_buf();
        let error = check_in(&active, &path);
        assert!(
            error.is_some_and(|e| e.contains("credential store")),
            "{relative}"
        );
    }
    let notes = touch(&fx.home.join("profiles").join("other").join("SOUL.md")).to_path_buf();
    assert_eq!(check_in(&active, &notes), None);
}

#[test]
fn refuses_every_profiles_stores_whilst_the_root_is_active() {
    let fx = fixture();
    for relative in [
        "profiles/work/auth.json",
        "profiles/other/mcp_auth.json",
        "profiles/other/weixin/accounts/fixture.json",
    ] {
        let path = touch(&home_path(&fx.home, relative)).to_path_buf();
        let error = check_in(&fx.home, &path);
        assert!(
            error.is_some_and(|e| e.contains("credential store")),
            "{relative}"
        );
    }
}

#[cfg(unix)]
#[test]
fn refuses_the_roots_and_a_siblings_stores_whilst_the_active_profile_folder_links_elsewhere() {
    let fx = fixture();
    let elsewhere = fx.outside.join("work");
    std::fs::create_dir_all(&elsewhere).expect("profile target");
    std::fs::create_dir_all(fx.home.join("profiles")).expect("profiles");
    let active = fx.home.join("profiles").join("work");
    std::os::unix::fs::symlink(&elsewhere, &active).expect("symlink");
    for relative in [
        "auth.json",
        "profiles/other/auth/tokens.json",
        "profiles/other/auth.json",
    ] {
        let path = touch(&home_path(&fx.home, relative)).to_path_buf();
        let error = check_in(&active, &path);
        assert!(
            error.is_some_and(|e| e.contains("credential store")),
            "{relative}"
        );
    }
}

#[test]
fn refuses_the_roots_and_a_siblings_stores_whilst_the_home_is_spelt_through_a_dot_dot() {
    let fx = fixture();
    let work = fx.home.join("profiles").join("work");
    std::fs::create_dir_all(&work).expect("work profile");
    std::fs::create_dir_all(fx.home.join("profiles").join("other")).expect("other profile");
    let spelt = work.join("..").join("other");
    for relative in [
        "auth.json",
        "profiles/work/auth.json",
        "profiles/other/auth.json",
    ] {
        let path = touch(&home_path(&fx.home, relative)).to_path_buf();
        let error = check_in(&spelt, &path);
        assert!(
            error.is_some_and(|e| e.contains("credential store")),
            "{relative}"
        );
    }
    let notes = touch(&fx.home.join("profiles").join("other").join("SOUL.md")).to_path_buf();
    assert_eq!(check_in(&spelt, &notes), None);
}

#[test]
fn refuses_every_credential_name_in_each_home_whilst_a_profile_is_active() {
    let fx = fixture();
    let active = fx.home.join("profiles").join("work");
    std::fs::create_dir_all(&active).expect("active profile");
    let homes = [&active, &fx.home, &fx.home.join("profiles").join("other")];
    let files = CREDENTIAL_FILES
        .iter()
        .map(|name| (*name, name.to_string()));
    let trees = CREDENTIAL_DIRS
        .iter()
        .map(|name| (*name, format!("{name}/tokens.json")));
    for (name, relative) in files.chain(trees) {
        for home in homes {
            let path = touch(&home_path(home, &relative)).to_path_buf();
            let error = check_in(&active, &path);
            assert!(
                error.is_some_and(|e| e.contains("credential store")),
                "{name} in {}",
                home.display()
            );
        }
    }
}

#[test]
fn install_homes_folds_profiles_directory_name_only_when_case_insensitive() {
    let fx = fixture();
    let root = fx.outside.join("root");
    let active = root.join("Profiles").join("work");
    std::fs::create_dir_all(&active).expect("Profiles/work");
    let root_auth = touch(&root.join("auth.json")).to_path_buf();

    let folded = read_block_error_in(&root_auth, &active, false, true);
    assert!(
        folded.is_some_and(|e| e.contains("credential store")),
        "Profiles must fold when fold_case is true"
    );
    assert_eq!(read_block_error_in(&root_auth, &active, false, false), None);
}

pub(super) struct MockInstallFs {
    pub(super) chains: std::collections::HashMap<PathBuf, (Vec<PathBuf>, bool)>,
    pub(super) dirs: std::collections::HashMap<PathBuf, std::io::Result<Vec<ProfileDirEntry>>>,
    pub(super) is_dirs: std::collections::HashMap<PathBuf, std::io::Result<bool>>,
    pub(super) resolve_probes: Vec<PathBuf>,
    pub(super) read_dir_probes: Vec<PathBuf>,
    pub(super) is_dir_probes: Vec<PathBuf>,
}

impl MockInstallFs {
    pub(super) fn new() -> Self {
        Self {
            chains: std::collections::HashMap::new(),
            dirs: std::collections::HashMap::new(),
            is_dirs: std::collections::HashMap::new(),
            resolve_probes: Vec::new(),
            read_dir_probes: Vec::new(),
            is_dir_probes: Vec::new(),
        }
    }
}

impl InstallFs for MockInstallFs {
    fn resolve_chain_budgeted(
        &mut self,
        path: &Path,
        windows: bool,
        budget: &mut ChainBudget,
    ) -> (Vec<PathBuf>, bool) {
        self.resolve_probes.push(path.to_path_buf());
        if !budget.take_probe() {
            return (vec![path.to_path_buf()], true);
        }
        self.chains.get(path).cloned().unwrap_or_else(|| {
            resolve_path_chain_budgeted_with(path, windows, budget, &mut RealChainFs)
        })
    }

    fn read_dir(&mut self, dir: &Path, limit: usize) -> std::io::Result<Vec<ProfileDirEntry>> {
        self.read_dir_probes.push(dir.to_path_buf());
        match self.dirs.remove(dir) {
            Some(Ok(entries)) => Ok(entries.into_iter().take(limit.saturating_add(1)).collect()),
            Some(Err(err)) => Err(err),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "not mocked",
            )),
        }
    }

    fn is_dir(&mut self, path: &Path) -> std::io::Result<bool> {
        self.is_dir_probes.push(path.to_path_buf());
        match self.is_dirs.remove(path) {
            Some(Ok(v)) => Ok(v),
            Some(Err(err)) => Err(err),
            None => Ok(false),
        }
    }
}

pub(super) fn install_homes_mock(
    home: &Path,
    windows: bool,
    fold_case: bool,
    fs: &mut dyn InstallFs,
) -> (Vec<PathBuf>, Option<String>) {
    let mut budget = ChainBudget::new(MAX_GUARD_HOPS, MAX_GUARD_PROBES);
    install_homes_with(home, windows, fold_case, &mut budget, fs)
}

#[test]
fn install_homes_returns_remote_unc_home_without_probing() {
    let unc_home = Path::new(r"\\attacker\share\.hermes");
    let mut mock_unc_home = MockInstallFs::new();
    let (homes, incomplete) = install_homes_mock(unc_home, true, true, &mut mock_unc_home);
    assert!(homes.is_empty());
    assert!(incomplete.is_some_and(|e| e.contains("incomplete") && e.contains("unsafe")));
    assert!(mock_unc_home.resolve_probes.is_empty());
}

#[test]
fn guard_fails_closed_on_remote_unc_home_without_probing() {
    let unc_home = Path::new(r"\\attacker\share\.hermes");
    let mut mock_unc_home = MockInstallFs::new();
    let unc_guard = ReadSafetyGuard::for_home_with(unc_home, true, true, &mut mock_unc_home);
    assert!(mock_unc_home.resolve_probes.is_empty());
    assert!(mock_unc_home.read_dir_probes.is_empty());
    assert!(mock_unc_home.is_dir_probes.is_empty());
    assert!(unc_guard
        .read_block_error(Path::new(r"\\attacker\share\.hermes\auth.json"))
        .is_some());
    assert!(unc_guard
        .read_block_error(Path::new(r"C:\safe\notes.txt"))
        .is_some_and(|e| e.contains("incomplete") && e.contains("unsafe")));
    assert!(unc_guard.is_resolved_entry_blocked(Path::new(r"C:\safe\notes.txt"), false));
}

#[test]
fn install_homes_skips_remote_unc_and_hop_limited_profiles_without_probing() {
    let fx = fixture();
    let profiles_dir = fx.home.join("profiles");
    let mut mock_unc_profiles = MockInstallFs::new();
    mock_unc_profiles.chains.insert(
        profiles_dir.clone(),
        (
            vec![
                profiles_dir.clone(),
                PathBuf::from(r"\\attacker\share\profiles"),
            ],
            false,
        ),
    );
    let unc_profiles_guard =
        ReadSafetyGuard::for_home_with(&fx.home, true, true, &mut mock_unc_profiles);
    assert!(mock_unc_profiles.read_dir_probes.is_empty());
    assert!(mock_unc_profiles.is_dir_probes.is_empty());
    assert!(unc_profiles_guard
        .read_block_error(&fx.outside.join("notes.txt"))
        .is_some_and(|e| e.contains("incomplete") && e.contains("unsafe")));
    assert!(!mock_unc_profiles
        .resolve_probes
        .iter()
        .any(|p| p.ends_with("auth.json")));

    let mut mock_hop_profiles = MockInstallFs::new();
    mock_hop_profiles
        .chains
        .insert(profiles_dir.clone(), (vec![profiles_dir.clone()], true));
    let hop_guard =
        ReadSafetyGuard::for_home_with(&fx.home, cfg!(windows), FOLD_CASE, &mut mock_hop_profiles);
    assert!(
        mock_hop_profiles.read_dir_probes.is_empty() && mock_hop_profiles.is_dir_probes.is_empty()
    );
    assert!(hop_guard.is_resolved_entry_blocked(&profiles_dir.join("work/auth.json"), false));
    assert!(hop_guard
        .read_block_error(&fx.outside.join("notes.txt"))
        .is_some_and(|e| e.contains("profiles") && e.contains("incomplete")));
}

fn assert_incomplete_profiles_fail_closed(
    home: &Path,
    profiles: &Path,
    child_entry: &Path,
    dir_result: std::io::Result<Vec<ProfileDirEntry>>,
) {
    let is_dir_err = dir_result.as_ref().is_ok_and(|entries| {
        entries.len() == 1 && entries[0].as_ref().is_ok_and(|(_, k)| k.is_ok())
    });
    let mut fs = MockInstallFs::new();
    fs.chains.insert(
        profiles.to_path_buf(),
        (vec![profiles.to_path_buf()], false),
    );
    fs.dirs.insert(profiles.to_path_buf(), dir_result);
    if is_dir_err {
        fs.chains.insert(
            child_entry.to_path_buf(),
            (vec![child_entry.to_path_buf()], false),
        );
        fs.is_dirs.insert(
            child_entry.to_path_buf(),
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "stat err",
            )),
        );
    }
    let guard = ReadSafetyGuard::for_home_with(home, cfg!(windows), FOLD_CASE, &mut fs);
    for probe in [
        home_path(profiles, "sibling/auth.json"),
        home_path(profiles, "sibling/notes.txt"),
        home.join("..").join("outside").join("public.txt"),
    ] {
        let err = guard
            .read_block_error(&probe)
            .expect("incomplete enumeration must fail closed for all paths");
        assert!(
            err.contains("profiles") && err.contains("incomplete"),
            "{err}"
        );
        assert!(guard.is_resolved_entry_blocked(&probe, false));
    }
}

#[test]
fn unreadable_profile_errors_fail_closed_deterministically() {
    let fx = fixture();
    let profiles = fx.home.join("profiles");
    let child_entry = profiles.join("child");
    let denied = || std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
    let cases = [
        Err(denied()),
        Ok(vec![Err(denied())]),
        Ok(vec![Ok((child_entry.clone(), Err(denied())))]),
        Ok(vec![Ok((child_entry.clone(), Ok(ProfileEntryKind::Dir)))]),
    ];
    for dir_result in cases {
        assert_incomplete_profiles_fail_closed(&fx.home, &profiles, &child_entry, dir_result);
    }

    let mut benign_fs = MockInstallFs::new();
    benign_fs
        .chains
        .insert(profiles.clone(), (vec![profiles.clone()], false));
    let gone = std::io::Error::new(std::io::ErrorKind::NotFound, "gone");
    benign_fs.dirs.insert(
        profiles.clone(),
        Ok(vec![Ok((child_entry.clone(), Err(gone)))]),
    );
    let benign_guard =
        ReadSafetyGuard::for_home_with(&fx.home, cfg!(windows), FOLD_CASE, &mut benign_fs);
    assert_eq!(
        benign_guard.read_block_error(&fx.outside.join("notes.txt")),
        None
    );

    let mut not_dir_fs = MockInstallFs::new();
    not_dir_fs
        .chains
        .insert(profiles.clone(), (vec![profiles.clone()], false));
    not_dir_fs.dirs.insert(
        profiles.clone(),
        Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "regular file",
        )),
    );
    let not_dir_guard =
        ReadSafetyGuard::for_home_with(&fx.home, cfg!(windows), FOLD_CASE, &mut not_dir_fs);
    assert_eq!(
        not_dir_guard.read_block_error(&profiles.join("sibling").join("auth.json")),
        None
    );
}

fn mock_short_profiles_fs() -> MockInstallFs {
    let short_profiles = PathBuf::from(r"C:\install\PROFIL~1");
    let profiles = PathBuf::from(r"C:\install\profiles");
    let home = PathBuf::from(r"C:\install\PROFIL~1\work");
    let ext_work = PathBuf::from(r"D:\ext\work");
    let other = PathBuf::from(r"C:\install\profiles\other");
    let mut fs = MockInstallFs::new();
    fs.chains.insert(
        short_profiles.clone(),
        (vec![short_profiles, profiles.clone()], false),
    );
    fs.chains
        .insert(home.clone(), (vec![home, ext_work], false));
    fs.chains.insert(
        PathBuf::from(r"C:\install"),
        (vec![PathBuf::from(r"C:\install")], false),
    );
    fs.chains
        .insert(profiles.clone(), (vec![profiles.clone()], false));
    fs.chains
        .insert(other.clone(), (vec![other.clone()], false));
    fs.dirs.insert(
        profiles,
        Ok(vec![Ok((other.clone(), Ok(ProfileEntryKind::Dir)))]),
    );
    fs.is_dirs.insert(other, Ok(true));
    fs
}

#[test]
fn install_homes_discovers_windows_short_profile_root_keeping_symlink_leaf_provenance() {
    let hermes_home = Path::new(r"C:\install\PROFIL~1\work");
    let mut fs = mock_short_profiles_fs();
    let (homes, incomplete) = install_homes_mock(hermes_home, true, true, &mut fs);
    assert_eq!(incomplete, None);
    assert!(homes.contains(&PathBuf::from(r"C:\install")));
    assert!(homes.contains(&PathBuf::from(r"D:\ext\work")));
    assert!(homes.contains(&PathBuf::from(r"C:\install\profiles\other")));
    assert!(fs
        .resolve_probes
        .contains(&PathBuf::from(r"C:\install\PROFIL~1")));

    let mut guard_fs = mock_short_profiles_fs();
    let guard = ReadSafetyGuard::for_home_with(hermes_home, true, true, &mut guard_fs);
    for denied in [
        r"C:\install\auth.json",
        r"D:\ext\work\AUTH.JSON",
        r"C:\install\profiles\other\mcp_auth.json",
    ] {
        assert!(
            guard
                .read_block_error(Path::new(denied))
                .is_some_and(|e| e.contains("credential store")),
            "{denied}"
        );
    }
    assert_eq!(
        guard.read_block_error(Path::new(r"C:\install\profiles\other\README.md")),
        None
    );

    let mut sensitive_fs = MockInstallFs::new();
    let short = PathBuf::from("/install/PROFIL~1");
    sensitive_fs.chains.insert(
        short.clone(),
        (vec![short, PathBuf::from("/install/Profiles")], false),
    );
    let (case_homes, _) = install_homes_mock(
        Path::new("/install/PROFIL~1/work"),
        false,
        false,
        &mut sensitive_fs,
    );
    assert!(!case_homes.contains(&PathBuf::from("/install")));
}

#[test]
fn install_homes_handles_drive_root_leading_slash_and_unc_parent_hops() {
    let mut drive_fs = MockInstallFs::new();
    let drive_short = PathBuf::from(r"C:\PROFIL~1");
    drive_fs.chains.insert(
        drive_short.clone(),
        (vec![drive_short, PathBuf::from(r"C:\profiles")], false),
    );
    let (drive_homes, _) =
        install_homes_mock(Path::new(r"C:\PROFIL~1\work"), true, true, &mut drive_fs);
    assert!(drive_homes.contains(&PathBuf::from("C:\\")));

    assert_eq!(
        profiles::split_parent_and_name(Path::new(r"\work"), true),
        Some((PathBuf::from("\\"), "work".to_string()))
    );
    assert_eq!(profiles::split_parent_and_name(Path::new("/"), false), None);
    let root_path = PathBuf::from(if cfg!(windows) { "C:\\" } else { "/" });
    let mut root_fs = MockInstallFs::new();
    let (root_homes, _) =
        install_homes_mock(&root_path, cfg!(windows), cfg!(windows), &mut root_fs);
    assert!(root_homes.contains(&root_path));

    let mut unc_hop_fs = MockInstallFs::new();
    let unc_short = PathBuf::from(r"C:\install\LINK~1");
    unc_hop_fs.chains.insert(
        unc_short.clone(),
        (
            vec![unc_short, PathBuf::from(r"\\attacker\share\profiles")],
            false,
        ),
    );
    let (unc_homes, _) = install_homes_mock(
        Path::new(r"C:\install\LINK~1\work"),
        true,
        true,
        &mut unc_hop_fs,
    );
    assert!(!unc_homes.contains(&PathBuf::from(r"\\attacker\share")));
}

#[test]
fn install_homes_handles_root_parent_without_profiles_match() {
    let mut fs = MockInstallFs::new();
    let drive_root = PathBuf::from("C:\\");
    let work = PathBuf::from(r"C:\work");
    fs.chains
        .insert(drive_root.clone(), (vec![drive_root], false));
    fs.chains.insert(work.clone(), (vec![work.clone()], false));
    let (homes, incomplete) = install_homes_mock(&work, true, true, &mut fs);
    assert_eq!(incomplete, None);
    assert!(homes.contains(&work));
    assert!(!homes.contains(&PathBuf::from(r"C:\profiles\other")));
}
