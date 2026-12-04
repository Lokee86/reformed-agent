use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::super::fs::open_dir_walk;
use super::super::roots::{
    blocked_entry, blocked_with, detect_case_sensitivity, detect_refused_case_sensitivity,
    extra_root_allowed, pin_and_validate_root_with, relative_under, relative_under_pinned, resolve,
    resolve_with, same_root_prefix, trace_path, unresolved_refusal_with, PinnedRoot, Refusal,
    RefusedEntry, Roots,
};
use super::super::roots_case::eq_os_icase;
#[cfg(target_os = "linux")]
use super::super::roots_case::{probe_child_case, probe_parent_case, toggle_ascii_case};
use super::{at, roots, tree};

#[test]
fn case_insensitive_prefix_helpers_handle_mixed_case_and_mismatches() {
    let u = Path::new("/Users/u");
    let up = Path::new("/Users/U");
    let hermes = Path::new("/Users/u/.hermes");
    assert!(!same_root_prefix(Path::new("/Users/U/x"), u, false));
    assert!(same_root_prefix(Path::new("/Users/U/x"), u, true));
    assert!(!same_root_prefix(Path::new("/Users"), u, true));
    assert!(!same_root_prefix(Path::new("/Users/other/x"), u, true));
    assert_eq!(relative_under(hermes, up, false), None);
    assert_eq!(
        relative_under(hermes, up, true),
        Some(PathBuf::from(".hermes"))
    );
    assert_eq!(relative_under(Path::new("/srv/x"), up, true), None);
    let refused = [hermes.to_path_buf()];
    assert!(!blocked_with(
        Path::new("/Users/u/.HERMES/MEMORY.md"),
        &refused,
        false
    ));
    assert!(blocked_with(
        Path::new("/Users/u/.HERMES/MEMORY.md"),
        &refused,
        true
    ));
}

#[test]
fn case_insensitive_trace_path_and_refusals_avoid_existence_oracles() {
    let t = tree();
    let r = roots(&t);
    let err = std::io::Error::from_raw_os_error(rustix::io::Errno::NOENT.raw_os_error());
    let upper_root = PathBuf::from(t.root.to_string_lossy().to_uppercase());
    let upper_hermes = t.root.join(".HERMES/missing");
    let traced = trace_path(&t.root.join("proj/../.HERMES/missing")).unwrap();
    let expected_traced = if r.allowed[0].case_insensitive {
        t.hermes.join("missing")
    } else {
        upper_hermes.clone()
    };
    assert_eq!(traced, expected_traced);
    assert_eq!(
        unresolved_refusal_with(&upper_hermes, &r, &err, true),
        Refusal::Sensitive
    );
    assert_eq!(
        unresolved_refusal_with(&upper_root.join("missing"), &r, &err, true),
        Refusal::NotFound
    );
    assert_eq!(
        resolve_with(&at(&t, "proj/src/main.rs"), &r, Some(&t.root), true)
            .unwrap()
            .root,
        t.root
    );
    assert_eq!(
        resolve_with(&at(&t, ".HERMES/missing"), &r, Some(&t.root), true).unwrap_err(),
        Refusal::Sensitive
    );
}

#[test]
fn case_insensitive_mount_refuses_wrong_case_hermes_and_admits_wrong_case_root() {
    let t = tree();
    let r = roots(&t);
    if !r.allowed[0].case_insensitive {
        return;
    }
    let upper_root = PathBuf::from(t.root.to_string_lossy().to_uppercase());
    std::fs::write(t.hermes.join("MEMORY.md"), "secret").unwrap();
    for rel in [".HERMES/missing", ".HERMES/MEMORY.md"] {
        assert_eq!(
            resolve(&at(&t, rel), &r, Some(&t.root)).unwrap_err(),
            Refusal::Sensitive
        );
    }
    assert_eq!(
        resolve(
            &upper_root.join("missing").to_string_lossy(),
            &r,
            Some(&t.root)
        )
        .unwrap_err(),
        Refusal::NotFound
    );
}

#[test]
fn tilde_with_extra_leading_slashes_stays_inside_home() {
    let t = tree();
    let r = Roots::new(
        &[t.root.clone(), t.outside.clone()],
        std::slice::from_ref(&t.hermes),
    );
    let via_tilde = resolve("~//proj/src/main.rs", &r, Some(&t.root)).unwrap();
    assert_eq!(via_tilde.path, t.root.join("proj/src/main.rs"));
    assert_eq!(resolve("~///", &r, Some(&t.root)).unwrap().path, t.root);
    let outside_like = format!("~//{}", t.outside.to_string_lossy().trim_start_matches('/'));
    assert_eq!(
        resolve(&outside_like, &r, Some(&t.root)).unwrap_err(),
        Refusal::NotFound
    );
    assert_eq!(
        resolve("~//outside/secret.txt", &r, Some(&t.root)).unwrap_err(),
        Refusal::NotFound
    );
}

#[test]
fn uncanonicalisable_refused_paths_are_normalized_and_enforced() {
    let t = tree();
    let future = t.root.join(".future-hermes");
    let dot_future = t.root.join("missing/./../.dot-hermes");
    let loop_a = t.root.join("loop_a");
    let loop_b = t.root.join("loop_b");
    symlink(&loop_b, &loop_a).unwrap();
    symlink(&loop_a, &loop_b).unwrap();
    let rel_refused = PathBuf::from("rel/../.rel_refused");
    let cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
    let r = Roots::new(
        std::slice::from_ref(&t.root),
        &[future.clone(), dot_future, loop_a.clone(), rel_refused],
    );
    assert_eq!(
        resolve(&at(&t, ".future-hermes/missing"), &r, Some(&t.root)).unwrap_err(),
        Refusal::Sensitive
    );
    assert_eq!(
        resolve(&at(&t, ".dot-hermes/missing"), &r, Some(&t.root)).unwrap_err(),
        Refusal::Sensitive
    );
    std::fs::create_dir(&future).unwrap();
    std::fs::write(future.join("notes.txt"), "secret").unwrap();
    assert_eq!(
        resolve(&at(&t, ".future-hermes/notes.txt"), &r, Some(&t.root)).unwrap_err(),
        Refusal::Sensitive
    );
    assert!(blocked_entry(&loop_a.join("x"), &r.refused, None));
    assert!(blocked_entry(&cwd.join(".rel_refused/x"), &r.refused, None));
}

#[test]
fn normalize_refused_traces_symlinks_before_dots_and_fails_closed_on_ambiguous_ancestors() {
    let t = tree();
    let nested_dir = t.root.join("nested/dir");
    std::fs::create_dir_all(&nested_dir).unwrap();
    symlink(&nested_dir, t.root.join("sub")).unwrap();
    let sym_refused = t.root.join("sub/../.hermes-alt");

    let sub_real = t.root.join("sub_real");
    std::fs::create_dir(&sub_real).unwrap();
    let ambig_refused = sub_real.join("missing/../.hermes-alt");

    let r = Roots::new(std::slice::from_ref(&t.root), &[sym_refused, ambig_refused]);
    assert_eq!(
        resolve(&at(&t, "nested/.hermes-alt/x"), &r, Some(&t.root)).unwrap_err(),
        Refusal::Sensitive
    );
    assert_eq!(
        resolve(&at(&t, ".hermes-alt/x"), &r, Some(&t.root)).unwrap_err(),
        Refusal::NotFound
    );
    assert_eq!(
        resolve(&at(&t, "sub_real/ok.txt"), &r, Some(&t.root)).unwrap_err(),
        Refusal::Sensitive
    );
    assert!(resolve(&at(&t, "proj/src/main.rs"), &r, Some(&t.root)).is_ok());

    let top_ambig = Roots::new(
        std::slice::from_ref(&t.root),
        &[PathBuf::from("/nonexistent-top-415/../.hermes-alt")],
    );
    assert!(top_ambig.refuse_all);
    assert!(top_ambig.refused.is_empty());
    assert_eq!(
        resolve(&at(&t, "proj/src/main.rs"), &top_ambig, Some(&t.root)).unwrap_err(),
        Refusal::Sensitive
    );
    let err = std::io::Error::from_raw_os_error(rustix::io::Errno::NOENT.raw_os_error());
    assert_eq!(
        unresolved_refusal_with(&t.root.join("proj/missing"), &top_ambig, &err, false),
        Refusal::Sensitive
    );
}

#[test]
fn refused_directory_dev_ino_identity_blocks_case_and_alias_paths_and_non_utf8_never_collides() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let t = tree();
    let r = roots(&t);
    let root_fd = open_dir_walk(&t.root).unwrap();
    if let Some(val) = detect_case_sensitivity(&root_fd, &t.root) {
        assert_eq!(val, r.allowed[0].case_insensitive);
    }

    // Synthesize a RefusedEntry whose path uses a different spelling whilst carrying `.hermes`'s
    // real `(st_dev, st_ino)` so identity enforcement rejects `t.hermes` regardless of path.
    let real_entry = RefusedEntry::from_existing(t.hermes.clone());
    assert!(real_entry.dev_ino.is_some());
    let alias_only = Roots {
        allowed: r.allowed.clone(),
        refused: vec![RefusedEntry {
            path: t.root.join("nonexistent-alias-name"),
            dev_ino: real_entry.dev_ino,
            case_insensitive: false,
            is_file: false,
        }],
        refuse_all: false,
    };
    assert_eq!(
        resolve(&at(&t, ".hermes/auth.json"), &alias_only, Some(&t.root)).unwrap_err(),
        Refusal::Sensitive
    );

    let a = Path::new(OsStr::from_bytes(b"/tmp/dir_\xff"));
    let b = Path::new(OsStr::from_bytes(b"/tmp/dir_\xfe/file"));
    assert!(!same_root_prefix(b, a, true));
}

#[test]
fn any_ancestor_refused_id_matches_non_sensitive_child_by_dev_ino() {
    let t = tree();
    let r = roots(&t);
    let hidden_alias = t.root.join("alias_secret_dir");
    std::fs::create_dir(&hidden_alias).unwrap();
    std::fs::write(hidden_alias.join("notes.txt"), "secret").unwrap();
    let hidden_entry = RefusedEntry::from_existing(hidden_alias);
    let ancestor_only = Roots {
        allowed: r.allowed.clone(),
        refused: vec![RefusedEntry {
            path: t.root.join("other-alias-dir"),
            dev_ino: hidden_entry.dev_ino,
            case_insensitive: false,
            is_file: false,
        }],
        refuse_all: false,
    };
    assert_eq!(
        resolve(
            &at(&t, "alias_secret_dir/notes.txt"),
            &ancestor_only,
            Some(&t.root)
        )
        .unwrap_err(),
        Refusal::Sensitive
    );
}

#[test]
fn roots_case_icase_pin_and_trace_non_dir_edges() {
    assert!(eq_os_icase(OsStr::new("äöü"), OsStr::new("ÄÖÜ")));
    assert!(!eq_os_icase(OsStr::new("ä"), OsStr::new("b")));
    assert!(eq_os_icase(
        OsStr::from_bytes(b"AbC_\xff"),
        OsStr::from_bytes(b"aBc_\xff")
    ));
    assert!(!eq_os_icase(
        OsStr::from_bytes(b"abc_\xff"),
        OsStr::from_bytes(b"abd_\xff")
    ));

    let t = tree();
    assert!(detect_refused_case_sensitivity(
        &t.root.join("does-not-exist")
    ));
    assert!(
        pin_and_validate_root_with(&t.root.join("proj/src/main.rs"), |_| true, || {}).is_none()
    );
    // macOS temp folders sit under /private/var, a refused system state folder.
    assert_eq!(
        pin_and_validate_root_with(&t.root, |d| extra_root_allowed(d, None), || {}).is_some(),
        !t.root.starts_with("/private/var")
    );
    assert!(pin_and_validate_root_with(&t.root, |_| false, || {}).is_none());

    std::fs::create_dir(t.root.join("sub_rel")).unwrap();
    symlink("../.hermes_rel_secret", t.root.join("sub_rel/link")).unwrap();
    let reg = t.root.join("reg_file");
    std::fs::write(&reg, "x").unwrap();
    let r = Roots::new(
        std::slice::from_ref(&t.root),
        &[
            t.root.join("sub_rel/link/inner"),
            reg.join("../escaped_through_file"),
            reg.join("child/missing"),
        ],
    );
    assert!(blocked_entry(
        &t.root.join(".hermes_rel_secret/inner/k"),
        &r.refused,
        None
    ));
    assert!(blocked_entry(&reg, &r.refused, None));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_case_probes_cover_parent_child_and_ascii_toggle() {
    let t = tree();
    assert_eq!(toggle_ascii_case(OsStr::new("12345")), None);
    assert_eq!(
        toggle_ascii_case(OsStr::new("aB9")),
        Some(std::ffi::OsString::from("Ab9"))
    );
    assert_eq!(probe_parent_case(Path::new("/"), (0, 0)), None);
    assert_eq!(probe_parent_case(Path::new("/123"), (0, 0)), None);
    assert_eq!(probe_parent_case(Path::new("/proc"), (999999, 1)), None);
    assert_eq!(probe_parent_case(&t.root.join("no_such_dir"), (0, 0)), None);

    let num_only = t.root.join("num_only");
    std::fs::create_dir(&num_only).unwrap();
    std::fs::write(num_only.join("12345"), "x").unwrap();
    let num_fd = open_dir_walk(&num_only).unwrap();
    let num_st = rustix::fs::fstat(&num_fd).unwrap();
    assert_eq!(
        probe_child_case(
            std::os::fd::AsFd::as_fd(&num_fd),
            super::super::roots::stat_id(&num_st)
        ),
        None
    );

    let with_ascii = t.root.join("with_ascii");
    std::fs::create_dir(&with_ascii).unwrap();
    std::fs::write(with_ascii.join("Alpha"), "x").unwrap();
    let ascii_fd = open_dir_walk(&with_ascii).unwrap();
    let ascii_st = rustix::fs::fstat(&ascii_fd).unwrap();
    assert_eq!(
        probe_child_case(
            std::os::fd::AsFd::as_fd(&ascii_fd),
            super::super::roots::stat_id(&ascii_st)
        ),
        Some(false)
    );
    assert_eq!(
        probe_child_case(std::os::fd::AsFd::as_fd(&ascii_fd), (999_999_999, 1)),
        None
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_case_probes_handle_sibling_case_pair_and_unsearchable_parent() {
    let t = tree();
    let pair = t.root.join("case_pair");
    std::fs::create_dir_all(pair.join("Foo")).unwrap();
    std::fs::create_dir_all(pair.join("fOO")).unwrap();
    let foo_fd = open_dir_walk(&pair.join("Foo")).unwrap();
    let foo_st = rustix::fs::fstat(&foo_fd).unwrap();
    assert_eq!(
        probe_parent_case(&pair.join("Foo"), super::super::roots::stat_id(&foo_st)),
        Some(false)
    );
    let child_pair = open_dir_walk(&pair).unwrap();
    let child_pair_st = rustix::fs::fstat(&child_pair).unwrap();
    assert_eq!(
        probe_child_case(
            std::os::fd::AsFd::as_fd(&child_pair),
            super::super::roots::stat_id(&child_pair_st)
        ),
        Some(false)
    );

    std::fs::set_permissions(&pair, std::fs::Permissions::from_mode(0o400)).unwrap();
    let parent_err = probe_parent_case(&pair.join("Foo"), super::super::roots::stat_id(&foo_st));
    std::fs::set_permissions(&pair, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(parent_err, None);
}

#[test]
fn pinned_root_selection_verifies_inode_instead_of_folding_unrelated_sibling_prefix() {
    let t = tree();
    let cap = t.root.join("App");
    let low = t.root.join("app");
    std::fs::create_dir(&cap).unwrap();
    std::fs::create_dir_all(&low).unwrap();
    std::fs::write(cap.join("ok.txt"), "ok").unwrap();
    std::fs::write(low.join("secret.txt"), "no").unwrap();

    let cap_fd = std::sync::Arc::new(open_dir_walk(&cap).unwrap());
    let mixed = Roots {
        allowed: vec![PinnedRoot {
            path: cap.clone(),
            fd: std::sync::Arc::clone(&cap_fd),
            case_insensitive: true,
        }],
        refused: Vec::new(),
        refuse_all: false,
    };
    assert!(resolve(&cap.join("ok.txt").to_string_lossy(), &mixed, None).is_ok());
    // APFS folds case: there `app` names `App`.
    if super::distinct_case_siblings(&cap, &low) {
        assert_eq!(
            resolve(&low.join("secret.txt").to_string_lossy(), &mixed, None).unwrap_err(),
            Refusal::Outside
        );
        assert_eq!(
            resolve(&low.join("missing.txt").to_string_lossy(), &mixed, None).unwrap_err(),
            Refusal::Outside
        );
    }
    assert_eq!(
        relative_under_pinned(&cap.join("ok.txt"), &t.root, &*cap_fd),
        None
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_detect_case_sensitivity_probes_child_directory_before_unsearchable_parent() {
    let t = tree();
    let parent = t.root.join("locked_parent");
    let child = parent.join("Sub");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::write(child.join("Marker"), "x").unwrap();
    let child_fd = open_dir_walk(&child).unwrap();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o400)).unwrap();
    let detected = detect_case_sensitivity(&child_fd, &child);
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(detected, Some(false));
}
