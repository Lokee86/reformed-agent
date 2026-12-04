use std::ffi::{CString, OsStr};
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::Arc;

use rustix::fs::FileType;

use super::super::fs::{
    collect_entries, list_entries_with, open_dir_walk, open_dir_walk_under,
    open_dir_walk_under_with, open_resolved, open_resolved_with, open_validated_leaf_with, stat_id,
    Opened, LIST_MAX_INSPECTED,
};
use super::super::roots::{resolve, Refusal, RefusedEntry, Resolved};
use super::{at, roots, tree};

#[test]
fn collect_entries_skips_non_utf8_and_caps_inspected() {
    let t = tree();
    let r = roots(&t);
    let proj = resolve(&at(&t, "proj"), &r, None).unwrap();
    let Ok(Opened::Dir(dir)) = open_resolved(&proj) else {
        panic!("not a folder")
    };
    let non_utf8 = CString::new(b"bad_\xff.txt".to_vec()).unwrap();
    let valid = CString::new("good.txt").unwrap();
    let (entries, truncated) = collect_entries(
        &dir,
        [
            Ok((non_utf8, FileType::RegularFile)),
            Ok((valid, FileType::RegularFile)),
        ],
        &proj.path,
        proj.case_insensitive,
        &[],
    )
    .unwrap();
    assert!(!truncated);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["name"], "good.txt");

    let hidden_spam =
        (0..=LIST_MAX_INSPECTED).map(|_| Ok((CString::new(".git").unwrap(), FileType::Directory)));
    let (spam_entries, spam_truncated) =
        collect_entries(&dir, hidden_spam, &proj.path, proj.case_insensitive, &[]).unwrap();
    assert!(spam_entries.is_empty());
    assert!(spam_truncated);
}

#[test]
fn collect_entries_drops_unknown_and_dir_entries_matching_refused_ids() {
    let t = tree();
    let r = roots(&t);
    let proj = resolve(&at(&t, "proj"), &r, None).unwrap();
    let Ok(Opened::Dir(dir)) = open_resolved(&proj) else {
        panic!("not a folder")
    };
    let src_fd = open_dir_walk(&t.root.join("proj/src")).unwrap();
    let src_id = stat_id(&rustix::fs::fstat(&src_fd).unwrap());
    let refused_by_id = [RefusedEntry {
        path: t.root.join("other-alias"),
        dev_ino: Some(src_id),
        case_insensitive: false,
        is_file: false,
    }];
    let (filtered, _) = collect_entries(
        &dir,
        [
            Ok((CString::new("src").unwrap(), FileType::Unknown)),
            Ok((CString::new("src").unwrap(), FileType::Directory)),
        ],
        &proj.path,
        false,
        &refused_by_id,
    )
    .unwrap();
    assert!(filtered.is_empty());
}

#[test]
fn collect_entries_uses_resolved_case_sensitivity_for_refused_names() {
    let t = tree();
    let r = roots(&t);
    let root_dir = resolve(&at(&t, ""), &r, None).unwrap();
    let Ok(Opened::Dir(dir)) = open_resolved(&root_dir) else {
        panic!("not a folder")
    };
    let (filtered, _) = collect_entries(
        &dir,
        [Ok((CString::new(".HERMES").unwrap(), FileType::Directory))],
        &root_dir.path,
        true,
        &r.refused,
    )
    .unwrap();
    assert!(filtered.is_empty());
}

#[test]
fn open_dir_walk_and_walk_under_reject_non_dirs_and_refused_ids() {
    let t = tree();
    let r = roots(&t);
    assert_eq!(
        open_dir_walk(&t.root.join("proj/src/main.rs")).err(),
        Some(Refusal::Outside)
    );
    assert!(open_dir_walk_under(&r.allowed[0].fd, &t.root, false, &t.root, &r.refused).is_some());
    assert!(open_dir_walk_under(
        &r.allowed[0].fd,
        &t.root,
        false,
        &t.root.join("../outside"),
        &r.refused
    )
    .is_none());

    let proj_fd = open_dir_walk(&t.root.join("proj")).unwrap();
    let proj_id = stat_id(&rustix::fs::fstat(&proj_fd).unwrap());
    let proj_refused = [RefusedEntry {
        path: t.root.join("alias-proj"),
        dev_ino: Some(proj_id),
        case_insensitive: false,
        is_file: false,
    }];
    assert!(open_dir_walk_under(
        &r.allowed[0].fd,
        &t.root,
        false,
        &t.root.join("proj/src"),
        &proj_refused
    )
    .is_none());
}

#[test]
fn open_resolved_rejects_refused_root_and_ancestor_ids() {
    let t = tree();
    let r = roots(&t);
    let hermes_fd = open_dir_walk(&t.hermes).unwrap();
    let hermes_id = stat_id(&rustix::fs::fstat(&hermes_fd).unwrap());
    let forced = Resolved {
        root: t.root.clone(),
        root_fd: Arc::clone(&r.allowed[0].fd),
        rel: PathBuf::from(".hermes/auth.json"),
        path: t.hermes.join("auth.json"),
        case_insensitive: false,
        refused: Arc::new(Vec::new()),
        refused_ids: Arc::new(vec![hermes_id]),
    };
    assert_eq!(open_resolved(&forced).err(), Some(Refusal::Sensitive));

    let root_id = stat_id(&rustix::fs::fstat(&r.allowed[0].fd).unwrap());
    let refused_root = Resolved {
        root: t.root.clone(),
        root_fd: Arc::clone(&r.allowed[0].fd),
        rel: PathBuf::new(),
        path: t.root.clone(),
        case_insensitive: false,
        refused: Arc::new(Vec::new()),
        refused_ids: Arc::new(vec![root_id]),
    };
    assert_eq!(open_resolved(&refused_root).err(), Some(Refusal::Sensitive));
}

#[test]
fn open_validated_leaf_with_blocks_symlinks_refused_ids_and_toctou_swaps() {
    let t = tree();
    let r = roots(&t);
    let sym = t.root.join("proj/sym_leaf");
    symlink(t.root.join("proj/src/main.rs"), &sym).unwrap();
    let proj_fd = open_dir_walk(&t.root.join("proj")).unwrap();
    assert_eq!(
        open_validated_leaf_with(&proj_fd, OsStr::new("sym_leaf"), &[], || {}).err(),
        Some(Refusal::Outside)
    );

    let secret = t.root.join("proj/secret.txt");
    std::fs::write(&secret, "s").unwrap();
    let secret_id = stat_id(
        &rustix::fs::statat(
            &proj_fd,
            "secret.txt",
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .unwrap(),
    );
    assert_eq!(
        open_validated_leaf_with(&proj_fd, OsStr::new("secret.txt"), &[secret_id], || {}).err(),
        Some(Refusal::Sensitive)
    );

    let victim = t.root.join("proj/victim.txt");
    let repl = t.root.join("proj/replacement.txt");
    std::fs::write(&victim, "before").unwrap();
    std::fs::write(&repl, "after").unwrap();
    let res = open_validated_leaf_with(&proj_fd, OsStr::new("victim.txt"), &[], || {
        std::fs::rename(&repl, &victim).unwrap();
    });
    assert_eq!(res.err(), Some(Refusal::Outside));
    drop(r);
}

#[test]
fn post_walk_containment_rejects_relocated_directories() {
    let t = tree();
    let r = roots(&t);
    let moved_src = t.root.join("proj/moved_sub");
    std::fs::create_dir(&moved_src).unwrap();
    std::fs::write(moved_src.join("file.txt"), "ok").unwrap();

    let res_out =
        super::super::roots::resolve(&at(&t, "proj/moved_sub/file.txt"), &r, Some(&t.root))
            .unwrap();
    let outside_dst = t.outside.join("relocated_sub");
    assert_eq!(
        open_resolved_with(&res_out, || {
            std::fs::rename(&moved_src, &outside_dst).unwrap();
        })
        .err(),
        Some(Refusal::Outside)
    );

    let aws_dir = t.root.join(".aws");
    std::fs::create_dir(&aws_dir).unwrap();
    std::fs::rename(&outside_dst, &moved_src).unwrap();
    let res_aws =
        super::super::roots::resolve(&at(&t, "proj/moved_sub/file.txt"), &r, Some(&t.root))
            .unwrap();
    assert_eq!(
        open_resolved_with(&res_aws, || {
            std::fs::rename(&moved_src, aws_dir.join("sub")).unwrap();
        })
        .err(),
        Some(Refusal::Sensitive)
    );

    std::fs::rename(aws_dir.join("sub"), &moved_src).unwrap();
    let res_hermes =
        super::super::roots::resolve(&at(&t, "proj/moved_sub/file.txt"), &r, Some(&t.root))
            .unwrap();
    assert_eq!(
        open_resolved_with(&res_hermes, || {
            std::fs::rename(&moved_src, t.hermes.join("sub")).unwrap();
        })
        .err(),
        Some(Refusal::Sensitive)
    );
}

#[test]
fn list_entries_and_walk_under_reject_mid_walk_moves_and_sensitive_dirs() {
    let t = tree();
    let r = roots(&t);
    let listed = t.root.join("proj/listed_sub");
    std::fs::create_dir(&listed).unwrap();
    let dir_fd = open_dir_walk(&listed).unwrap();
    let moved_listed = t.outside.join("moved_listed");
    let err = list_entries_with(dir_fd, &listed, false, &r.refused, || {
        std::fs::rename(&listed, &moved_listed).unwrap();
    })
    .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(open_dir_walk_under(
        &r.allowed[0].fd,
        &t.root,
        false,
        &t.root.join("proj/.aws"),
        &r.refused
    )
    .is_none());

    let root_move_dir = t.root.join("movable_root");
    let root_sub = root_move_dir.join("sub");
    std::fs::create_dir_all(&root_sub).unwrap();
    std::fs::write(root_sub.join("f.txt"), "ok").unwrap();
    let mr = super::super::roots::Roots::new(std::slice::from_ref(&root_move_dir), &[]);
    let res_root =
        super::super::roots::resolve(&root_sub.join("f.txt").to_string_lossy(), &mr, None).unwrap();
    assert_eq!(
        open_resolved_with(&res_root, || {
            std::fs::rename(&root_move_dir, t.root.join("movable_root.old")).unwrap();
        })
        .err(),
        Some(Refusal::Outside)
    );
}

#[test]
fn open_dir_walk_under_rejects_child_swap_below_target() {
    let t = super::tree();
    let r = super::roots(&t);
    let swap_a = t.root.join("proj/swap_a");
    let tmp_a = t.root.join("proj/tmp_a");
    std::fs::create_dir(&swap_a).unwrap();
    let root_fd = open_dir_walk(&t.root).unwrap();
    assert!(
        open_dir_walk_under_with(&root_fd, &t.root, false, &swap_a, &r.refused, || {
            std::fs::rename(&swap_a, &tmp_a).unwrap();
            std::fs::create_dir(&swap_a).unwrap();
            std::fs::rename(&tmp_a, swap_a.join("child")).unwrap();
        },)
        .is_none()
    );
}

#[test]
fn listing_refreshes_refused_entries_and_fails_closed() {
    let t = super::tree();
    let r = super::roots(&t);
    let proj = t.root.join("proj");
    let real_vault = proj.join("real_vault");
    std::fs::create_dir(&real_vault).unwrap();
    std::fs::write(proj.join("visible.txt"), "ok\n").unwrap();
    let vault = t.root.join("future_vault");
    std::os::unix::fs::symlink(&real_vault, &vault).unwrap();
    let stale = [RefusedEntry {
        path: vault,
        dev_ino: None,
        case_insensitive: true,
        is_file: false,
    }];
    let res = resolve(&super::at(&t, "proj"), &r, None).unwrap();
    let opened = open_resolved(&res).unwrap();
    let body = super::super::listing(Ok((res, opened)), &stale).unwrap();
    let names: Vec<&str> = body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(names.contains(&"visible.txt"));
    assert!(!names.contains(&"real_vault"));

    let ambiguous = [RefusedEntry {
        path: std::path::PathBuf::from("/nonexistent-415/../bad"),
        dev_ino: None,
        case_insensitive: true,
        is_file: false,
    }];
    assert!(super::super::listing(Err(Refusal::NotFound), &ambiguous).is_err());
}

#[test]
fn post_walk_containment_rejects_sibling_case_directory_even_when_case_insensitive() {
    let t = super::tree();
    let cap_root = t.root.join("Root");
    let low_root = t.root.join("root");
    std::fs::create_dir_all(&cap_root).unwrap();
    std::fs::create_dir_all(&low_root).unwrap();
    if super::distinct_case_siblings(&cap_root, &low_root) {
        std::fs::create_dir_all(cap_root.join("sub")).unwrap();
        std::fs::create_dir_all(low_root.join("sub")).unwrap();
        std::fs::write(cap_root.join("sub/f.txt"), "ok\n").unwrap();
        let custom = super::super::roots::Roots::new(std::slice::from_ref(&cap_root), &[]);
        let res = super::super::roots::resolve_with(
            &cap_root.join("sub/f.txt").to_string_lossy(),
            &custom,
            None,
            true,
        )
        .unwrap();
        std::fs::remove_dir(low_root.join("sub")).unwrap();
        assert_eq!(
            open_resolved_with(&res, || {
                std::fs::rename(cap_root.join("sub"), low_root.join("sub")).unwrap();
            })
            .err(),
            Some(Refusal::Outside)
        );
        assert!(
            open_dir_walk_under(&custom.allowed[0].fd, &cap_root, true, &low_root, &[]).is_none()
        );
    }
}

#[test]
fn listing_hides_regular_file_refused_aliases_and_revalidates_open_dir() {
    let t = super::tree();
    let secret_reg = t.root.join("secret_reg.txt");
    std::fs::write(&secret_reg, "k").unwrap();
    let proj = t.root.join("proj");
    std::fs::hard_link(&secret_reg, proj.join("alias.txt")).unwrap();
    std::fs::write(proj.join("shown.txt"), "ok").unwrap();
    let r = super::super::roots::Roots::new(
        std::slice::from_ref(&t.root),
        std::slice::from_ref(&secret_reg),
    );
    let res = resolve(&super::at(&t, "proj"), &r, None).unwrap();
    let opened = open_resolved(&res).unwrap();
    let body = super::super::listing(Ok((res, opened)), &r.refused).unwrap();
    let names: Vec<&str> = body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(names.contains(&"shown.txt"));
    assert!(!names.contains(&"alias.txt"));

    let vault_dir = proj.join("vault_dir");
    let other_dir = proj.join("other_dir");
    std::fs::create_dir_all(&vault_dir).unwrap();
    std::fs::create_dir_all(&other_dir).unwrap();
    let sym = t.root.join("sym_vault");
    std::os::unix::fs::symlink(&other_dir, &sym).unwrap();
    let r_sym =
        super::super::roots::Roots::new(std::slice::from_ref(&t.root), std::slice::from_ref(&sym));
    let res_v = resolve(&super::at(&t, "proj/vault_dir"), &r_sym, None).unwrap();
    let opened_v = open_resolved(&res_v).unwrap();
    std::fs::remove_file(&sym).unwrap();
    std::os::unix::fs::symlink(&vault_dir, &sym).unwrap();
    assert!(super::super::listing(Ok((res_v, opened_v)), &r_sym.refused).is_err());
}

#[test]
fn verify_opened_containment_and_data_url_enforce_prefixes_and_post_read_moves() {
    let t = super::tree();
    let proj = t.root.join("proj");
    let future_vault = t.root.join("future_vault");
    let sub_mv = proj.join("sub_mv");
    std::fs::create_dir(&sub_mv).unwrap();
    std::fs::write(sub_mv.join("mv.txt"), "secret\n").unwrap();
    let r = super::super::roots::Roots::new(
        std::slice::from_ref(&t.root),
        std::slice::from_ref(&future_vault),
    );
    let res_mv = resolve(&super::at(&t, "proj/sub_mv/mv.txt"), &r, None).unwrap();
    assert_eq!(
        open_resolved_with(&res_mv, || {
            std::fs::create_dir(&future_vault).unwrap();
            std::fs::rename(&sub_mv, future_vault.join("sub_mv")).unwrap();
        })
        .err(),
        Some(Refusal::Sensitive)
    );

    let note = proj.join("note.txt");
    std::fs::write(&note, "hello").unwrap();
    let r2 = super::roots(&t);
    let res_ok = resolve(&super::at(&t, "proj/note.txt"), &r2, None).unwrap();
    assert!(super::super::data_url(&res_ok, &[]).unwrap().1.is_some());
    assert!(super::super::data_url_with(&res_ok, &[], || {
        std::fs::rename(&note, t.outside.join("escaped.txt")).unwrap();
    })
    .is_err());
}
