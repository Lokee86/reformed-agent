//! Aggregate resolution-budget and guard-construction bound tests for `file_safety`.

use super::profile_tests::{install_homes_mock, MockInstallFs};
use super::*;

fn mock_roots() -> (PathBuf, PathBuf) {
    let win = cfg!(windows);
    (
        PathBuf::from(if win { r"C:\root" } else { "/root" }),
        PathBuf::from(if win { r"C:\outside" } else { "/outside" }),
    )
}

#[test]
fn profile_entries_consume_the_shared_probe_budget() {
    let mut budget = ReadChainBudget::new(8, 1);
    assert!(budget.visit_profile_entry().is_ok());
    assert!(budget.visit_profile_entry().is_err());
}

#[test]
fn cached_symlink_hops_still_consume_chain_budget_across_walks() {
    let (root, _) = mock_roots();
    let sym = root.join("loop-link");
    let read_link_calls = std::cell::Cell::new(0usize);
    let mut budget = ChainBudget::new(4, MAX_CHAIN_PROBES);
    let mut read_link = |p: &Path| {
        if p == sym {
            read_link_calls.set(read_link_calls.get() + 1);
            Ok(PathBuf::from("."))
        } else {
            Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no link"))
        }
    };
    let mut canonicalize = |p: &Path| Ok(p.to_path_buf());
    let two_hops = root.join("loop-link").join("loop-link").join("notes.txt");
    let mut walk = |p: PathBuf, b: &mut ChainBudget| {
        resolve_chain_with_budget(p, cfg!(windows), b, &mut read_link, &mut canonicalize).1
    };

    assert!(!walk(two_hops.clone(), &mut budget));
    assert_eq!(budget.hops_left, 2);
    assert_eq!(read_link_calls.get(), 1);

    assert!(!walk(two_hops, &mut budget));
    assert_eq!(budget.hops_left, 0);
    assert_eq!(read_link_calls.get(), 1, "cached hops skip fs::read_link");

    assert!(
        walk(root.join("loop-link").join("notes.txt"), &mut budget),
        "cached hop must still fail closed when hops_left == 0"
    );
}

#[test]
fn repeated_self_dot_symlink_with_shrinking_tails_still_hits_64_hop_limit() {
    let (root, _) = mock_roots();
    let dir = root.join("dir");
    let self_link = dir.join("L");
    let mut path = dir;
    for _ in 0..66 {
        path.push("L");
    }
    let (chain, hit_limit) = resolve_chain_with(
        path,
        cfg!(windows),
        &mut |p| {
            if p == self_link {
                Ok(PathBuf::from("."))
            } else {
                Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no link"))
            }
        },
        &mut |p| Ok(p.to_path_buf()),
    );
    assert!(hit_limit, "66 L components (L -> .) must exceed 64 hops");
    assert_eq!(chain.last(), Some(&self_link));
}

#[test]
fn probes_left_exhaustion_fails_closed_for_links_and_canonical_lookups() {
    let (root, _) = mock_roots();
    let deep = root.join("a").join("b").join("c").join("d");
    let mut link_budget = ChainBudget::new(MAX_SYMLINK_HOPS, 2);
    let (_, hit_link_probe) = resolve_chain_with_budget(
        deep.clone(),
        cfg!(windows),
        &mut link_budget,
        &mut |_| Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no link")),
        &mut |p| Ok(p.to_path_buf()),
    );
    assert!(hit_link_probe);

    let mut canon_budget = ChainBudget::new(MAX_SYMLINK_HOPS, 3);
    let (_, hit_canon_probe) = resolve_chain_with_budget(
        deep,
        cfg!(windows),
        &mut canon_budget,
        &mut |_| Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no link")),
        &mut |p| Ok(p.to_path_buf()),
    );
    assert!(hit_canon_probe);
}

#[test]
fn guard_construction_bounds_profile_entries_and_fails_closed() {
    let fx = fixture();
    let profiles_dir = fx.home.join("profiles");
    let mut entries = Vec::new();
    let mut fs = MockInstallFs::new();
    fs.chains
        .insert(profiles_dir.clone(), (vec![profiles_dir.clone()], false));
    for idx in 0..=MAX_PROFILE_ENTRIES {
        let p = profiles_dir.join(format!("p{idx:03}"));
        fs.chains.insert(p.clone(), (vec![p.clone()], false));
        fs.is_dirs.insert(p.clone(), Ok(true));
        entries.push(Ok((p, Ok(ProfileEntryKind::Dir))));
    }
    fs.dirs.insert(profiles_dir.clone(), Ok(entries));

    let guard = ReadSafetyGuard::for_home_with(&fx.home, cfg!(windows), FOLD_CASE, &mut fs);
    assert_eq!(fs.is_dir_probes.len(), MAX_PROFILE_ENTRIES);
    let err = guard
        .read_block_error(&fx.outside.join("notes.txt"))
        .expect("exceeding MAX_PROFILE_ENTRIES must fail closed");
    assert!(
        err.contains("profiles") && err.contains("incomplete"),
        "{err}"
    );
    assert!(guard.is_resolved_entry_blocked(&fx.outside.join("notes.txt"), false));

    let mut entry_hop_fs = MockInstallFs::new();
    let bad_entry = profiles_dir.join("deep");
    entry_hop_fs
        .chains
        .insert(profiles_dir.clone(), (vec![profiles_dir.clone()], false));
    entry_hop_fs
        .chains
        .insert(bad_entry.clone(), (vec![bad_entry.clone()], true));
    entry_hop_fs.dirs.insert(
        profiles_dir.clone(),
        Ok(vec![Ok((bad_entry.clone(), Ok(ProfileEntryKind::Dir)))]),
    );
    let _hop_guard =
        ReadSafetyGuard::for_home_with(&fx.home, cfg!(windows), FOLD_CASE, &mut entry_hop_fs);
    assert!(entry_hop_fs.is_dir_probes.is_empty());
    assert!(_hop_guard
        .read_block_error(&fx.outside.join("notes.txt"))
        .is_some_and(|e| e.contains("incomplete")));
}

#[test]
fn guard_construction_probe_exhaustion_fails_at_discovery() {
    let fx = fixture();
    let mut parent_fs = MockInstallFs::new();
    let (_, parent_err) = install_homes_with(
        &fx.home,
        cfg!(windows),
        FOLD_CASE,
        &mut ChainBudget::new(MAX_GUARD_HOPS, 0),
        &mut parent_fs,
    );
    assert!(parent_err.is_some_and(|e| e.contains("incomplete")));

    let active = fx.home.join("profiles").join("active");
    let mut home_fs = MockInstallFs::new();
    let (_, home_err) = install_homes_with(
        &active,
        cfg!(windows),
        FOLD_CASE,
        &mut ChainBudget::new(MAX_GUARD_HOPS, 0),
        &mut home_fs,
    );
    assert!(home_err.is_some_and(|e| e.contains("incomplete")));
}

#[test]
fn guard_construction_skips_other_files_and_non_dir_targets() {
    let fx = fixture();
    let profiles_dir = fx.home.join("profiles");
    let file_link = profiles_dir.join("file-link");
    let mut clean_fs = MockInstallFs::new();
    for path in [&profiles_dir, &file_link] {
        clean_fs
            .chains
            .insert(path.clone(), (vec![path.clone()], false));
    }
    clean_fs.dirs.insert(
        profiles_dir.clone(),
        Ok(vec![
            Ok((profiles_dir.join("README.md"), Ok(ProfileEntryKind::Other))),
            Ok((file_link.clone(), Ok(ProfileEntryKind::LinkOrReparse))),
        ]),
    );
    clean_fs.is_dirs.insert(file_link, Ok(false));
    let guard = ReadSafetyGuard::for_home_with(&fx.home, true, true, &mut clean_fs);
    assert_eq!(guard.read_block_error(&fx.outside.join("notes.txt")), None);
}

#[test]
fn guard_construction_fails_closed_on_unsafe_targets() {
    let fx = fixture();
    let profiles_dir = fx.home.join("profiles");
    let unc_link = profiles_dir.join("unc-link");
    let mut fs = MockInstallFs::new();
    fs.chains
        .insert(profiles_dir.clone(), (vec![profiles_dir.clone()], false));
    fs.chains.insert(
        unc_link.clone(),
        (
            vec![unc_link.clone(), PathBuf::from(r"\\attacker\share\evil")],
            false,
        ),
    );
    fs.dirs.insert(
        profiles_dir.clone(),
        Ok(vec![Ok((unc_link, Ok(ProfileEntryKind::LinkOrReparse)))]),
    );
    let guard = ReadSafetyGuard::for_home_with(&fx.home, true, true, &mut fs);
    assert!(guard
        .read_block_error(&fx.outside.join("notes.txt"))
        .is_some_and(|e| e.contains("incomplete") && e.contains("unsafe")));
    assert!(!fs.resolve_probes.iter().any(|p| p.ends_with("auth.json")));

    let mut base_fs = MockInstallFs::new();
    base_fs
        .chains
        .insert(fx.home.clone(), (vec![fx.home.clone()], false));
    let hub_path = home_path(&fx.home, "skills/.hub");
    base_fs.chains.insert(
        hub_path.clone(),
        (
            vec![hub_path, PathBuf::from(r"\\attacker\share\hub")],
            false,
        ),
    );
    let base_guard = ReadSafetyGuard::for_home_with(&fx.home, true, true, &mut base_fs);
    assert!(base_guard
        .read_block_error(&fx.outside.join("notes.txt"))
        .is_some_and(|e| e.contains("incomplete") && e.contains("unsafe")));
    assert!(!base_fs
        .resolve_probes
        .iter()
        .any(|p| p.ends_with("auth.json")));
}

#[test]
fn guard_construction_fails_closed_when_active_profile_home_is_unsafe() {
    let fx = fixture();
    let profiles_dir = fx.home.join("profiles");
    let bad_home = profiles_dir.join("bad-home");
    let mut home_fs = MockInstallFs::new();
    home_fs.chains.insert(
        bad_home.clone(),
        (
            vec![bad_home.clone(), PathBuf::from(r"\\attacker\share\home")],
            false,
        ),
    );
    let home_guard = ReadSafetyGuard::for_home_with(&bad_home, true, true, &mut home_fs);
    assert!(home_guard
        .read_block_error(&fx.outside.join("notes.txt"))
        .is_some_and(|e| e.contains("incomplete") && e.contains("unsafe")));
    assert!(!home_fs
        .resolve_probes
        .iter()
        .any(|p| p.ends_with("auth.json")));
}

struct BudgetChargingInstallFs {
    inner: MockInstallFs,
    hop_costs: std::collections::HashMap<PathBuf, usize>,
    probe_costs: std::collections::HashMap<PathBuf, usize>,
}

impl InstallFs for BudgetChargingInstallFs {
    fn resolve_chain_budgeted(
        &mut self,
        path: &Path,
        windows: bool,
        budget: &mut ChainBudget,
    ) -> (Vec<PathBuf>, bool) {
        let hop_cost = self.hop_costs.get(path).copied().unwrap_or(0);
        if hop_cost > budget.hops_left {
            self.inner.resolve_probes.push(path.to_path_buf());
            budget.hops_left = 0;
            return (vec![path.to_path_buf()], true);
        }
        budget.hops_left -= hop_cost;
        let probe_cost = self.probe_costs.get(path).copied().unwrap_or(0);
        if probe_cost > budget.probes_left {
            self.inner.resolve_probes.push(path.to_path_buf());
            budget.probes_left = 0;
            return (vec![path.to_path_buf()], true);
        }
        budget.probes_left -= probe_cost;
        self.inner.resolve_chain_budgeted(path, windows, budget)
    }

    fn read_dir(&mut self, dir: &Path, limit: usize) -> std::io::Result<Vec<ProfileDirEntry>> {
        self.inner.read_dir(dir, limit)
    }

    fn is_dir(&mut self, path: &Path) -> std::io::Result<bool> {
        self.inner.is_dir(path)
    }
}

fn setup_shared_budget_drain_fs(
    fx: &Fixture,
    target_path: PathBuf,
    drain_probes: bool,
) -> BudgetChargingInstallFs {
    let profiles_dir = fx.home.join("profiles");
    let mut inner = MockInstallFs::new();
    let mut hop_costs = std::collections::HashMap::new();
    let mut probe_costs = std::collections::HashMap::new();
    let mut entries = Vec::new();
    inner
        .chains
        .insert(fx.home.clone(), (vec![fx.home.clone()], false));
    inner
        .chains
        .insert(profiles_dir.clone(), (vec![profiles_dir.clone()], false));
    for i in 0..5 {
        let dir = profiles_dir.join(format!("p{i}"));
        inner.chains.insert(dir.clone(), (vec![dir.clone()], false));
        inner.is_dirs.insert(dir.clone(), Ok(false));
        entries.push(Ok((dir.clone(), Ok(ProfileEntryKind::Dir))));
        if drain_probes {
            probe_costs.insert(dir, (MAX_GUARD_PROBES - 250) / 5);
        } else {
            hop_costs.insert(dir, 50);
        }
    }
    inner.dirs.insert(profiles_dir, Ok(entries));
    if drain_probes {
        probe_costs.insert(target_path, 300);
    } else {
        hop_costs.insert(target_path, 10);
    }
    BudgetChargingInstallFs {
        inner,
        hop_costs,
        probe_costs,
    }
}

#[test]
fn guard_construction_shares_budget_across_protected_bases() {
    for drain_probes in [false, true] {
        for rel in ["skills/.hub", "auth.json"] {
            let fx = fixture();
            let expected_target = home_path(&fx.home, rel);
            let mut fs = setup_shared_budget_drain_fs(&fx, expected_target.clone(), drain_probes);
            let guard = ReadSafetyGuard::for_home_with(&fx.home, cfg!(windows), FOLD_CASE, &mut fs);
            assert_eq!(
                fs.inner.resolve_probes.last(),
                Some(&expected_target),
                "expected exhaustion at {rel} (drain_probes={drain_probes})"
            );
            assert!(
                guard
                    .read_block_error(&fx.outside.join("notes.txt"))
                    .is_some_and(|e| e.contains("incomplete") && e.contains("budget exceeded")),
                "expected shared budget exhaustion on {rel} (drain_probes={drain_probes})"
            );
        }
    }
}

#[test]
fn real_install_fs_allows_exact_max_profile_entries_and_protects_all_64() {
    let fx = fixture();
    let profiles_dir = fx.home.join("profiles");
    std::fs::create_dir_all(&profiles_dir).expect("profiles");
    for i in 0..MAX_PROFILE_ENTRIES {
        let dir = profiles_dir.join(format!("p{i:02}"));
        std::fs::create_dir_all(&dir).expect("profile dir");
        touch(&dir.join("auth.json"));
    }
    let exact = RealInstallFs
        .read_dir(&profiles_dir, MAX_PROFILE_ENTRIES)
        .expect("exact boundary read_dir");
    assert_eq!(exact.len(), MAX_PROFILE_ENTRIES);

    let guard = ReadSafetyGuard::for_home(&fx.home, cfg!(windows), FOLD_CASE);
    assert_eq!(guard.read_block_error(&fx.outside.join("notes.txt")), None);
    for idx in 0..MAX_PROFILE_ENTRIES {
        assert!(guard
            .read_block_error(&profiles_dir.join(format!("p{idx:02}")).join("auth.json"))
            .is_some_and(|e| e.contains("credential store")));
    }
}

#[test]
fn real_install_fs_read_dir_bounds_entries_and_fails_closed() {
    let fx = fixture();
    let profiles_dir = fx.home.join("profiles");
    std::fs::create_dir_all(&profiles_dir).expect("profiles");
    for i in 0..(MAX_PROFILE_ENTRIES + 8) {
        std::fs::create_dir_all(profiles_dir.join(format!("p{i:02}"))).expect("profile dir");
    }
    let limited = RealInstallFs
        .read_dir(&profiles_dir, MAX_PROFILE_ENTRIES)
        .expect("bounded read_dir");
    assert_eq!(limited.len(), MAX_PROFILE_ENTRIES + 1);

    let guard = ReadSafetyGuard::for_home(&fx.home, cfg!(windows), FOLD_CASE);
    assert!(guard
        .read_block_error(&fx.outside.join("notes.txt"))
        .is_some_and(|e| e.contains("profile entry cap exceeded")));
}

#[test]
fn guard_construction_probe_exhaustion_fails_at_scan() {
    let fx = fixture();
    let active = fx.home.join("profiles").join("active");
    let profiles_dir = fx.home.join("profiles");
    let entry_dir = profiles_dir.join("work");
    let setup = |fs: &mut MockInstallFs| {
        for p in [&fx.home, &active, &profiles_dir, &entry_dir] {
            fs.chains.insert(p.clone(), (vec![p.clone()], false));
        }
    };

    let mut read_dir_fs = MockInstallFs::new();
    setup(&mut read_dir_fs);
    let (_, read_dir_err) = install_homes_with(
        &active,
        cfg!(windows),
        FOLD_CASE,
        &mut ChainBudget::new(MAX_GUARD_HOPS, 3),
        &mut read_dir_fs,
    );
    assert!(read_dir_err.is_some_and(|e| e.contains("incomplete")));
    assert!(read_dir_fs.read_dir_probes.is_empty());

    let mut is_dir_fs = MockInstallFs::new();
    setup(&mut is_dir_fs);
    is_dir_fs.dirs.insert(
        profiles_dir.clone(),
        Ok(vec![Ok((entry_dir, Ok(ProfileEntryKind::Dir)))]),
    );
    let (_, is_dir_err) = install_homes_with(
        &active,
        cfg!(windows),
        FOLD_CASE,
        &mut ChainBudget::new(MAX_GUARD_HOPS, 5),
        &mut is_dir_fs,
    );
    assert!(is_dir_err.is_some_and(|e| e.contains("incomplete")));
    assert!(is_dir_fs.is_dir_probes.is_empty());

    let (ok_homes, ok_err) = install_homes_mock(
        &fx.home,
        cfg!(windows),
        FOLD_CASE,
        &mut MockInstallFs::new(),
    );
    assert!(!ok_homes.is_empty() && ok_err.is_none());
}
