use std::path::{Path, PathBuf};

use rustix::fs::FileType;

use super::super::git::{open_repo, repo_dir};
use super::super::git_sandbox_linux::{
    allow_runtime_paths_with, allow_system_path, create_ruleset_for_abi,
    create_ruleset_with_access, landlock_abi, ruleset_spec_for_abi, LANDLOCK_HANDLED_FS_V1,
};
use super::super::roots::RefusedEntry;
use super::{at, commit_all, roots, run, tree};

/// The smallest image `elf_deps` parses: an ELF64 header with no program headers, so a stand-in
/// git that loads nothing.
fn minimal_elf() -> [u8; 64] {
    let mut img = [0u8; 64];
    img[..6].copy_from_slice(b"\x7fELF\x02\x01");
    img
}

#[test]
fn linux_landlock_ruleset_handles_invalid_access_libexec_and_worktrees() {
    let t = tree();
    let repo = t.root.join("proj");
    run(&repo, &["init", "-q", "-b", "main"]);
    commit_all(&repo);
    let wt = t.root.join("wt");
    run(
        &repo,
        &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
    );
    let r = roots(&t);
    let dir = repo_dir(&at(&t, "wt"), &r, Some(&t.root)).unwrap();
    let pinned = open_repo(&dir, &r.refused).unwrap();

    // `handled_access_fs = 0` triggers landlock_create_ruleset(-EINVAL) cleanly; test ABI specs.
    assert!(create_ruleset_with_access(Path::new("/usr/bin/git"), &pinned, 0).is_none());
    assert!(ruleset_spec_for_abi(0).is_none());
    assert!(create_ruleset_for_abi(Path::new("/usr/bin/git"), &pinned, 0, &r.refused).is_none());

    let fake_prefix = t.root.join("git_prefix");
    let fake_bin = fake_prefix.join("bin/git");
    std::fs::create_dir_all(fake_prefix.join("bin")).unwrap();
    std::fs::create_dir_all(fake_prefix.join("libexec/git-core")).unwrap();
    std::fs::write(&fake_bin, minimal_elf()).unwrap();
    for abi in 1..=landlock_abi().min(4) {
        assert!(
            create_ruleset_for_abi(&fake_bin, &pinned, abi, &r.refused).is_some(),
            "abi {abi}"
        );
    }
    let nested_refused = [RefusedEntry::from_existing(
        fake_prefix.join("libexec/git-core/secret"),
    )];
    assert!(create_ruleset_for_abi(&fake_bin, &pinned, landlock_abi(), &nested_refused).is_none());
    let ruleset = create_ruleset_with_access(&fake_bin, &pinned, LANDLOCK_HANDLED_FS_V1)
        .expect("landlock v1 available or kernel skipped");
    let file = FileType::RegularFile;
    assert!(allow_system_path(&ruleset, &t.root.join("missing"), file, 1, &r.refused).is_some());
    assert!(allow_system_path(&ruleset, &fake_bin.join("child"), file, 1, &r.refused).is_some());
    assert!(allow_system_path(&ruleset, Path::new("bad\0path"), file, 1, &r.refused).is_none());
    let ancestor_refused = [RefusedEntry::from_existing(fake_prefix.clone())];
    assert!(allow_system_path(&ruleset, &fake_bin, file, 1, &ancestor_refused).is_none());
}

#[test]
fn linux_allow_runtime_paths_covers_errors() {
    let t = tree();
    let repo = t.root.join("proj");
    run(&repo, &["init", "-q", "-b", "main"]);
    commit_all(&repo);
    let r = roots(&t);
    let dir = repo_dir(&at(&t, "proj"), &r, Some(&t.root)).unwrap();
    let pinned = open_repo(&dir, &r.refused).unwrap();
    let fake_bin = t.root.join("git");
    std::fs::write(&fake_bin, minimal_elf()).unwrap();
    let ruleset = create_ruleset_with_access(&fake_bin, &pinned, LANDLOCK_HANDLED_FS_V1)
        .expect("landlock v1");
    let dev_null_fd: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
    let (nul, urand) = (Path::new("/dev/null"), Path::new("/dev/urandom"));
    let bin_refused = [RefusedEntry::from_existing(fake_bin.clone())];
    let cases = [
        (
            &dev_null_fd,
            fake_bin.as_path(),
            &[(PathBuf::from("/etc/passwd"), 1u64)] as &[(PathBuf, u64)],
            nul,
            r.refused.as_slice(),
        ),
        (
            &ruleset,
            Path::new("bad\0git"),
            &[],
            nul,
            r.refused.as_slice(),
        ),
        (
            &ruleset,
            fake_bin.as_path(),
            &[],
            Path::new("bad\0null"),
            r.refused.as_slice(),
        ),
        (
            &ruleset,
            fake_bin.as_path(),
            &[],
            nul,
            bin_refused.as_slice(),
        ),
        // A runtime file that is not a regular file, a git binary that is a directory and a
        // /dev/null that is not a character device are each refused.
        (
            &ruleset,
            fake_bin.as_path(),
            &[(PathBuf::from("/dev/null"), 1)],
            nul,
            &[],
        ),
        (&ruleset, Path::new("/usr"), &[], nul, &[]),
        (&ruleset, fake_bin.as_path(), &[], fake_bin.as_path(), &[]),
    ];
    for (fd, git, sys, dev_null, refused) in cases {
        assert!(allow_runtime_paths_with(fd, git, sys, dev_null, urand, refused).is_none());
    }
}
