use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use super::super::fs::{open_resolved, Opened};
use super::super::roots::{
    blocked_entry, extra_root_allowed, normalize_refused_with, pin_and_validate_root_with, resolve,
    roots_for, sensitive, unresolved_refusal_with, NormalizedRefused, Refusal, RefusedEntry, Roots,
};
use super::{at, list, roots, tree};

#[test]
fn dangling_symlinks_answer_alike_before_and_after_target_creation() {
    let t = tree();
    let r = roots(&t);
    let cases = [
        (
            "dangling_out",
            t.outside.join("later.txt"),
            t.outside.join("later.txt"),
            Refusal::Outside,
        ),
        (
            "dangling_rel",
            PathBuf::from("../outside/later_rel.txt"),
            t.outside.join("later_rel.txt"),
            Refusal::Outside,
        ),
        (
            "dangling_sens",
            t.root.join(".ssh/later_key"),
            t.root.join(".ssh/later_key"),
            Refusal::Sensitive,
        ),
        (
            "dangling_hermes",
            t.hermes.join("later.json"),
            t.hermes.join("later.json"),
            Refusal::Sensitive,
        ),
    ];
    for (link_name, link_target, real_file, want) in cases {
        symlink(&link_target, t.root.join(link_name)).unwrap();
        assert_eq!(
            resolve(&at(&t, link_name), &r, Some(&t.root)).unwrap_err(),
            want,
            "before {link_name}"
        );
        std::fs::write(&real_file, "x").unwrap();
        assert_eq!(
            resolve(&at(&t, link_name), &r, Some(&t.root)).unwrap_err(),
            want,
            "after {link_name}"
        );
    }
}

#[test]
fn dangling_inside_link_loop_and_parent_traversal_are_classified_consistently() {
    let t = tree();
    let r = roots(&t);
    symlink(t.root.join("proj/later.txt"), t.root.join("dangling_in")).unwrap();
    assert_eq!(
        resolve(&at(&t, "dangling_in"), &r, Some(&t.root)).unwrap_err(),
        Refusal::NotFound
    );
    std::fs::write(t.root.join("proj/later.txt"), "ok").unwrap();
    assert!(resolve(&at(&t, "dangling_in"), &r, Some(&t.root)).is_ok());
    symlink(t.outside.join("missing_dir"), t.root.join("dangling_dir")).unwrap();
    assert_eq!(
        resolve(
            &at(&t, "dangling_dir/../../home/proj/src/main.rs"),
            &r,
            Some(&t.root)
        )
        .unwrap_err(),
        Refusal::Outside
    );
    symlink(t.root.join("loop_b"), t.root.join("loop_a")).unwrap();
    symlink(t.root.join("loop_a"), t.root.join("loop_b")).unwrap();
    assert_eq!(
        resolve(&at(&t, "loop_a"), &r, Some(&t.root)).unwrap_err(),
        Refusal::Outside
    );
}

#[test]
fn curdir_prefixed_nonexistent_refused_path_anchors_to_cwd_and_fails_without_cwd() {
    let cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
    let r = Roots::new(&[], &[PathBuf::from("./nonexistent-curdir-test/secret")]);
    assert_eq!(r.refused.len(), 1);
    assert_eq!(
        r.refused[0].path,
        cwd.join("nonexistent-curdir-test/secret")
    );
    assert!(blocked_entry(
        &cwd.join("nonexistent-curdir-test/secret/file"),
        &r.refused,
        None,
    ));
    assert!(!blocked_entry(
        &cwd.join("nonexistent-curdir-test/other"),
        &r.refused,
        None,
    ));
    assert!(matches!(
        normalize_refused_with(Path::new("rel/secret"), None),
        NormalizedRefused::RefuseAll
    ));
}

#[test]
fn swapping_a_root_to_slash_during_or_after_validation_cannot_escape() {
    let t = tree();
    let cwd = t.root.join("cwd");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::write(cwd.join("ok.txt"), "ok").unwrap();

    let swapped = t.root.join("swapped");
    std::fs::create_dir(&swapped).unwrap();
    let pinned = pin_and_validate_root_with(
        &swapped,
        |d| extra_root_allowed(d, Some(&t.root)),
        || {
            std::fs::rename(&swapped, t.root.join("swapped.old")).unwrap();
            symlink("/", &swapped).unwrap();
        },
    );
    assert!(
        pinned.is_none(),
        "swapping root to `/` before pin succeeded"
    );

    let r = roots_for(Some(&t.root), &cwd, std::slice::from_ref(&t.hermes));
    // macOS temp folders sit under /private/var, a refused system state folder: no root is pinned.
    if t.root.starts_with("/private/var") {
        assert!(r.allowed.is_empty());
        return;
    }
    let before = resolve(&cwd.join("ok.txt").to_string_lossy(), &r, Some(&t.root)).unwrap();
    std::fs::rename(&cwd, t.root.join("cwd.old")).unwrap();
    symlink("/", &cwd).unwrap();
    assert_eq!(
        resolve(&cwd.join("etc/passwd").to_string_lossy(), &r, Some(&t.root)).unwrap_err(),
        Refusal::Outside
    );
    assert_eq!(
        resolve("/etc/passwd", &r, Some(&t.root)).unwrap_err(),
        Refusal::Outside
    );
    assert_eq!(open_resolved(&before).err(), Some(Refusal::Outside));
}

#[test]
fn requested_paths_preserve_trailing_spaces_without_trimming() {
    let t = tree();
    let r = roots(&t);
    let spaced = t.root.join("proj/space ");
    std::fs::write(&spaced, "spaced").unwrap();
    let resolved = resolve(&spaced.to_string_lossy(), &r, Some(&t.root)).unwrap();
    assert_eq!(resolved.path, spaced);
    assert!(matches!(open_resolved(&resolved), Ok(Opened::File(..))));
    let via_tilde = resolve("~/proj/space ", &r, Some(&t.root)).unwrap();
    assert_eq!(via_tilde.path, spaced);
    for bad in ["   ", " /etc/passwd ", "\t~/proj"] {
        assert_eq!(
            resolve(bad, &r, Some(&t.root)).unwrap_err(),
            Refusal::BadPath("Path must be absolute"),
            "{bad:?}"
        );
    }
}

#[test]
fn pin_and_validate_root_with_rejects_second_check_failure() {
    let t = tree();
    let allow = std::cell::Cell::new(true);
    let res = pin_and_validate_root_with(
        &t.root,
        |_| allow.get(),
        || {
            allow.set(false);
        },
    );
    assert!(res.is_none());
}

#[test]
fn refused_symlink_created_after_startup_is_revalidated_at_resolve_time() {
    let t = tree();
    let future = t.root.join("future_vault");
    let r = Roots::new(std::slice::from_ref(&t.root), std::slice::from_ref(&future));
    assert_eq!(r.refused[0].dev_ino, None);

    let real_vault = t.root.join("real_vault");
    std::fs::create_dir(&real_vault).unwrap();
    std::fs::write(real_vault.join("token.txt"), "secret").unwrap();
    symlink(&real_vault, &future).unwrap();

    for p in [
        "future_vault/token.txt",
        "real_vault/token.txt",
        "real_vault/missing",
    ] {
        assert_eq!(
            resolve(&at(&t, p), &r, Some(&t.root)).unwrap_err(),
            Refusal::Sensitive,
            "{p}"
        );
    }
    let reg_refused = t.root.join("proj/single_secret.txt");
    std::fs::write(&reg_refused, "k").unwrap();
    assert!(RefusedEntry::from_existing(reg_refused).dev_ino.is_some());
    let sym_refused = t.root.join("proj/sym_refused");
    symlink(&t.outside, &sym_refused).unwrap();
    assert_eq!(RefusedEntry::from_existing(sym_refused).dev_ino, None);
}

#[test]
fn live_refused_revalidation_and_existing_relative_anchor() {
    let t = tree();
    let r = roots(&t);
    assert!(matches!(
        normalize_refused_with(Path::new("proj/src/main.rs"), Some(&t.root)),
        NormalizedRefused::Entry(_)
    ));
    let ambig_live = Roots {
        allowed: r.allowed.clone(),
        refused: vec![RefusedEntry {
            path: PathBuf::from("/nonexistent-top-415/../bad"),
            dev_ino: None,
            case_insensitive: true,
            is_file: false,
        }],
        refuse_all: false,
    };
    assert_eq!(
        resolve(&at(&t, "proj/src/main.rs"), &ambig_live, Some(&t.root)).unwrap_err(),
        Refusal::Sensitive
    );
    let err = std::io::Error::from_raw_os_error(rustix::io::Errno::NOENT.raw_os_error());
    assert_eq!(
        unresolved_refusal_with(&t.root.join("proj/missing_x"), &ambig_live, &err, false),
        Refusal::Sensitive
    );
}

#[test]
fn env_descendants_and_directories_are_sensitive_except_leaf_example() {
    let t = tree();
    let r = roots(&t);
    for blocked in [
        "/h/.env_backup/secret.txt",
        "/h/sub/.ENV_PROD/deep/file",
        "/h/.env.example/nested.txt",
        "/h/.env/sub",
    ] {
        assert!(sensitive(Path::new(blocked)), "{blocked}");
    }
    let backup = t.root.join("proj/.env_backup");
    std::fs::create_dir(&backup).unwrap();
    std::fs::write(backup.join("key.txt"), "secret").unwrap();
    assert_eq!(
        resolve(&at(&t, "proj/.env_backup/key.txt"), &r, Some(&t.root)).unwrap_err(),
        Refusal::Sensitive
    );
    let example = t.root.join("proj/.env.example");
    std::fs::write(&example, "PORT=3000\n").unwrap();
    assert!(!sensitive(&example));
    assert!(resolve(&at(&t, "proj/.env.example"), &r, Some(&t.root)).is_ok());
}

#[test]
fn retargeted_existing_and_dangling_symlinks_preserve_and_refresh_refusals() {
    let t = tree();
    let v1 = t.root.join("vault_v1");
    let v2 = t.root.join("vault_v2");
    let v3 = t.root.join("vault_v3");
    for d in [&v1, &v2, &v3] {
        std::fs::create_dir(d).unwrap();
        std::fs::write(d.join("secret.txt"), "top").unwrap();
    }
    let sym_live = t.root.join("sym_live");
    let sym_dangling = t.root.join("sym_dangling");
    symlink(&v1, &sym_live).unwrap();
    symlink(t.root.join("missing_v0"), &sym_dangling).unwrap();

    let r = Roots::new(
        std::slice::from_ref(&t.root),
        &[sym_live.clone(), sym_dangling.clone()],
    );
    assert!(r.refused.iter().any(|e| e.path == sym_live));
    assert!(r.refused.iter().any(|e| e.path == sym_dangling));
    assert_eq!(
        resolve(&at(&t, "vault_v1/secret.txt"), &r, Some(&t.root)).unwrap_err(),
        Refusal::Sensitive
    );

    std::fs::remove_file(&sym_live).unwrap();
    std::fs::remove_file(&sym_dangling).unwrap();
    symlink(&v2, &sym_live).unwrap();
    symlink(&v3, &sym_dangling).unwrap();

    for p in [
        "vault_v1/secret.txt",
        "vault_v2/secret.txt",
        "vault_v3/secret.txt",
        "sym_live/secret.txt",
        "sym_dangling/secret.txt",
    ] {
        assert_eq!(
            resolve(&at(&t, p), &r, Some(&t.root)).unwrap_err(),
            Refusal::Sensitive,
            "{p}"
        );
    }
}

#[test]
fn sensitive_key_extensions_are_refused_by_resolve() {
    let t = tree();
    let r = roots(&t);
    for blocked in [
        "proj/server.pem",
        "proj/TLS.KEY",
        "proj/bundle.p12",
        "proj/cert.PFX",
        "proj/vault.kdbx",
        "proj/id.ppk",
        "proj/trust.jks",
        "proj/export.pkcs12",
        "proj/dotted.pem.",
        "proj/spaced.key ",
    ] {
        std::fs::write(t.root.join(blocked), "secret").unwrap();
        assert_eq!(
            resolve(&at(&t, blocked), &r, Some(&t.root)).unwrap_err(),
            Refusal::Sensitive,
            "{blocked}"
        );
    }
    assert_eq!(
        resolve(&at(&t, "proj/server.pem/x"), &r, Some(&t.root)).unwrap_err(),
        Refusal::Sensitive
    );
    for allowed in [
        "proj/keyboard.md",
        "proj/monkey.txt",
        "proj/primary_key.sql",
        "proj/server.pem.example",
    ] {
        std::fs::write(t.root.join(allowed), "safe").unwrap();
        assert!(
            resolve(&at(&t, allowed), &r, Some(&t.root)).is_ok(),
            "{allowed}"
        );
    }
}

#[test]
fn sensitive_key_extensions_are_hidden_from_directory_listings() {
    let t = tree();
    for file in [
        "proj/server.pem",
        "proj/TLS.KEY",
        "proj/keyboard.md",
        "proj/primary_key.sql",
    ] {
        std::fs::write(t.root.join(file), "x").unwrap();
    }
    let body = list(&t, &at(&t, "proj")).unwrap();
    let names: Vec<&str> = body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(!names.contains(&"server.pem"), "{names:?}");
    assert!(!names.contains(&"TLS.KEY"), "{names:?}");
    assert!(names.contains(&"keyboard.md"), "{names:?}");
    assert!(names.contains(&"primary_key.sql"), "{names:?}");
}

#[test]
fn symlinks_to_sensitive_extension_targets_refuse_before_and_after_creation() {
    let t = tree();
    let r = roots(&t);
    for (link_name, target_rel) in [
        ("proj/innocent_pem.txt", "proj/dangling.pem"),
        ("proj/innocent_key.txt", "proj/DANGLING.KEY"),
        ("proj/innocent_dot.txt", "proj/dangling.p12."),
    ] {
        let target = t.root.join(target_rel);
        symlink(&target, t.root.join(link_name)).unwrap();
        assert_eq!(
            resolve(&at(&t, link_name), &r, Some(&t.root)).unwrap_err(),
            Refusal::Sensitive,
            "before {link_name}"
        );
        std::fs::write(&target, "secret").unwrap();
        assert_eq!(
            resolve(&at(&t, link_name), &r, Some(&t.root)).unwrap_err(),
            Refusal::Sensitive,
            "after {link_name}"
        );
    }
}
