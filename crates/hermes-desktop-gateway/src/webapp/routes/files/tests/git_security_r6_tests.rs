//! The version probe runs only inside the applied sandbox, after every runtime object pinned and
//! parsed; an overlay mount near the repository, a refused folder, a runtime object or a served
//! path refuses before any read.

use std::path::Path;
use std::time::{Duration, Instant};

use super::super::fs::stat_id;
use super::super::roots::DevIno;

fn later() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

fn id(path: &Path) -> DevIno {
    stat_id(&rustix::fs::stat(path).unwrap())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[test]
fn the_probe_takes_the_flag_or_a_patched_version_and_nothing_else() {
    use super::super::git_sandbox::probe_guard;
    use hermes_core::git::LazyFetchGuard;

    let answers = |flag: Option<bool>, version: Option<(bool, &str)>| {
        let mut calls = Vec::new();
        let guard = probe_guard(|args| {
            calls.push(args.join(" "));
            match args {
                ["--no-lazy-fetch", "version"] => flag.map(|ok| (ok, Vec::new())),
                _ => version.map(|(ok, out)| (ok, out.as_bytes().to_vec())),
            }
        });
        (guard, calls)
    };
    let (guard, calls) = answers(Some(true), None);
    assert_eq!((guard, calls.len()), (Some(LazyFetchGuard::Flag), 1));
    let patched = Some((true, "git version 2.39.1\n"));
    for flag in [Some(false), None] {
        let (guard, calls) = answers(flag, patched);
        assert_eq!(guard, Some(LazyFetchGuard::NoPromisorRemote));
        assert_eq!(calls, ["--no-lazy-fetch version", "version"]);
    }
    let refused = [
        Some((true, "git version 2.39.0\n")),
        Some((false, "git version 2.45.0\n")),
        None,
    ];
    for version in refused {
        assert_eq!(answers(Some(false), version).0, None, "{version:?}");
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::cell::Cell;
    use std::collections::HashSet;
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};

    use hermes_core::git::LazyFetchGuard;
    use rustix::fs::FileType;

    use super::super::super::fs::{open_resolved, stat_id, verify_opened_containment_with};
    use super::super::super::git::{open_repo_with, repo_dir};
    use super::super::super::git_mount::{read_self_mountinfo, MountInfo};
    use super::super::super::git_sandbox::{resolve_git_binary, run_git_capped};
    use super::super::super::git_sandbox_elf::{
        pin_system_path, read_pinned, runtime_files_with, sandbox_ready, sandbox_ready_with,
    };
    use super::super::super::git_sandbox_linux::{
        build_probe_command, check_repo_sandbox_isolation_with, landlock_abi, probe_command,
    };
    use super::super::super::git_validate::reads_during;
    use super::super::super::roots::{resolve, DevIno, Refusal, RefusedEntry};
    use super::super::{at, commit_all, roots, run, tree};
    use super::{id, later};

    fn mount(mount_point: &Path, dev: u64, fstype: &str) -> MountInfo {
        let top = mount_point == Path::new("/");
        MountInfo {
            mount_id: if top { 1 } else { u64::MAX },
            parent_id: if top { 0 } else { 1 },
            dev,
            root: PathBuf::from("/"),
            mount_point: mount_point.to_path_buf(),
            fstype: fstype.into(),
        }
    }

    fn with(mut mounts: Vec<MountInfo>, extra: MountInfo) -> Vec<MountInfo> {
        mounts.push(extra);
        mounts
    }

    /// Runs `git_bin`'s objects through `runtime_files_with`, recording each one read.
    fn runtime_reads(
        git_bin: &Path,
        refused: &[RefusedEntry],
        mounts: Option<&[MountInfo]>,
        mut read: impl FnMut(&OwnedFd) -> Option<Vec<u8>>,
    ) -> (bool, Vec<DevIno>) {
        let mut seen = Vec::new();
        let granted = runtime_files_with(git_bin, refused, &HashSet::new(), mounts, |fd| {
            seen.push(stat_id(&rustix::fs::fstat(fd).unwrap()));
            read(fd)
        });
        (granted.is_some(), seen)
    }

    #[test]
    fn a_refused_loader_cache_refuses_readiness_without_a_probe() {
        let cache = Path::new("/etc/ld.so.cache");
        if !cache.is_file() {
            return;
        }
        let refused = [RefusedEntry::from_existing(cache.to_path_buf())];
        let mounts = read_self_mountinfo();
        let git_bin = resolve_git_binary().unwrap();
        let (granted, _) = runtime_reads(&git_bin, &refused, mounts.as_deref(), read_pinned);
        assert!(!granted);
        let probes = Cell::new(0);
        let ready = sandbox_ready_with(1, &refused, &HashSet::new(), mounts.as_deref(), |_, _| {
            probes.set(probes.get() + 1);
            Some((true, Vec::new()))
        });
        assert!(ready.is_none());
        assert_eq!(probes.get(), 0);
    }

    #[test]
    fn an_unreadable_or_unparsable_runtime_object_refuses_readiness() {
        let git_bin = resolve_git_binary().unwrap();
        assert!(runtime_reads(&git_bin, &[], None, read_pinned).0);
        let git_id = id(&git_bin);
        let junk = |fd: &OwnedFd| {
            let own = stat_id(&rustix::fs::fstat(fd).unwrap()) == git_id;
            if own {
                read_pinned(fd)
            } else {
                Some(b"not an ELF".to_vec())
            }
        };
        assert!(!runtime_reads(&git_bin, &[], None, junk).0);
        assert!(!runtime_reads(&git_bin, &[], None, |_| None).0);
        let t = tree();
        let script = t.outside.join("git");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        assert!(!runtime_reads(&script, &[], None, read_pinned).0);
    }

    #[test]
    fn a_sandbox_that_fails_to_apply_runs_no_git() {
        let t = tree();
        let script = t.outside.join("git");
        let marker = t.outside.join("ran");
        let body = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Not a Landlock ruleset, so `landlock_restrict_self` refuses it in the child.
        let not_a_ruleset = OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        let cmd = probe_command(&script, not_a_ruleset);
        assert!(run_git_capped(cmd, &["version"], later()).is_none());
        assert!(!marker.exists(), "git ran unconfined");
        assert!(build_probe_command(&script, 0, &[], &HashSet::new()).is_none());
        assert!(Command::new(&script).status().unwrap().success());
        assert!(marker.exists());
    }

    #[test]
    fn the_probe_runs_confined_with_no_folder_granted() {
        if landlock_abi() < 1 {
            return;
        }
        let git_bin = resolve_git_binary().unwrap();
        assert!(sandbox_ready(&[], &HashSet::new(), later()).is_some());
        let t = tree();
        let config = t.outside.join("config");
        std::fs::write(&config, "[probe]\n\tsecret = leaked\n").unwrap();
        let args = ["config", "--file", config.to_str().unwrap(), "--list"];
        let free = Command::new(&git_bin).args(args).output().unwrap();
        assert!(String::from_utf8_lossy(&free.stdout).contains("leaked"));
        let cmd = build_probe_command(&git_bin, landlock_abi(), &[], &HashSet::new()).unwrap();
        let confined = run_git_capped(cmd, &args, later());
        assert!(confined.is_none_or(|(_, out)| !String::from_utf8_lossy(&out).contains("leaked")));
    }

    #[test]
    fn an_overlay_near_the_repository_refuses_before_any_read() {
        let t = tree();
        let repo = t.root.join("proj");
        run(&repo, &["init", "-q", "-b", "main"]);
        commit_all(&repo);
        run(&repo, &["worktree", "add", "-q", "../wt"]);
        let r = roots(&t);
        let dev = std::fs::metadata(&t.root).unwrap().dev();
        let plain = vec![mount(Path::new("/"), dev, "ext4")];
        let overlay = |point: PathBuf| with(plain.clone(), mount(&point, dev, "overlay"));
        let cases = [
            ("proj", overlay(repo.join("src"))),
            ("proj", overlay(repo.join(".git/objects"))),
            ("wt", overlay(repo.join(".git/worktrees/wt"))),
            ("proj", overlay(t.hermes.join("sub"))),
        ];
        let readies = Cell::new(0);
        let open = |rel: &str, mounts: &Vec<MountInfo>| {
            let dir = repo_dir(&at(&t, rel), &r, Some(&t.root)).unwrap();
            let ready = |_: &[RefusedEntry], _: &HashSet<DevIno>, _: Instant| {
                readies.set(readies.get() + 1);
                Some(LazyFetchGuard::Flag)
            };
            reads_during(|| {
                open_repo_with(&dir, &r.refused, later(), ready, |_| Some(mounts.clone()))
            })
        };
        for (rel, mounts) in cases {
            let (opened, reads) = open(rel, &mounts);
            assert!(opened.is_none(), "{rel} {:?}", mounts.last());
            assert!(reads.is_empty(), "{rel} {:?}", mounts.last());
        }
        assert_eq!(readies.get(), 0);
        let (opened, reads) = open("wt", &plain);
        assert!(opened.is_some() && !reads.is_empty());
        assert_eq!(readies.get(), 1);
    }

    #[test]
    fn an_overlay_reaching_a_pinned_repository_refuses_git() {
        let t = tree();
        let repo = t.root.join("proj");
        run(&repo, &["init", "-q", "-b", "main"]);
        let r = roots(&t);
        let dir = repo_dir(&at(&t, "proj"), &r, Some(&t.root)).unwrap();
        let dev = std::fs::metadata(&t.root).unwrap().dev();
        let plain = vec![mount(Path::new("/"), dev, "ext4")];
        // Readiness is stubbed so the pinned checks run on runners without Landlock too.
        let ready =
            |_: &[RefusedEntry], _: &HashSet<DevIno>, _: Instant| Some(LazyFetchGuard::Flag);
        let deadline = Instant::now() + Duration::from_secs(60);
        let pinned = open_repo_with(&dir, &r.refused, deadline, ready, |_| Some(plain.clone()))
            .expect("a plain repository opens");
        // Its own device, so only the overlay check, not the refused-alias check, refuses it.
        let nested = with(plain.clone(), mount(&repo.join("src"), dev + 1, "overlay"));
        assert!(pinned
            .verified_dirs_with(&r.refused, &Some(plain.clone()))
            .is_some());
        assert!(pinned
            .verified_dirs_with(&r.refused, &Some(nested.clone()))
            .is_none());
        let isolated = |mounts: &[MountInfo]| {
            check_repo_sandbox_isolation_with(&pinned, &r.refused, Some(mounts)).is_some()
        };
        assert!(isolated(&plain));
        assert!(!isolated(&nested));
        // An ext4 alias of part of a refused folder under the work tree, which the live mount table
        // lacks, is refused by the isolation check's own mount scan.
        let bind = repo.join("bind");
        std::fs::create_dir(&bind).unwrap();
        let alias = MountInfo {
            root: t.hermes.join("sub"),
            ..mount(&bind, dev, "ext4")
        };
        assert!(!isolated(&with(plain, alias)));
    }

    #[test]
    fn an_overlay_reaching_a_runtime_object_refuses_it_unread() {
        let t = tree();
        let refused = [RefusedEntry::from_existing(t.hermes.clone())];
        let git_bin = resolve_git_binary().unwrap();
        let live = read_self_mountinfo().unwrap();
        let bin_dir = git_bin.parent().unwrap();
        let over_bin = with(live.clone(), mount(bin_dir, 0, "overlay"));
        assert!(runtime_reads(&git_bin, &refused, Some(&live), read_pinned).0);
        let (granted, reads) = runtime_reads(&git_bin, &refused, Some(&over_bin), read_pinned);
        assert!(!granted && reads.is_empty());
        let rt = t.outside.join("rt");
        std::fs::create_dir_all(rt.join("sub")).unwrap();
        let none = HashSet::new();
        let pin = |mounts: &[MountInfo]| {
            pin_system_path(&rt, FileType::Directory, &refused, &none, Some(mounts))
        };
        assert!(pin(&live).is_some_and(|fd| fd.is_some()));
        assert!(pin(&with(live.clone(), mount(&rt.join("sub"), 0, "overlay"))).is_none());
    }

    #[test]
    fn an_overlay_reaching_a_served_path_is_refused_before_it_is_read() {
        let t = tree();
        let r = roots(&t);
        let dev = std::fs::metadata(&t.root).unwrap().dev();
        let plain = vec![mount(Path::new("/"), dev, "ext4")];
        let src = t.root.join("proj/src");
        let cases = [
            ("proj", with(plain.clone(), mount(&src, dev, "overlay"))),
            (
                "proj/src/main.rs",
                with(plain.clone(), mount(&src, dev, "overlay")),
            ),
            (
                "proj",
                with(plain.clone(), mount(&t.hermes, dev, "overlay")),
            ),
        ];
        for (rel, mounts) in cases {
            let res = resolve(&at(&t, rel), &r, None).unwrap();
            let opened = open_resolved(&res).unwrap();
            let check = |mounts: Vec<MountInfo>| {
                verify_opened_containment_with(&opened, &res, &Some(mounts))
            };
            assert_eq!(check(plain.clone()), Ok(()), "{rel}");
            assert_eq!(check(mounts), Err(Refusal::Sensitive), "{rel}");
        }
    }
}

#[cfg(target_vendor = "apple")]
mod macos {
    use std::collections::HashSet;
    use std::path::Path;

    use super::super::super::git_sandbox::resolve_git_candidate;
    use super::super::super::git_sandbox_macos::{git_refused, sandbox_ready};
    use super::super::super::roots::RefusedEntry;
    use super::{id, later};

    #[test]
    fn a_refused_git_refuses_the_sandbox_before_any_probe() {
        let (candidate, git_bin) = resolve_git_candidate().unwrap();
        let none = HashSet::new();
        assert!(!git_refused(&candidate, &git_bin, &[], &none));
        let in_tree = HashSet::from([id(&git_bin)]);
        assert!(git_refused(&candidate, &git_bin, &[], &in_tree));
        assert!(sandbox_ready(&[], &in_tree, later()).is_none());
        for refused in [git_bin.clone(), git_bin.parent().unwrap().to_path_buf()] {
            let refused = [RefusedEntry::from_existing(refused)];
            assert!(git_refused(&candidate, &git_bin, &refused, &none));
            assert!(sandbox_ready(&refused, &none, later()).is_none());
        }
        let gone = Path::new("/nonexistent/git");
        assert!(git_refused(gone, gone, &[], &none));
        if Path::new("/usr/bin/sandbox-exec").is_file() {
            assert!(sandbox_ready(&[], &none, later()).is_some());
        }
    }
}
