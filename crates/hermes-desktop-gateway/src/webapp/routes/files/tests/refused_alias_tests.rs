use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use axum::http::StatusCode;

use super::super::data_url;
use super::super::fs::{stat_id, verify_opened_containment, Opened};
use super::super::git::{open_repo, repo_dir};
use super::super::git_validate::{discover_repo_until_with, reads_during};
use super::super::refused_alias::refused_tree_file_ids;
use super::super::roots::{resolve, DevIno, Refusal, RefusedEntry, Roots};
use super::{at, commit_all, roots, run, tree};

fn id(path: &Path) -> DevIno {
    stat_id(&rustix::fs::stat(path).unwrap())
}

fn later() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

fn unidentified(path: PathBuf) -> RefusedEntry {
    RefusedEntry {
        path,
        dev_ino: None,
        case_insensitive: false,
        is_file: false,
    }
}

#[test]
fn a_hard_link_into_a_refused_tree_is_not_read_and_other_links_are() {
    let t = tree();
    let proj = t.root.join("proj");
    std::fs::hard_link(t.hermes.join("auth.json"), proj.join("leak.json")).unwrap();
    std::fs::hard_link(proj.join("src/main.rs"), proj.join("twin.rs")).unwrap();
    let r = roots(&t);
    let read = |rel: &str| data_url(&resolve(&at(&t, rel), &r, None).unwrap(), &[]);
    assert_eq!(read("proj/leak.json").unwrap_err().0, StatusCode::FORBIDDEN);
    assert!(read("proj/twin.rs").unwrap().1.is_some());
}

#[test]
fn a_file_in_a_refused_tree_is_refused_whatever_its_link_count_says() {
    let t = tree();
    let leak = t.root.join("proj/leak.json");
    std::fs::hard_link(t.hermes.join("auth.json"), &leak).unwrap();
    let r = roots(&t);
    for (rel, refused) in [("proj/leak.json", true), ("proj/src/main.rs", false)] {
        let res = resolve(&at(&t, rel), &r, None).unwrap();
        let file = std::fs::File::open(&res.path).unwrap();
        let mut st = rustix::fs::fstat(&file).unwrap();
        st.st_nlink = 1;
        let expected = if refused {
            Err(Refusal::Sensitive)
        } else {
            Ok(())
        };
        let verdict = verify_opened_containment(&Opened::File(file, st), &res);
        assert_eq!(verdict, expected, "{rel}");
    }
}

#[test]
fn git_refuses_to_start_beside_a_hard_link_into_a_refused_tree() {
    let t = tree();
    let repo = t.root.join("proj");
    run(&repo, &["init", "-q", "-b", "main"]);
    commit_all(&repo);
    let r = roots(&t);
    let dir = repo_dir(&at(&t, "proj"), &r, Some(&t.root)).unwrap();
    let pinned = open_repo(&dir, &r.refused).unwrap();
    std::fs::write(repo.join(".git/plain"), "x").unwrap();
    assert!(pinned.snapshot_and_verify(&r.refused, later()).is_some());
    for leak in [repo.join("leak.json"), repo.join(".git/leak")] {
        std::fs::hard_link(t.hermes.join("auth.json"), &leak).unwrap();
        let snapshot = pinned.snapshot_and_verify(&r.refused, later());
        assert!(snapshot.is_none(), "{leak:?}");
        std::fs::remove_file(&leak).unwrap();
    }
}

#[test]
fn discovery_never_reads_metadata_linked_from_a_refused_tree() {
    let t = tree();
    let repo = t.root.join("proj");
    run(&repo, &["init", "-q", "-b", "main"]);
    commit_all(&repo);
    run(&repo, &["worktree", "add", "-q", "../wt"]);
    let r = roots(&t);
    let parked = t.hermes.join("parked");
    let metadata = [
        ("proj", repo.join(".git/config")),
        ("wt", repo.join(".git/worktrees/wt/commondir")),
    ];
    for (rel, meta) in metadata {
        std::fs::rename(&meta, &parked).unwrap();
        std::fs::hard_link(&parked, &meta).unwrap();
        let dir = repo_dir(&at(&t, rel), &r, Some(&t.root)).unwrap();
        let tree_ids = refused_tree_file_ids(&r.refused, later()).unwrap();
        assert!(tree_ids.contains(&id(&meta)), "{rel}");
        let discover = |ids: &HashSet<DevIno>| {
            discover_repo_until_with(&dir, &r.refused, ids, false, later()).is_some()
        };
        // Readable and valid when its identity is not refused, so a refusal is the identity check
        // `read_regular_fd` makes before reading a byte.
        let (found, reads) = reads_during(|| discover(&HashSet::new()));
        assert!(found && reads.contains(&id(&meta)), "{rel}");
        let (found, reads) = reads_during(|| discover(&tree_ids));
        assert!(!found, "{rel}");
        assert!(
            !reads.contains(&id(&meta)),
            "{rel}: linked metadata was read"
        );
        let (opened, reads) = reads_during(|| open_repo(&dir, &r.refused));
        assert!(opened.is_none(), "{rel}");
        assert!(
            !reads.contains(&id(&meta)),
            "{rel}: linked metadata was read"
        );
        std::fs::remove_file(&parked).unwrap();
    }
}

#[test]
fn the_refused_tree_walk_finds_every_file_and_fails_closed() {
    let t = tree();
    let r = roots(&t);
    let sub = t.hermes.join("sub");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("k"), "k").unwrap();
    let ids = refused_tree_file_ids(&r.refused, later()).unwrap();
    let expected = HashSet::from([id(&t.hermes.join("auth.json")), id(&sub.join("k"))]);
    assert_eq!(ids, expected);
    std::fs::hard_link(sub.join("k"), sub.join("k2")).unwrap();
    assert_eq!(refused_tree_file_ids(&r.refused, later()), Some(expected));
    assert_eq!(refused_tree_file_ids(&r.refused, Instant::now()), None);
    let entry = |path: PathBuf| RefusedEntry {
        dev_ino: Some((0, 0)),
        ..unidentified(path)
    };
    for moved in [t.hermes.clone(), t.root.join("gone")] {
        assert_eq!(refused_tree_file_ids(&[entry(moved)], later()), None);
    }
}

#[test]
fn an_expired_deadline_fails_the_walk_even_with_nothing_to_walk() {
    let t = tree();
    let empty = t.root.join("empty");
    std::fs::create_dir(&empty).unwrap();
    let refused = [RefusedEntry::from_existing(empty)];
    assert_eq!(
        refused_tree_file_ids(&refused, later()),
        Some(HashSet::new())
    );
    assert_eq!(refused_tree_file_ids(&refused, Instant::now()), None);
    assert_eq!(refused_tree_file_ids(&[], Instant::now()), None);
}

#[test]
fn a_refused_folder_is_skipped_only_when_absent_or_listed_by_its_target() {
    let t = tree();
    let link = t.root.join("link");
    std::os::unix::fs::symlink(&t.hermes, &link).unwrap();
    let hermes = RefusedEntry::from_existing(t.hermes.clone());
    let walk = |refused: &[RefusedEntry]| refused_tree_file_ids(refused, later());
    assert_eq!(
        walk(&[unidentified(t.root.join("gone"))]),
        Some(HashSet::new())
    );
    let listed = walk(&[unidentified(link.clone()), hermes]);
    assert_eq!(listed.map(|ids| ids.len()), Some(1));
    assert_eq!(walk(&[unidentified(link)]), None);
    assert_eq!(walk(&[unidentified(t.outside.clone())]), None);
}

#[test]
fn an_unreadable_refused_folder_refuses_files_it_may_hold() {
    let t = tree();
    let locked = t.root.join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("inner.txt"), "inner").unwrap();
    std::fs::hard_link(locked.join("inner.txt"), t.root.join("proj/alias.txt")).unwrap();
    let mode = |m| std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o000);
    // Root reads a folder whatever its mode, so the folder is not unreadable there.
    if std::fs::read_dir(&locked).is_err() {
        let r = Roots::new(
            std::slice::from_ref(&t.root),
            &[t.hermes.clone(), locked.clone()],
        );
        assert!(r
            .refused
            .iter()
            .any(|e| e.path == locked && e.dev_ino.is_none()));
        let read = data_url(&resolve(&at(&t, "proj/alias.txt"), &r, None).unwrap(), &[]);
        assert_eq!(read.unwrap_err().0, StatusCode::FORBIDDEN);
    }
    mode(0o755);
}

#[cfg(target_os = "linux")]
mod linux {
    use std::cell::Cell;
    use std::collections::HashSet;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use rustix::fs::FileType;

    use super::super::super::fs::{open_resolved, stat_id, verify_opened_containment_with};
    use super::super::super::git::{open_repo, open_repo_with, repo_dir};
    use super::super::super::git_mount::{read_self_mountinfo, MountInfo};
    use super::super::super::git_sandbox::resolve_git_binary;
    use super::super::super::git_sandbox_elf::{
        pin_system_path, read_pinned, runtime_files, runtime_files_with, sandbox_ready,
        sandbox_ready_with,
    };
    use super::super::super::git_sandbox_linux::{check_repo_sandbox_isolation_with, landlock_abi};
    use super::super::super::git_validate::load_mount_snapshot;
    use super::super::super::roots::{resolve, DevIno, Refusal, RefusedEntry};
    use super::super::{at, roots, run, tree};
    use super::id;

    fn mount(mount_point: &Path, dev: u64, fstype: &str) -> MountInfo {
        let top = mount_point == Path::new("/");
        MountInfo {
            mount_id: if top { 1 } else { 2 },
            parent_id: if top { 0 } else { 1 },
            dev,
            root: PathBuf::from("/"),
            mount_point: mount_point.to_path_buf(),
            fstype: fstype.into(),
        }
    }

    #[test]
    fn a_mount_of_part_of_a_refused_tree_is_refused_on_direct_routes() {
        let t = tree();
        let bind = t.root.join("proj/bind");
        std::fs::create_dir_all(&bind).unwrap();
        std::fs::write(bind.join("f.txt"), "x").unwrap();
        let dev = std::fs::metadata(&t.root).unwrap().dev();
        let base = mount(Path::new("/"), dev, "ext4");
        let alias = MountInfo {
            root: t.hermes.join("sub"),
            ..mount(&bind, dev, "ext4")
        };
        let aliased = vec![base.clone(), alias];
        let r = roots(&t);
        for rel in ["proj/bind", "proj/bind/f.txt"] {
            let res = resolve(&at(&t, rel), &r, None).unwrap();
            let opened = open_resolved(&res).unwrap();
            let check = |mounts: Option<Vec<MountInfo>>| {
                verify_opened_containment_with(&opened, &res, &mounts)
            };
            assert_eq!(
                check(Some(aliased.clone())),
                Err(Refusal::Sensitive),
                "{rel}"
            );
            assert_eq!(check(None), Err(Refusal::Sensitive), "{rel}");
            assert_eq!(check(Some(vec![base.clone()])), Ok(()), "{rel}");
        }
    }

    #[test]
    fn runtime_files_never_read_a_refused_object() {
        let git_bin = resolve_git_binary().unwrap();
        let mounts = read_self_mountinfo();
        let files = runtime_files(&git_bin, &[], None).unwrap();
        let libc = files
            .into_iter()
            .find(|(f, _)| f.file_name().is_some_and(|n| n == "libc.so.6"))
            .unwrap();
        let libc = std::fs::canonicalize(libc.0).unwrap();
        let none = HashSet::new();
        let in_refused_tree = HashSet::from([id(&libc)]);
        let cases = [
            (git_bin.clone(), true, &none),
            (libc.clone(), true, &none),
            (libc.clone(), false, &in_refused_tree),
        ];
        for (target, listed, tree_ids) in cases {
            let refused: Vec<RefusedEntry> = listed
                .then(|| RefusedEntry::from_existing(target.clone()))
                .into_iter()
                .collect();
            let mut read = Vec::new();
            let mounts = mounts.as_deref().filter(|_| listed);
            let granted = runtime_files_with(&git_bin, &refused, tree_ids, mounts, |fd| {
                read.push(stat_id(&rustix::fs::fstat(fd).unwrap()));
                read_pinned(fd)
            });
            assert!(granted.is_none(), "{target:?}");
            assert!(!read.contains(&id(&target)), "{target:?} was read");
        }
        let t = tree();
        let other = [RefusedEntry::from_existing(t.outside.join("secret.txt"))];
        assert!(runtime_files(&git_bin, &other, mounts.as_deref()).is_some());
    }

    #[test]
    fn a_runtime_folder_holding_a_file_of_a_refused_tree_is_not_granted() {
        let t = tree();
        let rt = t.outside.join("rt");
        std::fs::create_dir(&rt).unwrap();
        std::fs::write(rt.join("lib.so"), "lib").unwrap();
        let tree_ids = HashSet::from([id(&rt.join("lib.so"))]);
        let pin = |ids: &HashSet<DevIno>| pin_system_path(&rt, FileType::Directory, &[], ids, None);
        assert!(pin(&tree_ids).is_none());
        assert!(pin(&HashSet::new()).is_some_and(|fd| fd.is_some()));
    }

    #[test]
    fn no_git_starts_unless_the_sandbox_is_ready() {
        let t = tree();
        let repo = t.root.join("proj");
        run(&repo, &["init", "-q", "-b", "main"]);
        let r = roots(&t);
        let dir = repo_dir(&at(&t, "proj"), &r, Some(&t.root)).unwrap();
        let deadline = || Instant::now() + Duration::from_secs(5);
        let probes = Cell::new(0);
        let mounts = read_self_mountinfo();
        let refused_git = [RefusedEntry::from_existing(resolve_git_binary().unwrap())];
        for (abi, refused) in [
            (0, &r.refused[..]),
            (-1, &r.refused[..]),
            (1, &refused_git[..]),
        ] {
            let ready = |rf: &[RefusedEntry], ids: &HashSet<DevIno>, _: Instant| {
                sandbox_ready_with(abi, rf, ids, mounts.as_deref(), |_, _| {
                    probes.set(probes.get() + 1);
                    None
                })
            };
            let opened = open_repo_with(&dir, refused, deadline(), ready, load_mount_snapshot);
            assert!(opened.is_none());
        }
        assert_eq!(probes.get(), 0);
        if landlock_abi() >= 1 {
            let opened = open_repo_with(
                &dir,
                &r.refused,
                deadline(),
                sandbox_ready,
                load_mount_snapshot,
            );
            assert!(opened.is_some());
        }
    }

    #[test]
    fn overlayfs_under_the_repository_or_a_refused_folder_refuses_git() {
        let t = tree();
        let repo = t.root.join("proj");
        run(&repo, &["init", "-q", "-b", "main"]);
        let r = roots(&t);
        let dir = repo_dir(&at(&t, "proj"), &r, Some(&t.root)).unwrap();
        let dev = std::fs::metadata(&t.root).unwrap().dev();
        let root = |fstype| mount(Path::new("/"), dev, fstype);
        let plain = vec![root("ext4")];
        let overlays = [
            vec![root("overlay")],
            vec![root("ext4"), mount(&t.hermes, dev, "overlay")],
        ];
        let probes = Cell::new(0);
        let ready = |mounts: &[MountInfo]| {
            sandbox_ready_with(1, &r.refused, &HashSet::new(), Some(mounts), |_, _| {
                probes.set(probes.get() + 1);
                Some((true, Vec::new()))
            })
            .is_some()
        };
        assert!(overlays.iter().all(|mounts| !ready(mounts.as_slice())));
        assert_eq!(probes.get(), 0);
        if landlock_abi() >= 1 {
            assert!(ready(plain.as_slice()));
        }
        if let Some(pinned) = open_repo(&dir, &r.refused) {
            let isolated = |mounts: &[MountInfo]| {
                check_repo_sandbox_isolation_with(&pinned, &r.refused, Some(mounts)).is_some()
            };
            assert!(isolated(plain.as_slice()));
            assert!(overlays.iter().all(|mounts| !isolated(mounts.as_slice())));
        }
    }
}

#[cfg(target_vendor = "apple")]
#[test]
fn a_refused_path_the_profile_cannot_quote_refuses_the_profile() {
    use super::super::git_sandbox_macos::build_seatbelt_profile;

    let entry = |path: &str| unidentified(PathBuf::from(path));
    let (git, top) = (Path::new("/usr/bin/git"), Path::new("/r"));
    let git_dir = top.join(".git");
    let profile =
        |refused: &[RefusedEntry]| build_seatbelt_profile(git, top, &git_dir, &git_dir, refused);
    let quoted = entry("/opt/homebrew/secret");
    let denied = "(deny file-read* (subpath \"/opt/homebrew/secret\"))";
    assert!(profile(std::slice::from_ref(&quoted)).is_some_and(|p| p.contains(denied)));
    assert!(profile(&[quoted, entry("/opt/homebrew/a\nb")]).is_none());
}
