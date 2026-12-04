use super::super::super::git::open_repo;
use super::super::super::git_mount::{
    mount_overlaps_refused, parse_mountinfo, read_self_mountinfo, MountInfo,
};
use super::super::super::git_sandbox_linux::{
    allow_system_path_with, check_repo_sandbox_isolation_with, create_ruleset_for_abi, landlock_abi,
};
use super::super::super::roots::RefusedEntry;
use super::super::{at, repo_dir, roots, tree};
use super::init_repo;
use std::path::PathBuf;

#[test]
fn parse_mountinfo_unescapes_fields_and_rejects_malformed_lines() {
    let raw = b"10 1 8:16 / / rw - ext4 /dev/sda rw\n\
        11 10 8:17 /sub\\040a\\011b\\012c\\134d /mnt/pt\\040x rw - ext4 /dev/sdb rw\n\
        12 10 0:30 /p /mnt/pt\\040x rw - tmpfs none rw\n\
        13 10 0:31 / /run rw,nosuid shared:5 master:2 - tmpfs  rw,mode=755\n";
    let mounts = parse_mountinfo(raw).unwrap();
    assert_eq!(mounts.len(), 4);
    assert_eq!(mounts[3].fstype, "tmpfs");
    assert_eq!(mounts[1].root, PathBuf::from("/sub a\tb\nc\\d"));
    assert_eq!(mounts[1].mount_point, PathBuf::from("/mnt/pt x"));
    let fstypes = (mounts[0].fstype.as_str(), mounts[2].fstype.as_str());
    assert_eq!(fstypes, ("ext4", "tmpfs"));
    assert!(read_self_mountinfo().is_some());

    for bad in [
        &b"10 1 8:16 /\n"[..],
        &b"10 1 8:16 / / rw ext4 /dev/sda rw\n"[..],
        &b"10 1 \xff:0 / / rw - ext4 none rw\n"[..],
        &b"10 1 bad / / rw - ext4 none rw\n"[..],
        &b"10 1 a:1 / / rw - ext4 none rw\n"[..],
        &b"10 1 8:16 / / rw -\n"[..],
        &b"10 1 8:16 / / rw - \xff none rw\n"[..],
        &b"10 1 8:16 / / rw - over"[..],
        &b"10 1 8:16 / / rw - overlay none\n"[..],
        &b"10 1 8:16 / / rw - ext4 none rw extra\n"[..],
        &b"10 1 8:16 / / rw - ext4 none rw"[..],
        &b"10 1 8:16 / / rw -  none rw\n"[..],
        &b"10 1 8:16  / rw - ext4 none rw\n"[..],
        &b"10 1 8:16 / / rw - ext4 none \n"[..],
        &b"10 1 8:16 / / - ext4 none rw\n"[..],
        &b"10 1 8:16 / /  - ext4 none rw\n"[..],
        &b"10 1 8:16 / / rw  - ext4 none rw\n"[..],
        &b"10 1 8:16 / / rw - ext4 none rw\n\n"[..],
        &b"\n"[..],
        &b""[..],
    ] {
        assert!(parse_mountinfo(bad).is_none());
    }
}

fn mount_fixture(t: &super::super::Tree) -> (Vec<RefusedEntry>, Vec<MountInfo>, u64, u64) {
    let dev_main = rustix::fs::makedev(8, 16);
    let dev_other = rustix::fs::makedev(0, 99);
    let r = vec![RefusedEntry {
        path: t.hermes.clone(),
        dev_ino: Some((i128::from(dev_main), 42)),
        case_insensitive: false,
        is_file: false,
    }];
    let base_mounts = vec![MountInfo {
        mount_id: 1,
        parent_id: 0,
        dev: dev_main,
        root: PathBuf::from("/"),
        mount_point: PathBuf::from("/"),
        fstype: String::new(),
    }];
    (r, base_mounts, dev_main, dev_other)
}

#[test]
fn mount_overlaps_refused_handles_missing_and_device_mismatches() {
    let t = tree();
    let (r, base_mounts, dev_main, dev_other) = mount_fixture(&t);

    assert!(!mount_overlaps_refused(&t.root, true, &[], None));
    assert!(mount_overlaps_refused(&t.root, true, &r, None));
    assert!(mount_overlaps_refused(&t.root, true, &r, Some(&[])));

    let r_unmounted = vec![RefusedEntry {
        path: PathBuf::from("relative/secret"),
        dev_ino: None,
        case_insensitive: false,
        is_file: false,
    }];
    assert!(mount_overlaps_refused(
        &t.root,
        true,
        &r_unmounted,
        Some(&base_mounts)
    ));

    let other_root = vec![
        MountInfo {
            mount_id: 1,
            parent_id: 0,
            dev: dev_main,
            root: PathBuf::from("/"),
            mount_point: PathBuf::from("/proj_only"),
            fstype: String::new(),
        },
        MountInfo {
            mount_id: 2,
            parent_id: 1,
            dev: dev_other,
            root: PathBuf::from("/"),
            mount_point: t.root.clone(),
            fstype: String::new(),
        },
    ];
    assert!(mount_overlaps_refused(
        std::path::Path::new("/proj_only"),
        true,
        &r,
        Some(&other_root),
    ));
}

#[test]
fn mount_overlaps_refused_catches_bind_mounts() {
    let t = tree();
    let (r, base_mounts, dev_main, _) = mount_fixture(&t);

    let alias_child = MountInfo {
        mount_id: 2,
        parent_id: 1,
        dev: dev_main,
        root: t.hermes.join("sub"),
        mount_point: PathBuf::from("/mnt/alias_child"),
        fstype: String::new(),
    };
    assert!(mount_overlaps_refused(
        std::path::Path::new("/mnt/alias_child"),
        true,
        &r,
        Some(&[base_mounts[0].clone(), alias_child]),
    ));
    let alias_parent = MountInfo {
        mount_id: 3,
        parent_id: 1,
        dev: dev_main,
        root: t.root.clone(),
        mount_point: PathBuf::from("/mnt/alias_parent"),
        fstype: String::new(),
    };
    assert!(mount_overlaps_refused(
        std::path::Path::new("/mnt/alias_parent"),
        true,
        &r,
        Some(&[base_mounts[0].clone(), alias_parent]),
    ));
}

#[test]
fn mount_overlaps_refused_catches_overlapping_submount() {
    let t = tree();
    let (r, base_mounts, _, dev_other) = mount_fixture(&t);
    let sub_path_overlap = vec![
        base_mounts[0].clone(),
        MountInfo {
            mount_id: 2,
            parent_id: 1,
            dev: dev_other,
            root: PathBuf::from("/"),
            mount_point: t.root.join("proj/sub_vault"),
            fstype: String::new(),
        },
    ];
    let r_sub_vault = vec![RefusedEntry {
        path: t.root.join("proj/sub_vault/inner"),
        dev_ino: None,
        case_insensitive: false,
        is_file: false,
    }];
    assert!(mount_overlaps_refused(
        &t.root.join("proj"),
        true,
        &r_sub_vault,
        Some(&sub_path_overlap),
    ));
    let sub_missing = vec![
        base_mounts[0].clone(),
        MountInfo {
            mount_id: 3,
            parent_id: 1,
            dev: dev_other,
            root: PathBuf::from("/"),
            mount_point: t.root.join("proj/vanished_sub"),
            fstype: String::new(),
        },
    ];
    assert!(mount_overlaps_refused(
        &t.root.join("proj"),
        true,
        &r,
        Some(&sub_missing),
    ));
}

#[test]
fn mount_overlaps_refused_allows_clean_submount() {
    let t = tree();
    let clean_sub = t.root.join("proj/clean_sub");
    std::fs::create_dir_all(&clean_sub).unwrap();
    let (r, base_mounts, _, dev_other) = mount_fixture(&t);
    let sub_clean = vec![
        base_mounts[0].clone(),
        MountInfo {
            mount_id: 4,
            parent_id: 1,
            dev: dev_other,
            root: PathBuf::from("/"),
            mount_point: clean_sub,
            fstype: String::new(),
        },
    ];
    assert!(!mount_overlaps_refused(
        &t.root.join("proj"),
        true,
        &r,
        Some(&sub_clean),
    ));
}

#[test]
fn sandbox_paths_and_repo_isolation_fail_closed_on_missing_or_aliasing_mountinfo() {
    let abi = landlock_abi();
    if abi >= 1 {
        let t = tree();
        let repo = t.root.join("proj");
        init_repo(&repo);
        let r = roots(&t);
        let dir = repo_dir(&at(&t, "proj"), &r, Some(&t.root)).unwrap();
        let pinned = open_repo(&dir, &r.refused).unwrap();
        let (ruleset, _) = create_ruleset_for_abi(
            std::path::Path::new("/usr/bin/git"),
            &pinned,
            abi,
            &r.refused,
        )
        .unwrap();

        assert!(allow_system_path_with(
            &ruleset,
            &repo,
            rustix::fs::FileType::Directory,
            1,
            &r.refused,
            &Default::default(),
            None
        )
        .is_none());
        assert!(check_repo_sandbox_isolation_with(&pinned, &r.refused, None).is_none());

        let mounts = read_self_mountinfo().unwrap();
        assert!(check_repo_sandbox_isolation_with(&pinned, &r.refused, Some(&mounts)).is_some());
    }
}
